#[cfg(feature = "platform")]
use crate::execution_context::OtherManager;
use crate::execution_context::{ExecutionMode, ManagerContext};
use crate::get_current_dir;
use crate::git_utils::collect_git_metadata;
use crate::output::print_json;
use crate::signing::{
    self,
    api::SigningApi,
    release::{ReleaseSigner, SigningPlan},
    RepoSigning,
};
use crate::ui::{command, contextual_heading, dim_label, success_line};
use crate::{ErrorData, Result};
use alien_build::{
    settings::{registry_proxy_push_policy, PushSettings},
    ImageDestinations,
};
use alien_core::release_statement::{code_image, code_image_mut, image_digest};
use alien_core::{
    alien_event, is_deployer_secret_input, AlienEvent, Container, ContainerCode, Daemon,
    DaemonCode, Platform, Sandbox, SandboxCode, Stack, StackInputDefinition, StackInputKind,
    StackInputProvider, Worker, WorkerCode,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError};
use alien_manager_api::types::{
    CreateReleaseRequest as ManagerCreateReleaseRequest, StackByPlatform as ManagerStackByPlatform,
};
use alien_manager_api::SdkResultExt as _;
use alien_platform_api::types::GitMetadata;
use clap::Parser;
use dockdash::{ClientProtocol, RegistryAuth};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
#[cfg(feature = "platform")]
use std::time::Duration;
use std::time::Instant;
use tracing::{info, warn};

#[derive(Parser, Debug, Clone)]
// The root command sets `version` + `propagate_version`, which pushes an
// auto-generated `--version` flag into every subcommand. This command owns a
// semantic `--version <value>` arg (the release version), so suppress the
// auto flag here to avoid a clap name collision (panics in debug builds).
#[command(
    disable_version_flag = true,
    about = "Push images and create a release",
    disable_version_flag = true,
    long_about = "Push built images to a container registry and create a new release on the Alien platform. By default, retrieves registry credentials from the platform's manager. Use override flags for custom registries (e.g., deploying the manager itself).",
    after_help = "EXAMPLES:
    # Standard release (auto-discovers platforms from manager config)
    alien release

    # Release for specific project (skip linking)
    alien release --project my-project

    # Release specific platforms only
    alien release --platforms aws
    alien release --platforms aws,gcp

    # Skip the build and release the existing build output (still pushes local artifacts)
    alien release --prebuilt

    # Create a release now and promote its saved ID later
    alien release --no-promote
    alien releases promote <release-id> --channel production

    # Output JSON (for scripting/automation)
    alien release --json

    # Manual registry override (for deploying manager or custom setups)
    alien release --image-repo my-registry.com/my-app --registry-auth basic --registry-username user --registry-password pass

    # Skip git metadata collection
    alien release --no-git
"
)]
pub struct ReleaseArgs {
    /// Target platforms to release (comma-separated). If not specified, auto-discovers
    /// from the manager's configured artifact registries, or releases all built platforms.
    #[arg(long, value_delimiter = ',')]
    pub platforms: Option<Vec<String>>,

    /// Skip git metadata collection
    #[arg(long)]
    pub no_git: bool,

    /// Declare a stackless release: record a version (and git metadata) without
    /// building or pushing a stack. Use this to declare/enrich the release an
    /// operate (BYOC) environment is running. Requires --version and platform mode.
    #[arg(long)]
    pub no_stack: bool,

    /// Explicit release version (e.g. 1.4.0). Required with --no-stack; otherwise
    /// the platform derives the version.
    #[arg(long)]
    pub version: Option<String>,

    /// Project ID or name to use for release (skips project linking)
    #[arg(long)]
    pub project: Option<String>,

    /// Channel to advance after creating the release (platform mode).
    #[arg(long, default_value = "production")]
    pub channel: String,

    /// Create the release without advancing a channel or scheduling deployment updates (platform mode).
    #[arg(long, conflicts_with = "channel")]
    pub no_promote: bool,

    /// Human-readable title for this release (platform mode).
    #[arg(long)]
    pub title: Option<String>,

    /// Emit result JSON on stdout and plain progress lines on stderr.
    /// On failure, stderr ends with one JSON error document on its own line.
    #[arg(long)]
    pub json: bool,

    /// Key type for this device's signing key when it has none yet:
    /// `ecdsa-p256` (default) or `ecdsa-p256+mldsa65`.
    #[arg(long, value_parser = crate::signing::parse_algorithm)]
    pub signing_algorithm: Option<alien_signing::Algorithm>,

    /// Base cloud platform for Kubernetes auto-builds. This keeps the release
    /// stack under Kubernetes while using the managed cluster's default
    /// architecture when auto-building missing artifacts.
    #[arg(long)]
    pub base_platform: Option<String>,

    /// Skip the build and release the existing `.alien` output. Still pushes any local
    /// artifacts it contains, and reuses images that are already remote URIs.
    #[arg(long)]
    pub prebuilt: bool,

    /// Target OS/architecture combinations to build for (comma-separated).
    /// Same format as `alien build --targets` — e.g. `linux-x64`,
    /// `linux-arm64`. When omitted, targets follow the compute pools' CPU
    /// architecture, or the platform default if no pool specifies one.
    /// AWS daemons requiring nested virtualization default to `linux-x64`;
    /// other AWS deployments retain the `linux-arm64` default.
    /// Explicit targets must match the stack's compute requirements.
    #[arg(long, value_delimiter = ',')]
    pub targets: Option<Vec<String>>,

    /// Override the Worker runtime base image used for source-built cloud Workers.
    #[arg(long, env = "ALIEN_OVERRIDE_BASE_IMAGE", hide = true)]
    pub override_base_image: Option<String>,

    // Manual registry override options (for manager deployment)
    /// Image repository URL (manual override - skips platform manager)
    #[arg(long)]
    pub image_repo: Option<String>,

    /// Registry auth: "basic" or "anonymous"
    #[arg(long)]
    pub registry_auth: Option<String>,

    /// Registry protocol: "http" or "https"
    #[arg(long)]
    pub registry_protocol: Option<String>,

    /// Registry username (required for basic auth)
    #[arg(long)]
    pub registry_username: Option<String>,

    /// Registry password (required for basic auth)
    #[arg(long)]
    pub registry_password: Option<String>,
}

/// JSON output for release command
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseJsonOutput {
    success: bool,
    release_id: Option<String>,
    project: String,
    workspace: String,
    platforms: Vec<String>,
    /// Channel advanced by this command, or null for a create-only release.
    channel: Option<String>,
    /// Signer id that signed the release, or null when it went out unsigned.
    signed_by: Option<String>,
    /// Why the release went out unsigned, when it did.
    not_signed: Option<String>,
}

type ReleaseResult = String;

/// Main entry point for the release command.
pub async fn release_command(args: ReleaseArgs, ctx: ExecutionMode) -> Result<()> {
    if args.no_promote && !ctx.is_platform() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "--no-promote requires platform mode; omit it when releasing to a manager"
                .to_string(),
        }));
    }
    validate_release_channel(&args.channel, &ctx)?;
    if let Some(title) = args.title.as_deref() {
        if !ctx.is_platform() {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "This manager doesn't store release titles; omit --title".to_string(),
            }));
        }
        #[cfg(feature = "platform")]
        parse_release_title(Some(title))?;
    }
    if args.no_stack {
        let declared = release_declare(&args, &ctx).await?;
        if args.json {
            print_json(&ReleaseJsonOutput {
                success: true,
                release_id: Some(declared.release_id.clone()),
                project: declared.project_link.project_name,
                workspace: declared.project_link.workspace,
                platforms: Vec::new(),
                channel: (!args.no_promote).then(|| args.channel.clone()),
                signed_by: None,
                not_signed: Some("a stackless release has nothing to sign".to_string()),
            })?;
        } else {
            println!("{}", success_line("Release declared."));
            println!("{} {}", dim_label("Release"), declared.release_id);
            if args.no_promote {
                println!("No channel changed. No deployment updates scheduled.");
                println!(
                    "{} {}",
                    dim_label("Next"),
                    command(&promote_command_hint(
                        &ctx,
                        &declared.project_link,
                        &declared.release_id,
                    ))
                );
            }
        }
        return Ok(());
    }

    if args.json {
        let output = release_task_json(args, ctx).await?;
        print_json(&output)?;
        Ok(())
    } else {
        release_task(args, ctx).await.map(|_| ())
    }
}

#[cfg_attr(not(feature = "platform"), allow(unused_variables))]
fn validate_release_channel(channel: &str, ctx: &ExecutionMode) -> Result<()> {
    // A manager you run checks the name, and that the channel exists, itself.
    #[cfg(feature = "platform")]
    if ctx.is_platform() {
        parse_release_channel_name(channel)?;
    }

    Ok(())
}

/// Fails unless `channel` exists in the project.
#[cfg(feature = "platform")]
async fn ensure_release_channel_exists(
    http: &crate::auth::AuthHttp,
    workspace: Option<&str>,
    project_id: &str,
    channel: &str,
) -> Result<()> {
    use alien_platform_api::SdkResultExt as _;

    let client = http.sdk_client();
    let mut request = client.list_release_channels().project(project_id);
    if let Some(workspace) = workspace {
        request = request.workspace(workspace);
    }
    let channels = request
        .send()
        .await
        .into_sdk_error()
        .context(ErrorData::ApiRequestFailed {
            message: "listing release channels".to_string(),
            url: None,
        })?;
    if channels
        .items
        .iter()
        .any(|existing| existing.name.as_str() == channel)
    {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::ValidationError {
        field: "channel".to_string(),
        message: format!(
            "Release channel '{channel}' does not exist in this project. Create it with \
             `alien releases create-channel {channel}`."
        ),
    }))
}

#[cfg(feature = "platform")]
fn parse_release_channel_name(
    channel: &str,
) -> Result<alien_platform_api::types::ReleaseChannelName> {
    channel.try_into().map_err(|_| {
        AlienError::new(ErrorData::ValidationError {
            field: "channel".to_string(),
            message: "Channel names must start with a letter and contain only lowercase letters, numbers, and hyphens.".to_string(),
        })
    })
}

#[cfg(feature = "platform")]
fn parse_release_title(
    title: Option<&str>,
) -> Result<Option<alien_platform_api::types::CreateReleaseRequestTitle>> {
    title
        .map(|value| {
            value.trim().try_into().map_err(|error| {
                AlienError::new(ErrorData::ValidationError {
                    field: "title".to_string(),
                    message: format!("Invalid release title: {error}"),
                })
            })
        })
        .transpose()
}

/// Release task that returns JSON-serializable output
async fn release_task_json(args: ReleaseArgs, ctx: ExecutionMode) -> Result<ReleaseJsonOutput> {
    let config = load_release_config(&args, &ctx, false, false).await?;

    let project_name = config.project_link.project_name.clone();
    let workspace_name = config.workspace_name.clone();
    let platforms = config.platforms.clone();
    let channel = (!args.no_promote).then(|| args.channel.clone());

    let outcome = release_task_core(args, config, &ctx).await?;
    Ok(ReleaseJsonOutput {
        success: true,
        release_id: Some(outcome.release_id),
        project: project_name,
        workspace: workspace_name,
        platforms,
        channel,
        signed_by: outcome.signed_by,
        not_signed: outcome.not_signed,
    })
}

/// Resolved release configuration shared across human and JSON output paths.
struct ReleaseConfig {
    /// The project directory, under which the stack's generated extension modules are found
    /// when alien.ts was not evaluated.
    project_dir: PathBuf,
    /// The folders of the generated extension modules alien.ts imported, when it was evaluated.
    extension_module_dirs: Option<Vec<PathBuf>>,
    output_dir: PathBuf,
    /// Manager context — used for release creation in standalone/dev mode.
    /// In platform mode, releases are created directly on the platform API.
    manager: Option<ManagerContext>,
    workspace_name: String,
    project_link: crate::project_link::ProjectLink,
    git_metadata: Option<GitMetadata>,
    platforms: Vec<String>,
    onboarding_inputs: Vec<StackInputDefinition>,
    signing: SigningState,
}

/// How this release is signed, decided before anything is built so a key
/// that can't sign is known before the push.
struct SigningState {
    plan: SigningPlan,
    /// Protected deployments following the channel. They refuse an unsigned
    /// release, so with any of them a release that can't be signed fails.
    protected: u64,
    channel: String,
    /// Whether the release goes to the channel now. With `--no-promote` it is
    /// signed for the channel but no deployment runs it until it's promoted.
    promoted: bool,
    /// Prints to stderr in JSON mode, so stdout stays one JSON document.
    json: bool,
    /// Local development: releases there are unsigned and say nothing about it.
    quiet: bool,
}

impl SigningState {
    fn signing(&self) -> Option<&ReleaseSigner> {
        match &self.plan {
            SigningPlan::Sign(signer) => Some(signer),
            SigningPlan::Unsigned(_) | SigningPlan::Requested(_) => None,
        }
    }

    /// Give up signing for `reason`, failing when protected deployments
    /// would refuse the unsigned release.
    fn cannot_sign(&mut self, reason: impl Into<String>) -> Result<()> {
        self.plan = SigningPlan::Unsigned(reason.into());
        self.refuse_unsigned()
    }

    fn refuse_unsigned(&self) -> Result<()> {
        let reason = match &self.plan {
            SigningPlan::Sign(_) => return Ok(()),
            SigningPlan::Unsigned(reason) | SigningPlan::Requested(reason) => reason,
        };
        if self.protected == 0 || !self.promoted {
            return Ok(());
        }
        Err(AlienError::new(ErrorData::ReleaseFailed {
            message: format!(
                "{} protected deployments follow {} and run only signed releases, but this release can't be signed: {reason}",
                self.protected, self.channel
            ),
        }))
    }

    /// Release a stack that lists extensions unsigned: an extension's code runs in the customer's
    /// environment, outside what a release signs. Protected deployments refuse it.
    fn unsigned_with_extensions(&mut self, stack: &Stack) -> Result<()> {
        if self.signing().is_none() || stack.extensions.is_empty() {
            return Ok(());
        }
        let names: Vec<String> = stack
            .extensions
            .iter()
            .map(|extension| format!("`{}`", extension.name))
            .collect();
        self.cannot_sign(format!(
            "signed releases don't support extensions yet, and this stack lists {}",
            names.join(", ")
        ))
    }

    fn say(&self, line: &str) {
        if self.json {
            eprintln!("{line}");
        } else {
            println!("{line}");
        }
    }
}

/// What `alien release` created.
struct ReleaseOutcome {
    release_id: String,
    signed_by: Option<String>,
    not_signed: Option<String>,
}

#[derive(Clone)]
struct AutoBuildPlan {
    platform: String,
    settings: alien_build::settings::BuildSettings,
}

async fn load_source_stack_for_release(
    prebuilt: bool,
    current_dir: &Path,
) -> Result<Option<crate::config::LoadedConfiguration>> {
    if prebuilt {
        return Ok(None);
    }

    // The extensions the stack lists build first, so the stack pins the bundles the release
    // ships. A stack without extensions evaluates once and builds nothing.
    crate::commands::extensions::release::evaluate_building_extensions(current_dir, &[], || async {
        crate::config::load_configuration_and_extension_modules(current_dir.to_path_buf())
            .await
            .context(ErrorData::ConfigurationError {
                message: "Failed to load configuration".to_string(),
            })
    })
    .await
    .map(Some)
}

/// Load and validate all release configuration from args + execution context.
/// This is the single place where auth, workspace, project, and platform discovery happen.
async fn load_release_config(
    args: &ReleaseArgs,
    ctx: &ExecutionMode,
    allow_bootstrap: bool,
    show_human_output: bool,
) -> Result<ReleaseConfig> {
    let config_started = Instant::now();
    let current_dir = get_current_dir()?;
    let output_dir = current_dir.join(".alien");

    // Resolve project
    let (_project_id, project_link) = ctx
        .resolve_project(args.project.as_deref(), allow_bootstrap)
        .await?;
    let workspace_name = project_link.workspace.clone();

    // A release is created only after every image is pushed, which can take many minutes, so a
    // channel the project doesn't have is refused before any of that work.
    #[cfg(feature = "platform")]
    if ctx.is_platform() && !args.no_promote {
        let workspace = ctx.resolve_workspace_query_with_bootstrap(false).await?;
        ensure_release_channel_exists(
            &ctx.auth_http().await?,
            workspace.as_deref(),
            &project_link.project_id,
            &args.channel,
        )
        .await?;
    }

    let is_dev = ctx.is_dev();

    let interactive = show_human_output && !args.json && crate::output::can_prompt();
    let mut signing = plan_signing(
        args,
        ctx,
        &project_link.project_id,
        &current_dir,
        interactive,
    )
    .await?;
    signing.refuse_unsigned()?;

    let source = load_source_stack_for_release(args.prebuilt, &current_dir).await?;
    let extension_module_dirs = source
        .as_ref()
        .map(|configuration| {
            crate::commands::extensions::release::imported_module_dirs(configuration, &current_dir)
        })
        .transpose()?;
    let source_stack = source.map(|configuration| configuration.stack);
    if let Some(stack) = &source_stack {
        signing.unsigned_with_extensions(stack)?;
    }

    // Determine target platforms:
    // 1. Explicit --platforms flag takes priority (validated against stack.supported_platforms)
    // 2. In dev mode without explicit platforms, default to ["local"]
    // 3. stack.supported_platforms if declared
    // 4. Otherwise, discover from build artifacts
    let target_platforms = if let Some(ref platforms) = args.platforms {
        if let Some(stack) = source_stack.as_ref() {
            validate_platforms_against_stack(platforms, stack)?;
        }
        platforms.clone()
    } else if source_stack.is_none() {
        let discovered = discover_built_platforms(&output_dir)?;
        if discovered.is_empty() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "platforms".to_string(),
                message:
                    "No built platforms found in .alien directory. Please run `alien build` first."
                        .to_string(),
            }));
        }
        discovered
    } else if is_dev {
        // Dev mode defaults to local platform
        vec!["local".to_string()]
    } else if let Some(supported) = source_stack
        .as_ref()
        .and_then(|stack| stack.supported_platforms())
    {
        // Use declared supported platforms from alien.ts
        supported.iter().map(|p| p.as_str().to_string()).collect()
    } else {
        let discovered = discover_built_platforms(&output_dir)?;
        if !discovered.is_empty() {
            discovered
        } else {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "platforms".to_string(),
                message: "No platforms found. Declare .platforms() in alien.ts, run `alien build --platform <aws|gcp|azure>` first, or specify --platforms explicitly.".to_string(),
            }));
        }
    };

    let has_kubernetes_platform = target_platforms
        .iter()
        .any(|platform| platform.eq_ignore_ascii_case(Platform::Kubernetes.as_str()));
    let kubernetes_base_platform =
        parse_kubernetes_base_platform(has_kubernetes_platform, args.base_platform.as_deref())?;

    // Build for every platform unless --prebuilt is set.
    // Content-hash dedup in the build layer makes this fast when nothing changed.
    if let Some(stack) = source_stack.as_ref() {
        if signing.signing().is_some() {
            if let Some(image) = &args.override_base_image {
                signing.cannot_sign(format!(
                    "--override-base-image {image} replaces the base images this CLI pins"
                ))?;
            }
        }
        let build = |require_pinned: bool| {
            auto_build_for_platforms(
                &target_platforms,
                stack,
                &output_dir,
                show_human_output,
                args.override_base_image.clone(),
                kubernetes_base_platform,
                args.targets.as_deref(),
                require_pinned,
            )
        };
        match build(signing.signing().is_some()).await {
            Err(error) if signing.signing().is_some() && unpinned_base_image(&error) => {
                signing.cannot_sign(error_reason(&error))?;
                build(false).await?;
            }
            result => result?,
        }
    }

    // Re-discover platforms after potential auto-build
    let platforms = if let Some(ref platforms) = args.platforms {
        platforms.clone()
    } else if source_stack.is_none() {
        target_platforms.clone()
    } else if is_dev {
        target_platforms.clone()
    } else if source_stack
        .as_ref()
        .is_some_and(|stack| stack.supported_platforms().is_some())
    {
        // Stack declares its platforms — use them directly (already validated above)
        target_platforms.clone()
    } else {
        let discovered = discover_built_platforms(&output_dir)?;
        if discovered.is_empty() {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "build output".to_string(),
                message:
                    "No built platforms found in .alien directory. Please run `alien build` first."
                        .to_string(),
            }));
        }
        discovered
    };

    let onboarding_inputs = if let Some(stack) = source_stack.as_ref() {
        stack.inputs.clone()
    } else {
        let mut inputs = Vec::new();
        for platform in &platforms {
            for input in load_built_stack(&output_dir, platform)?.inputs {
                if !inputs
                    .iter()
                    .any(|existing: &StackInputDefinition| existing.id == input.id)
                {
                    inputs.push(input);
                }
            }
        }
        inputs
    };

    // Resolve manager for standalone/dev mode (needed for release creation).
    // In platform mode, releases are created directly on the platform API.
    let manager = if ctx.is_standalone() || ctx.is_dev() {
        Some(
            ctx.resolve_manager(&project_link.project_id, &platforms[0])
                .await?,
        )
    } else {
        None
    };
    if let Some(manager) = &manager {
        ensure_manager_channel(manager, &args.channel).await?;
    }

    let git_metadata = if args.no_git {
        None
    } else {
        match collect_git_metadata(&current_dir) {
            Ok(metadata) => Some(metadata),
            Err(e) => {
                info!("Warning: Failed to collect git metadata: {}", e);
                None
            }
        }
    };

    info!(
        "Release configuration loaded in {:.2}s",
        config_started.elapsed().as_secs_f64()
    );

    Ok(ReleaseConfig {
        project_dir: current_dir,
        extension_module_dirs,
        output_dir,
        manager,
        workspace_name,
        project_link,
        git_metadata,
        platforms,
        onboarding_inputs,
        signing,
    })
}

/// Whether `error` is a build refusing a base image this CLI doesn't pin.
fn unpinned_base_image(error: &AlienError<ErrorData>) -> bool {
    let mut current = error.source.as_deref();
    while let Some(error) = current {
        if error.code == "BASE_IMAGE_NOT_PINNED" {
            return true;
        }
        current = error.source.as_deref();
    }
    false
}

/// The innermost message of `error`, which says what went wrong.
fn error_reason(error: &AlienError<ErrorData>) -> String {
    let mut message = error.message.clone();
    let mut current = error.source.as_deref();
    while let Some(error) = current {
        message = error.message.clone();
        current = error.source.as_deref();
    }
    message
}

/// Decide how this release is signed and count the protected deployments
/// that follow its channel.
async fn plan_signing(
    args: &ReleaseArgs,
    ctx: &ExecutionMode,
    project_id: &str,
    dir: &Path,
    interactive: bool,
) -> Result<SigningState> {
    let channel = args.channel.clone();
    if ctx.is_dev() {
        return Ok(SigningState {
            plan: SigningPlan::Unsigned("local development is unsigned".to_string()),
            protected: 0,
            channel,
            promoted: !args.no_promote,
            json: args.json,
            quiet: true,
        });
    }
    // Signing starts only with `alien devices init`, which writes the pin. Without it the
    // release is unsigned exactly as it was before signing existed, and asks the control
    // plane nothing about it: any protected install refuses an unsigned release itself.
    if RepoSigning::read(dir)?.is_none() {
        return Ok(SigningState {
            plan: SigningPlan::Unsigned(signing::release::signing_off_hint()),
            protected: 0,
            channel,
            promoted: !args.no_promote,
            json: args.json,
            quiet: false,
        });
    }
    let api = SigningApi::from_context(ctx).await?;
    let protected = protected_following(ctx, project_id, &channel).await?;
    // Planning may show a recovery code or a pairing code; progress drawn
    // meanwhile would erase it.
    let progress = crate::ui::pause_progress();
    let plan = signing::release::plan(&api, dir, interactive, args.signing_algorithm).await?;
    drop(progress);
    Ok(SigningState {
        plan,
        protected,
        channel,
        promoted: !args.no_promote,
        json: args.json,
        quiet: false,
    })
}

/// How many protected deployments of the project follow `channel`: those
/// whose setup pins a fingerprint for it. A protected deployment that
/// doesn't say which channel it follows is counted, so a release that can't
/// be signed never slips past one.
async fn protected_following(ctx: &ExecutionMode, project_id: &str, channel: &str) -> Result<u64> {
    let mut query = signing::api::project_query(ctx, project_id).await?;
    query.push(("limit".to_string(), "100".to_string()));
    let mut count = 0;
    let mut cursor: Option<String> = None;
    loop {
        let mut page_query = query.clone();
        if let Some(cursor) = &cursor {
            page_query.push(("cursor".to_string(), cursor.clone()));
        }
        let page = signing::api::get_json(ctx, "/v1/deployments", &page_query).await?;
        for item in page["items"].as_array().into_iter().flatten() {
            let pinned = item["stackSettings"]["signing"]["channel"].as_str();
            let protected = item["protected"].as_bool() == Some(true) || pinned.is_some();
            if protected && pinned.is_none_or(|pinned| pinned == channel) {
                count += 1;
            }
        }
        cursor = page["nextCursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            return Ok(count);
        }
    }
}

/// The enforcer builds the release now on `channel` pins, with its id, when
/// that release is signed.
async fn previous_components(
    ctx: &ExecutionMode,
    chain: &alien_signing::SignerChain,
    project_id: &str,
    channel: &str,
) -> Result<
    Option<(
        String,
        std::result::Result<BTreeMap<String, String>, String>,
    )>,
> {
    let query = signing::api::project_query(ctx, project_id).await?;
    let channels = signing::api::get_json(ctx, "/v1/release-channels", &query).await?;
    let Some(release_id) = channels["items"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["name"].as_str() == Some(channel))
        .and_then(|item| item["currentReleaseId"].as_str())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let release =
        signing::api::get_json(ctx, &format!("/v1/releases/{release_id}"), &query).await?;
    let Some(statement) = release["signedStacks"]
        .as_object()
        .and_then(|stacks| stacks.values().next())
    else {
        return Ok(None);
    };
    let statement: alien_signing::SignedStatement = serde_json::from_value(statement.clone())
        .into_alien_error()
        .context(ErrorData::ApiRequestFailed {
            message: format!("Release {release_id} carries a statement that doesn't parse"),
            url: None,
        })?;
    // The control plane's word until it checks out against the device list.
    let checked = statement
        .open()
        .map_err(|error| format!("it doesn't open ({error})"))
        .and_then(|opened| {
            signing::check_statement(chain, &opened, alien_signing::Kind::Release, None)?;
            let body: alien_signing::ReleaseBody = opened
                .body()
                .map_err(|error| format!("its body doesn't parse ({error})"))?;
            if body.channel != channel {
                return Err(format!("it is signed for channel {}", body.channel));
            }
            Ok(body.components)
        });
    Ok(Some((release_id, checked)))
}

/// Core release logic for console mode.
async fn release_task(args: ReleaseArgs, ctx: ExecutionMode) -> Result<ReleaseResult> {
    let is_dev = ctx.is_dev();
    let no_promote = args.no_promote;
    let config = AlienEvent::LoadingConfiguration
        .in_scope(|_| async { load_release_config(&args, &ctx, true, true).await })
        .await?;

    let platforms_label = format_platform_summary(&config.platforms);
    let onboard_hint = onboard_command_hint(&config);
    let project_link = config.project_link.clone();
    println!(
        "{}",
        contextual_heading(
            "Releasing",
            &config.project_link.project_name,
            &[("for", &platforms_label)],
        )
    );

    let channel = args.channel.clone();
    let outcome = release_task_core(args, config, &ctx).await?;
    let release_id = outcome.release_id.clone();
    match &outcome.signed_by {
        Some(signer) if !no_promote => {
            println!("✓ Release {release_id} · signed by {signer} · {channel}")
        }
        Some(signer) => println!("✓ Release {release_id} · signed by {signer}"),
        None => {
            println!("{}", success_line("Release created."));
            println!("{} {}", dim_label("Release"), release_id);
        }
    }
    if no_promote {
        println!("No channel changed. No deployment updates scheduled.");
        println!(
            "{} {}",
            dim_label("Next"),
            command(&promote_command_hint(&ctx, &project_link, &release_id))
        );
    } else if !is_dev {
        println!("{}", dim_label("Next create a deployment link:"));
        println!("  {}", command(&onboard_hint));
        println!("{} {}", dim_label("Then"), command("alien deployments ls"));
    }
    Ok(release_id)
}

/// For `alien dev release`, which runs apart from the dev server: records the folders this
/// release found its bundles beside, for the server's controller lookup. Written before the
/// release is posted, so the server never runs a release the record does not cover.
fn record_dev_module_dirs(
    ctx: &ExecutionMode,
    project_dir: &Path,
    dirs: Option<&[PathBuf]>,
) -> Result<()> {
    match dirs {
        Some(dirs) if ctx.is_dev() => crate::commands::dev_helpers::record_released_module_dirs(
            &project_dir.join(".alien"),
            dirs,
        ),
        _ => Ok(()),
    }
}

/// Core release logic shared by all output modes.
///
/// Always uses the manager SDK to create the release — no mode branching.
/// `ctx` is needed to resolve per-platform repository names in platform mode.
async fn release_task_core(
    args: ReleaseArgs,
    config: ReleaseConfig,
    ctx: &ExecutionMode,
) -> Result<ReleaseOutcome> {
    let release_started = Instant::now();
    let ReleaseConfig {
        project_dir,
        extension_module_dirs,
        output_dir,
        manager,
        project_link,
        git_metadata,
        platforms: platforms_to_release,
        ..
    } = config;
    // Process each platform: load stack, push images, collect pushed stacks
    let mut stack_by_platform = ManagerStackByPlatform {
        aws: None,
        gcp: None,
        azure: None,
        kubernetes: None,
        machines: None,
        local: None,
        test: None,
    };
    // From the modules alien.ts imported, or found once a built stack lists an extension.
    let mut extension_module_dirs = extension_module_dirs;
    let mut checked_extensions = std::collections::HashSet::new();
    let mut extension_uploads = Vec::new();
    let mut signing = config.signing;
    let mut pushed_stacks: Vec<(Platform, Stack)> = Vec::new();

    for platform_str in &platforms_to_release {
        let platform_started = Instant::now();
        info!("Processing {} platform...", platform_str);

        // Parse platform
        let platform = Platform::from_str(platform_str).map_err(|e| {
            AlienError::new(ErrorData::ValidationError {
                field: "platform".to_string(),
                message: e,
            })
        })?;

        // Load built stack
        let mut built_stack = load_built_stack(&output_dir, platform_str)?;
        signing.unsigned_with_extensions(&built_stack)?;
        if args.prebuilt {
            check_prebuilt_stack(&built_stack, platform).await?;
        }
        let unchecked: Vec<_> = built_stack
            .extensions
            .iter()
            .filter(|extension| checked_extensions.insert(extension.digest.clone()))
            .cloned()
            .collect();
        if !unchecked.is_empty() {
            let module_dirs = extension_module_dirs.get_or_insert_with(|| {
                crate::commands::extensions::release::local_module_dirs(&project_dir)
            });
            extension_uploads.extend(
                crate::commands::extensions::release::check_listed(&unchecked, module_dirs).await?,
            );
        }

        // Push images if needed (the test platform skips pushing). --prebuilt skips the build,
        // not the push: it reuses already-pushed artifacts via the cache and pushes any local ones.
        // Local platform pushes to a cloud registry — the alien-operator pulls from it.
        let pushed_stack = if platform != Platform::Test {
            if args.prebuilt {
                rebase_prebuilt_stack_image_paths(&mut built_stack, &output_dir)?;
            }

            let (pushed, unpinned) = push_platform_stack(
                &args,
                ctx,
                &project_link.project_id,
                platform,
                built_stack,
                &output_dir,
                signing.signing().is_some(),
            )
            .await?;
            if let Some(reason) = unpinned {
                signing.cannot_sign(reason)?;
            }
            pushed
        } else {
            built_stack
        };

        // Convert to JSON for the API
        let stack_json = serde_json::to_value(&pushed_stack)
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "serialize".to_string(),
                reason: format!("Failed to serialize pushed stack for {}", platform_str),
            })?;

        // Store in the appropriate platform field
        match platform {
            Platform::Aws => stack_by_platform.aws = Some(stack_json),
            Platform::Gcp => stack_by_platform.gcp = Some(stack_json),
            Platform::Azure => stack_by_platform.azure = Some(stack_json),
            Platform::Kubernetes => stack_by_platform.kubernetes = Some(stack_json),
            Platform::Machines => stack_by_platform.machines = Some(stack_json),
            Platform::Local => stack_by_platform.local = Some(stack_json),
            Platform::Test => stack_by_platform.test = Some(stack_json),
        }
        pushed_stacks.push((platform, pushed_stack));

        info!(
            "   ✓ {} platform ready in {:.2}s",
            platform_str,
            platform_started.elapsed().as_secs_f64()
        );
    }

    let signed = sign_release(ctx, &project_link.project_id, &mut signing, pushed_stacks).await?;
    let mut signed_stacks = HashMap::new();
    let mut setup_templates = HashMap::new();
    for (platform, statement, setup) in signed {
        signed_stacks.insert(platform.as_str().to_string(), manager_statement(&statement));
        setup_templates.insert(platform.as_str().to_string(), setup);
    }

    // Create release
    let create_release_started = Instant::now();
    let release_id = if let Some(ref manager) = manager {
        // Standalone/Dev mode: create release on the manager
        let sdk_git_metadata = git_metadata.and_then(|m| {
            m.0.map(|inner| alien_manager_api::types::GitMetadata {
                commit_sha: inner.commit_sha.map(|s| s.to_string()),
                commit_ref: inner.commit_ref.map(|s| s.to_string()),
                commit_message: inner.commit_message.map(|s| s.to_string()),
            })
        });
        record_dev_module_dirs(ctx, &project_dir, extension_module_dirs.as_deref())?;
        if ctx.is_dev() {
            crate::commands::dev_helpers::keep_released_controllers(
                &project_dir.join(".alien"),
                &extension_uploads,
            )?;
        }
        crate::commands::extensions::upload::upload_to_manager(
            &manager.http_client,
            &manager.manager_url,
            &project_link.project_id,
            &extension_uploads,
        )
        .await?;
        create_manager_release(
            manager,
            &project_link.project_id,
            stack_by_platform,
            signed_stacks,
            setup_templates,
            sdk_git_metadata,
            &args.channel,
        )
        .await?
    } else {
        // Platform mode: create release directly on the platform API
        #[cfg(feature = "platform")]
        {
            let workspace_query = ctx.resolve_workspace_query_with_bootstrap(false).await?;
            if !extension_uploads.is_empty() {
                let http = ctx.auth_http().await?;
                crate::commands::extensions::upload::upload_to_platform(
                    http.reqwest_client(),
                    &http.base_url,
                    workspace_query.as_deref(),
                    &project_link.project_id,
                    &extension_uploads,
                )
                .await?;
            }
            create_platform_release(
                ctx,
                &project_link.project_id,
                workspace_query.as_deref(),
                stack_by_platform,
                signed_stacks,
                setup_templates,
                git_metadata,
                (!args.no_promote).then_some(args.channel.as_str()),
                args.title.as_deref(),
            )
            .await?
        }
        #[cfg(not(feature = "platform"))]
        {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "Platform mode requires the 'platform' feature".to_string(),
            }));
        }
    };
    info!(
        "Release creation API call completed in {:.2}s",
        create_release_started.elapsed().as_secs_f64()
    );
    info!(
        "Release task core completed in {:.2}s",
        release_started.elapsed().as_secs_f64()
    );

    let (signed_by, not_signed) = match &signing.plan {
        SigningPlan::Sign(signer) => (Some(signer.signer.id().to_string()), None),
        SigningPlan::Unsigned(reason) | SigningPlan::Requested(reason) => {
            (None, (!signing.quiet).then(|| reason.clone()))
        }
    };
    Ok(ReleaseOutcome {
        release_id,
        signed_by,
        not_signed,
    })
}

/// Setup template bytes (base64) by template name, as the release uploads them.
type SetupUpload = HashMap<String, String>;

/// Sign every platform's pushed stack, or say in one line why the release
/// goes out unsigned. Enforcer builds that changed since the release now on
/// the channel are listed before the signature is asked for. Each statement
/// comes with the setup template bytes whose digests it signs.
async fn sign_release(
    ctx: &ExecutionMode,
    project_id: &str,
    signing: &mut SigningState,
    pushed: Vec<(Platform, Stack)>,
) -> Result<Vec<(Platform, alien_core::SignedStatement, SetupUpload)>> {
    // What's signed and the touch or PIN prompt stay on screen while the
    // device waits.
    let _progress = crate::ui::pause_progress();
    let mut bodies = Vec::new();
    let mut uploads: HashMap<Platform, SetupUpload> = HashMap::new();
    if let Some(signer) = signing.signing() {
        let fingerprint = signer
            .chain
            .digest_of(1)
            .map(alien_signing::fingerprint)
            .ok_or_else(|| {
                AlienError::new(ErrorData::SigningFailed {
                    message: "The verified device list has no version 1".to_string(),
                })
            })?;
        let settings = alien_core::StackSigning {
            fingerprint,
            channel: signing.channel.clone(),
        };
        let components = signing::release::enforcer_digests()?;
        let mut refused = None;
        let api = signing::api::SigningApi::from_context(ctx).await?;
        let hosting = match api.setup_hosting(project_id).await {
            Ok(hosting) => {
                signing.say(&format!(
                    "  {}",
                    signing::release::hosting_summary(&hosting)
                ));
                Some(hosting)
            }
            Err(error) => {
                refused = Some(error_reason(&error));
                None
            }
        };
        for (platform, stack) in pushed {
            let Some(hosting) = &hosting else { break };
            let built = match signing::release::setup_templates(
                &stack,
                platform,
                &settings,
                hosting,
                alien_core::SetupPins::compiled_in(),
            )
            .await
            {
                Ok(rendered) => {
                    uploads.insert(platform, signing::release::setup_upload(&rendered));
                    signing::release::body(
                        platform,
                        &stack,
                        &signing.channel,
                        &components,
                        signing::release::signed_setup(&rendered),
                    )
                }
                Err(error) => Err(error),
            };
            match built {
                Ok(body) => bodies.push((platform, stack, body)),
                Err(error) => {
                    refused = Some(format!("{}: {}", platform.as_str(), error_reason(&error)));
                    break;
                }
            }
        }
        if let Some(reason) = refused {
            signing.cannot_sign(reason)?;
        } else if let Some((release, previous)) =
            previous_components(ctx, &signer.chain, project_id, &signing.channel).await?
        {
            match previous {
                Ok(previous) => {
                    let changes = signing::release::component_changes(&previous, &components);
                    if !changes.is_empty() {
                        signing.say(&format!("  Enforcer builds change since {release}:"));
                        for change in changes {
                            signing.say(&format!("    {change}"));
                        }
                    }
                }
                Err(reason) => signing.say(&format!(
                    "  ! {release}, now on {}, doesn't check out against the device list: {reason}. Enforcer build changes since it aren't shown.",
                    signing.channel
                )),
            }
        }
    }
    let Some(signer) = signing.signing() else {
        if let SigningPlan::Unsigned(reason) = &signing.plan {
            if !signing.quiet {
                signing.say(&format!("  not signed: {reason}"));
            }
        }
        return Ok(Vec::new());
    };
    let deployments = format!(
        "{} protected deployment{}",
        signing.protected,
        if signing.protected == 1 { "" } else { "s" }
    );
    signing.say(&if signing.promoted {
        format!("  Releasing to {} · {deployments} will run it", signing.channel)
    } else {
        format!(
            "  Signing for {} without promoting it · no deployment runs it until it's promoted ({deployments} follow {})",
            signing.channel, signing.channel
        )
    });
    if let Some(gesture) = signer.signer.gesture() {
        let prompt = format!("  {gesture} to sign ▸ ");
        if signing.json {
            eprint!("{prompt}");
        } else {
            print!("{prompt}");
            std::io::stdout().flush().into_alien_error().context(
                ErrorData::CliInteractionFailed {
                    message: "Failed to show the signing prompt".to_string(),
                },
            )?;
        }
    }
    let statements = signing::release::sign_all(signer, bodies)?;
    if signer.signer.gesture().is_some() {
        signing.say("✓");
    }
    statements
        .into_iter()
        .map(|(platform, statement)| {
            let setup = uploads.remove(&platform).ok_or_else(|| {
                AlienError::new(ErrorData::SigningFailed {
                    message: format!("The {} setup templates went missing", platform.as_str()),
                })
            })?;
            Ok((platform, statement, setup))
        })
        .collect()
}

/// The manager SDK's copy of a signed statement. Both are the same two
/// strings; the payload is carried, never re-encoded.
fn manager_statement(
    statement: &alien_core::SignedStatement,
) -> alien_manager_api::types::SignedStatement {
    alien_manager_api::types::SignedStatement {
        payload: statement.payload.clone(),
        signatures: statement
            .signatures
            .iter()
            .map(|signature| alien_manager_api::types::Signature {
                signer: signature.signer.clone(),
                sig: signature.sig.clone(),
            })
            .collect(),
    }
}

/// Fail before building when a manager you run has no such channel.
/// `production` always exists: the first release creates it.
async fn ensure_manager_channel(manager: &ManagerContext, channel: &str) -> Result<()> {
    if channel == "production" {
        return Ok(());
    }
    let channels = manager
        .client
        .list_manager_release_channels()
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "listing release channels".to_string(),
            url: None,
        })?
        .into_inner();
    if channels.items.iter().any(|item| item.name == channel) {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::ValidationError {
        field: "channel".to_string(),
        message: format!(
            "No channel named '{channel}'. Create it with `alien releases create-channel {channel}`."
        ),
    }))
}

/// Create a release on the manager
#[alien_event(AlienEvent::CreatingRelease {
    project: "release".to_string(),
})]
async fn create_manager_release(
    manager: &ManagerContext,
    project_id: &str,
    stack: ManagerStackByPlatform,
    signed_stacks: HashMap<String, alien_manager_api::types::SignedStatement>,
    setup_templates: HashMap<String, SetupUpload>,
    git_metadata: Option<alien_manager_api::types::GitMetadata>,
    channel: &str,
) -> Result<String> {
    info!("Creating release on manager...");

    let response = manager
        .client
        .create_release()
        .body(ManagerCreateReleaseRequest {
            stack,
            git_metadata,
            project_id: project_id.to_string(),
            channel: Some(channel.to_string()),
            signed_stacks,
            setup_templates,
        })
        .send()
        .await
        .into_sdk_error()
        .await
        .context(ErrorData::ApiRequestFailed {
            message: "Failed to create release".to_string(),
            url: None,
        })?;

    let release_id = response.id.clone();

    info!("Release created successfully!");
    info!("   ID: {}", release_id);

    Ok(release_id)
}

/// Create a release directly on the platform API (platform mode).
///
/// In platform mode, releases go directly to the platform API because
/// different platforms may push through different managers. The platform API
/// stores the full multi-platform release.
#[cfg(feature = "platform")]
async fn create_platform_release(
    ctx: &ExecutionMode,
    project_id: &str,
    workspace: Option<&str>,
    stack: ManagerStackByPlatform,
    signed_stacks: HashMap<String, alien_manager_api::types::SignedStatement>,
    setup_templates: HashMap<String, SetupUpload>,
    git_metadata: Option<GitMetadata>,
    channel: Option<&str>,
    title: Option<&str>,
) -> Result<String> {
    use alien_platform_api::SdkResultExt as PlatformSdkResultExt;

    info!("Creating release on platform API...");

    let http = ctx.auth_http().await?;
    let platform_client = http.sdk_client();

    // Convert manager SDK StackByPlatform to platform SDK StackByPlatform (serde roundtrip)
    let stack_json =
        serde_json::to_value(&stack)
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to serialize stack".to_string(),
                url: None,
            })?;
    let platform_stack: alien_platform_api::types::StackByPlatform =
        serde_json::from_value(stack_json)
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to convert stack to platform format".to_string(),
                url: None,
            })?;

    let channel = channel.map(parse_release_channel_name).transpose()?;
    let promote = channel.is_some();
    let body = alien_platform_api::types::CreateReleaseRequest::builder()
        .project(project_id.to_string())
        .stack(platform_stack)
        .channel(channel)
        .promote(promote)
        .git_metadata(git_metadata)
        .title(parse_release_title(title)?);
    let body = alien_platform_api::types::CreateReleaseRequest::try_from(body).map_err(|e| {
        AlienError::new(ErrorData::ApiRequestFailed {
            message: format!("Failed to build release request: {}", e),
            url: None,
        })
    })?;

    let release_id = if signed_stacks.is_empty() {
        let mut request = platform_client.create_release();
        if let Some(workspace) = workspace {
            let workspace_param = alien_platform_api::types::CreateReleaseWorkspace::try_from(
                workspace,
            )
            .map_err(|e| {
                AlienError::new(ErrorData::ValidationError {
                    field: "workspace".to_string(),
                    message: format!("Invalid workspace: {}", e),
                })
            })?;
            request = request.workspace(&workspace_param);
        }
        let response = request.body(body).send().await.into_sdk_error().context(
            ErrorData::ApiRequestFailed {
                message: "Failed to create release on platform API".to_string(),
                url: None,
            },
        )?;
        response.id.to_string()
    } else {
        // The signed statements and the setup template bytes they digest
        // travel byte for byte beside the stack. The generated client
        // doesn't carry them, so the request is sent as JSON with the same
        // body plus `signedStacks` and `setupTemplates`.
        let mut json = serde_json::to_value(&body).into_alien_error().context(
            ErrorData::ApiRequestFailed {
                message: "Failed to serialize the release request".to_string(),
                url: None,
            },
        )?;
        json["signedStacks"] = serde_json::to_value(&signed_stacks)
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to carry the signed statements".to_string(),
                url: None,
            })?;
        json["setupTemplates"] = serde_json::to_value(&setup_templates)
            .into_alien_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to carry the setup templates".to_string(),
                url: None,
            })?;
        let url = format!("{}/v1/releases", http.base_url.trim_end_matches('/'));
        let mut request = http.client.post(&url).json(&json);
        if let Some(workspace) = workspace {
            request = request.query(&[("workspace", workspace)]);
        }
        let response =
            request
                .send()
                .await
                .into_alien_error()
                .context(ErrorData::ApiRequestFailed {
                    message: "Failed to create release on platform API".to_string(),
                    url: Some(url.clone()),
                })?;
        let status = response.status();
        let text =
            response
                .text()
                .await
                .into_alien_error()
                .context(ErrorData::ApiRequestFailed {
                    message: format!("Failed to read the platform API's response (HTTP {status})"),
                    url: Some(url.clone()),
                })?;
        if !status.is_success() {
            return Err(AlienError::new(ErrorData::ApiRequestFailed {
                message: format!(
                    "The platform refused the signed release (HTTP {status}): {}",
                    refusal_reason(&text)
                ),
                url: Some(url),
            }));
        }
        let created: serde_json::Value = serde_json::from_str(&text).into_alien_error().context(
            ErrorData::ApiRequestFailed {
                message: "The platform API's release response is not JSON".to_string(),
                url: Some(url.clone()),
            },
        )?;
        created["id"].as_str().map(str::to_string).ok_or_else(|| {
            AlienError::new(ErrorData::ApiRequestFailed {
                message: "The platform API's release response has no id".to_string(),
                url: Some(url),
            })
        })?
    };

    info!("Release created successfully!");
    info!("   ID: {}", release_id);

    Ok(release_id)
}

/// The reason in an API error body (its `message`), as the API wrote it;
/// the whole body when it has none.
fn refusal_reason(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|error| error["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.to_string())
}

/// Result of a stackless declare.
struct DeclaredRelease {
    release_id: String,
    project_link: crate::project_link::ProjectLink,
}

/// Declare a stackless release: record a `(project, version)` release with git
/// metadata and no stack — no build, no push. Used to declare/enrich the release
/// an operate (BYOC) environment runs. Platform mode only (the manager create path
/// still requires a stack).
async fn release_declare(args: &ReleaseArgs, ctx: &ExecutionMode) -> Result<DeclaredRelease> {
    let version = args
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            AlienError::new(ErrorData::ValidationError {
                field: "version".to_string(),
                message: "--version is required when declaring a stackless release (--no-stack)"
                    .to_string(),
            })
        })?
        .to_string();

    if ctx.is_standalone() || ctx.is_dev() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "This manager doesn't support stackless releases (--no-stack).".to_string(),
        }));
    }

    let (_project_id, project_link) = ctx.resolve_project(args.project.as_deref(), false).await?;
    let git_metadata = if args.no_git {
        None
    } else {
        let current_dir = get_current_dir()?;
        match collect_git_metadata(&current_dir) {
            Ok(metadata) => Some(metadata),
            Err(e) => {
                info!("Warning: Failed to collect git metadata: {}", e);
                None
            }
        }
    };

    #[cfg(feature = "platform")]
    {
        let workspace_query = ctx.resolve_workspace_query_with_bootstrap(false).await?;
        if !args.no_promote {
            ensure_release_channel_exists(
                &ctx.auth_http().await?,
                workspace_query.as_deref(),
                &project_link.project_id,
                &args.channel,
            )
            .await?;
        }
        let release_id = declare_platform_release(
            ctx,
            &project_link.project_id,
            workspace_query.as_deref(),
            &version,
            git_metadata,
            (!args.no_promote).then_some(args.channel.as_str()),
            args.title.as_deref(),
        )
        .await?;
        Ok(DeclaredRelease {
            release_id,
            project_link,
        })
    }
    #[cfg(not(feature = "platform"))]
    {
        let _ = (git_metadata, version, project_link);
        Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Platform mode requires the 'platform' feature".to_string(),
        }))
    }
}

/// Create/enrich a stackless release directly on the platform API (no stack).
#[cfg(feature = "platform")]
async fn declare_platform_release(
    ctx: &ExecutionMode,
    project_id: &str,
    workspace: Option<&str>,
    version: &str,
    git_metadata: Option<GitMetadata>,
    channel: Option<&str>,
    title: Option<&str>,
) -> Result<String> {
    use alien_platform_api::SdkResultExt as PlatformSdkResultExt;

    info!("Declaring stackless release on platform API...");

    let http = ctx.auth_http().await?;
    let platform_client = http.sdk_client();

    // No `.stack(...)` — a stackless release is a version identity only.
    let channel = channel.map(parse_release_channel_name).transpose()?;
    let promote = channel.is_some();
    let version = alien_platform_api::types::CreateReleaseRequestVersion::try_from(version)
        .map_err(|error| {
            AlienError::new(ErrorData::ValidationError {
                field: "version".to_string(),
                message: format!("Invalid release version: {error}"),
            })
        })?;
    let body = alien_platform_api::types::CreateReleaseRequest::builder()
        .project(project_id.to_string())
        .version(version)
        .channel(channel)
        .promote(promote)
        .git_metadata(git_metadata)
        .title(parse_release_title(title)?);

    let body = alien_platform_api::types::CreateReleaseRequest::try_from(body).map_err(|e| {
        AlienError::new(ErrorData::ApiRequestFailed {
            message: format!("Failed to build release request: {}", e),
            url: None,
        })
    })?;

    let mut request = platform_client.create_release();
    if let Some(workspace) = workspace {
        let workspace_param = alien_platform_api::types::CreateReleaseWorkspace::try_from(
            workspace,
        )
        .map_err(|e| {
            AlienError::new(ErrorData::ValidationError {
                field: "workspace".to_string(),
                message: format!("Invalid workspace: {}", e),
            })
        })?;
        request = request.workspace(&workspace_param);
    }

    let response =
        request
            .body(body)
            .send()
            .await
            .into_sdk_error()
            .context(ErrorData::ApiRequestFailed {
                message: "Failed to declare release on platform API".to_string(),
                url: None,
            })?;

    let release_id = response.id.to_string();
    info!("Release declared: {}", release_id);
    Ok(release_id)
}

/// Discover which platforms have been built
fn discover_built_platforms(output_dir: &PathBuf) -> Result<Vec<String>> {
    let build_dir = output_dir.join("build");
    if !build_dir.exists() {
        return Ok(Vec::new());
    }

    let mut platforms = Vec::new();
    for platform in Platform::DEPLOYABLE {
        let stack_file = build_dir.join(platform.as_str()).join("stack.json");
        if stack_file.exists() {
            platforms.push(platform.as_str().to_string());
        }
    }

    Ok(platforms)
}

/// True if any ComputeCluster in this stack has a capacity group with
/// `nestedVirtualization: true`. On AWS this implies x86_64 — nested
/// virtualization is not available on Graviton, so a build targeting
/// `linux-arm64` (the AWS default) for such a stack would produce an image
/// the deploy can't actually run.
fn stack_requires_x86_64_on_aws(stack: &Stack) -> bool {
    use alien_core::ComputeCluster;
    stack.resources().any(|(_, entry)| {
        entry
            .config
            .downcast_ref::<ComputeCluster>()
            .is_some_and(|cluster| {
                cluster
                    .capacity_groups
                    .iter()
                    .any(|g| g.nested_virtualization == Some(true))
            })
    })
}

async fn auto_build_for_platforms(
    platform_strs: &[String],
    stack: &Stack,
    output_dir: &PathBuf,
    _show_human_output: bool,
    override_base_image: Option<String>,
    kubernetes_base_platform: Option<Platform>,
    user_targets: Option<&[String]>,
    require_pinned_base_images: bool,
) -> Result<()> {
    let stack_needs_x86_64_on_aws = stack_requires_x86_64_on_aws(stack);

    let mut plans = Vec::new();
    for platform_str in platform_strs {
        // Resolve targets in priority order:
        //   1. Explicit --targets always wins
        //   2. AWS + nested-virt in the stack → linux-x64 (the only AWS
        //      target that supports nested virt today)
        //   3. None → let alien-build pick the platform default
        let effective_targets = if let Some(targets) = user_targets {
            Some(targets.to_vec())
        } else if platform_str.eq_ignore_ascii_case("aws") && stack_needs_x86_64_on_aws {
            tracing::info!(
                "AWS daemon requires nested virtualization; defaulting target to linux-x64 \
                 (override with `alien release --targets <...>`)."
            );
            Some(vec!["linux-x64".to_string()])
        } else {
            None
        };

        let mut settings = auto_build_settings_for_platform(
            platform_str,
            output_dir,
            override_base_image.clone(),
            kubernetes_base_platform,
            effective_targets,
        )?;
        // A signed release builds only from base images this CLI pins.
        settings.require_pinned_base_images = require_pinned_base_images;
        plans.push(AutoBuildPlan {
            platform: platform_str.clone(),
            settings,
        });
    }

    let groups = group_auto_builds(plans);
    if groups.len() > 1 {
        info!(
            "Auto-building {} independent target group(s) in parallel",
            groups.len()
        );
    }

    let group_futures = groups.into_iter().map(|group| {
        let stack = stack.clone();
        async move {
            for plan in group {
                let platform_build_started = Instant::now();
                alien_build::build_stack(stack.clone(), &plan.settings)
                    .await
                    .context(ErrorData::BuildFailed)?;
                info!(
                    "Auto-build for platform '{}' completed in {:.2}s",
                    plan.platform,
                    platform_build_started.elapsed().as_secs_f64()
                );
            }
            Ok::<_, AlienError<ErrorData>>(())
        }
    });

    futures::future::try_join_all(group_futures).await?;
    Ok(())
}

fn auto_build_settings_for_platform(
    platform_str: &str,
    output_dir: &PathBuf,
    override_base_image: Option<String>,
    kubernetes_base_platform: Option<Platform>,
    effective_targets: Option<Vec<String>>,
) -> Result<alien_build::settings::BuildSettings> {
    let platform = Platform::from_str(platform_str).map_err(|e| {
        AlienError::new(ErrorData::ValidationError {
            field: "platform".to_string(),
            message: e,
        })
    })?;

    let platform_build_settings = match platform {
        Platform::Aws => alien_build::settings::PlatformBuildSettings::Aws {
            managing_account_id: None,
        },
        Platform::Gcp => alien_build::settings::PlatformBuildSettings::Gcp {},
        Platform::Azure => alien_build::settings::PlatformBuildSettings::Azure {},
        Platform::Kubernetes => alien_build::settings::PlatformBuildSettings::Kubernetes {
            base_platform: kubernetes_base_platform,
        },
        Platform::Machines => alien_build::settings::PlatformBuildSettings::Machines {},
        Platform::Local => alien_build::settings::PlatformBuildSettings::Local {},
        Platform::Test => alien_build::settings::PlatformBuildSettings::Test {},
    };

    // Resolve targets in priority order:
    //   1. The caller (release_task) passed an effective_targets list (either
    //      --targets verbatim or a stack-aware default like x86_64-for-nested-virt).
    //   2. Local releases target Linux install hosts. Same-host development
    //      builds can still use `alien build --platform local` defaults.
    //   3. Otherwise pass None and let alien-build apply its platform default.
    let targets = if let Some(targets) = effective_targets {
        Some(
            targets
                .iter()
                .map(|t| parse_target(t))
                .collect::<Result<Vec<_>>>()?,
        )
    } else if matches!(platform, Platform::Local) {
        Some(alien_core::BinaryTarget::LINUX.to_vec())
    } else {
        None
    };

    Ok(alien_build::settings::BuildSettings {
        output_directory: output_dir.to_str().unwrap().to_string(),
        platform: platform_build_settings,
        targets,
        cache_url: None,
        override_base_image,
        debug_mode: false,
        rebuild: false,
        pull_base_images: false,
        require_pinned_base_images: false,
    })
}

fn parse_target(target_str: &str) -> Result<alien_core::BinaryTarget> {
    use alien_core::BinaryTarget;
    match target_str.to_ascii_lowercase().as_str() {
        "windows-x64" => Ok(BinaryTarget::WindowsX64),
        "linux-x64" => Ok(BinaryTarget::LinuxX64),
        "linux-arm64" => Ok(BinaryTarget::LinuxArm64),
        "darwin-arm64" => Ok(BinaryTarget::DarwinArm64),
        _ => Err(AlienError::new(ErrorData::ValidationError {
            field: "targets".to_string(),
            message: format!(
                "Unknown target '{target_str}'. Supported targets: \
                 windows-x64, linux-x64, linux-arm64, darwin-arm64"
            ),
        })),
    }
}

fn group_auto_builds(plans: Vec<AutoBuildPlan>) -> Vec<Vec<AutoBuildPlan>> {
    let mut groups: Vec<(String, Vec<AutoBuildPlan>)> = Vec::new();

    for plan in plans {
        let key = auto_build_target_group_key(&plan.settings);
        if let Some((_, group)) = groups.iter_mut().find(|(group_key, _)| *group_key == key) {
            group.push(plan);
        } else {
            groups.push((key, vec![plan]));
        }
    }

    groups.into_iter().map(|(_, group)| group).collect()
}

fn auto_build_target_group_key(settings: &alien_build::settings::BuildSettings) -> String {
    settings
        .get_targets()
        .iter()
        .map(|target| target.runtime_platform_id())
        .collect::<Vec<_>>()
        .join(",")
}

/// Load a built stack from .alien/build/{platform}/stack.json
/// `alien build` runs the build-time preflights; `--prebuilt` skips the build, so a stack saved
/// by an older CLI would otherwise become a new release without the checks added since.
async fn check_prebuilt_stack(stack: &Stack, platform: Platform) -> Result<()> {
    alien_preflights::runner::PreflightRunner::new()
        .run_prebuilt_release_checks(stack, platform)
        .await
        .map_err(|error| {
            // Keeps the preflight error as the source: its check results are what the CLI lists.
            let message = error.to_string();
            error.context(ErrorData::ConfigurationError { message })
        })?;
    Ok(())
}

fn load_built_stack(output_dir: &PathBuf, platform: &str) -> Result<Stack> {
    let stack_file = output_dir.join("build").join(platform).join("stack.json");

    if !stack_file.exists() {
        return Err(AlienError::new(ErrorData::FileOperationFailed {
            operation: "read".to_string(),
            file_path: stack_file.display().to_string(),
            reason: format!(
                "stack.json not found for platform {}. Run 'alien build --platform {}' first.",
                platform, platform
            ),
        }));
    }

    let content = fs::read_to_string(&stack_file).into_alien_error().context(
        ErrorData::FileOperationFailed {
            operation: "read".to_string(),
            file_path: stack_file.display().to_string(),
            reason: format!("Failed to read stack.json for platform {}", platform),
        },
    )?;

    // Parse as Stack
    let stack: Stack =
        serde_json::from_str(&content)
            .into_alien_error()
            .context(ErrorData::JsonError {
                operation: "deserialization".to_string(),
                reason: format!("Failed to parse stack.json for platform {}", platform),
            })?;

    Ok(stack)
}

/// Where a platform's images are pushed.
struct PushDestinations {
    settings: PushSettings,
    /// Registry host deployments pull from, when it differs from the one pushed through.
    public_registry_host: Option<String>,
    sandbox_repository: Option<String>,
    /// Repository for container and daemon images when the manager stores them apart from the
    /// project repository; see [`provision_proxy_only_push_repository`].
    proxy_only_repository: Option<String>,
    /// The manager that serves this registry, or none when the caller named the repository.
    manager: Option<ManagerContext>,
}

impl PushDestinations {
    fn image_destinations(&self) -> ImageDestinations<'_> {
        ImageDestinations {
            sandbox: self.sandbox_repository.as_deref(),
            proxy_only: self.proxy_only_repository.as_deref(),
        }
    }
}

/// Resolves the platform's push destinations. Each cloud platform has its own registry prefix
/// (ECR, GAR, ACR, local Docker); in platform mode the manager names the project's repository
/// for this platform.
async fn resolve_push_destinations(
    args: &ReleaseArgs,
    ctx: &ExecutionMode,
    project_id: &str,
    platform: Platform,
    built_stack: &Stack,
) -> Result<PushDestinations> {
    if let Some(image_repo) = &args.image_repo {
        return Ok(PushDestinations {
            settings: create_manual_push_settings(args, image_repo)?,
            public_registry_host: None,
            sandbox_repository: None,
            proxy_only_repository: None,
            manager: None,
        });
    }
    let manager = ctx.resolve_manager(project_id, platform.as_str()).await?;
    manager_push_destinations(manager, ctx, project_id, platform, built_stack).await
}

/// Where `manager` keeps the project's images for `platform`.
async fn manager_push_destinations(
    manager: ManagerContext,
    ctx: &ExecutionMode,
    project_id: &str,
    platform: Platform,
    built_stack: &Stack,
) -> Result<PushDestinations> {
    let (settings, public_registry_host) =
        build_proxy_push_settings(&manager, &platform, project_id).await?;

    let managed_aws_push = platform == Platform::Aws && !ctx.is_dev();
    let needs_sandbox_push = managed_aws_push
        && built_stack.resources().any(|(_, entry)| {
            entry.config.downcast_ref::<Sandbox>().is_some_and(|sandbox| {
                matches!(&sandbox.code, SandboxCode::Image { image, .. } if Path::new(image).is_dir())
            })
        });
    let needs_proxy_only_push = managed_aws_push
        && ctx.is_platform()
        && built_stack.resources().any(|(_, entry)| {
            let image = if let Some(container) = entry.config.downcast_ref::<Container>() {
                match &container.code {
                    ContainerCode::Image { image } => Some(image),
                    ContainerCode::Source { .. } => None,
                }
            } else if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
                match &daemon.code {
                    DaemonCode::Image { image } => Some(image),
                    DaemonCode::Source { .. } => None,
                }
            } else {
                None
            };
            image.is_some_and(|image| Path::new(image).is_dir())
        });
    let sandbox_repository = if needs_sandbox_push {
        provision_sandbox_push_repository(&manager, &platform, project_id, ctx.is_platform())
            .await?
    } else {
        None
    };
    let proxy_only_repository = if needs_proxy_only_push {
        Some(provision_proxy_only_push_repository(&manager, project_id).await?)
    } else {
        None
    };
    Ok(PushDestinations {
        settings,
        public_registry_host,
        sandbox_repository,
        proxy_only_repository,
        manager: Some(manager),
    })
}

/// Pushes the platform's images and returns the stack that names them.
/// With `pin_digests`, every image is pinned to its digest for signing; an
/// image that can't be pinned leaves the stack unpinned, with the reason.
///
/// A manager rollout that renames the registry's repositories can refuse a push to the name
/// resolved before it. The destinations are then resolved once more and, when they changed, the
/// whole stack is pushed again under them, so the release names only current repositories.
async fn push_platform_stack(
    args: &ReleaseArgs,
    ctx: &ExecutionMode,
    project_id: &str,
    platform: Platform,
    built_stack: Stack,
    output_dir: &PathBuf,
    pin_digests: bool,
) -> Result<(Stack, Option<String>)> {
    let push_failed = || ErrorData::ReleaseFailed {
        message: format!("Failed to push images for {} platform", platform.as_str()),
    };
    let mut destinations =
        resolve_push_destinations(args, ctx, project_id, platform, &built_stack).await?;
    let first = push_stack_with_cache_to_destinations(
        built_stack.clone(),
        platform,
        output_dir,
        &destinations.settings,
        destinations.image_destinations(),
    )
    .await;
    let mut pushed = match first {
        Err(error) if repository_renamed(&error) => {
            let current =
                resolve_push_destinations(args, ctx, project_id, platform, &built_stack).await?;
            if current.settings.repository == destinations.settings.repository
                && current.image_destinations() == destinations.image_destinations()
            {
                return Err(error).context(push_failed());
            }
            info!(
                "   The registry renamed its repositories during the push; pushing again to {}",
                current.settings.repository
            );
            destinations = current;
            push_stack_with_cache_to_destinations(
                built_stack.clone(),
                platform,
                output_dir,
                &destinations.settings,
                destinations.image_destinations(),
            )
            .await
            .context(push_failed())?
        }
        result => result.context(push_failed())?,
    };
    // Look digests up where the images were pushed, before any rewrite to the
    // host deployments pull from: the digest is the same on both.
    let mut unpinned = None;
    if pin_digests {
        let mut pinned = pushed.clone();
        // Signing checks each pushed image against the archives it was built into.
        match pin_stack_images(&mut pinned, &built_stack, &destinations.settings.options).await {
            Ok(()) => pushed = pinned,
            Err(error) => unpinned = Some(error_reason(&error)),
        }
    }
    #[cfg(feature = "platform")]
    if let (Platform::Aws, Some(manager)) = (platform, &destinations.manager) {
        push_to_other_managers(manager, ctx, project_id, platform, &built_stack, &pushed).await;
    }
    if let Some(public_host) = destinations.public_registry_host {
        let push_host = destinations
            .settings
            .repository
            .split('/')
            .next()
            .unwrap_or_default()
            .to_string();
        retarget_stack_registry(&mut pushed, &push_host, &public_host);
    }
    Ok((pushed, unpinned))
}

/// Whether a registry refused a push because its repositories were renamed after they were resolved.
fn repository_renamed(error: &AlienError<alien_build::error::ErrorData>) -> bool {
    matches!(
        error.error,
        Some(alien_build::error::ErrorData::ImagePushRepositoryRenamed { .. })
    )
}

/// How long another manager may take to name its repositories. Short in tests, which wait it out
/// against a manager that never answers.
#[cfg(feature = "platform")]
const OTHER_MANAGER_ANSWER_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 60 });

/// How long a push to another manager may take, so one that stalls can't hold a release back
/// forever. Long enough for large images on a slow connection.
#[cfg(feature = "platform")]
const OTHER_MANAGER_PUSH_LIMIT: Duration = Duration::from_secs(30 * 60);

/// Pushes the released images to the project's other managers too: a deployment pulls only from
/// the registry of its own manager.
///
/// A manager that can't be reached is reported and doesn't fail the release, so one that is down
/// doesn't keep the release from the others. Its deployments refuse the release until the
/// images are in that registry.
#[cfg(feature = "platform")]
async fn push_to_other_managers<'a>(
    default: &'a ManagerContext,
    ctx: &ExecutionMode,
    project_id: &str,
    platform: Platform,
    built_stack: &Stack,
    released: &Stack,
) {
    let built_images = built_stack
        .resources()
        .filter_map(|(_, entry)| code_image(&entry.config))
        .any(|image| Path::new(image).is_dir());
    if !built_images {
        return;
    }
    let push_to = |other: &'a OtherManager| async move {
        let timed_out = |step: &str, limit: Duration| {
            AlienError::new(ErrorData::ReleaseFailed {
                message: format!("{step} took more than {} seconds", limit.as_secs()),
            })
        };
        let destinations = tokio::time::timeout(OTHER_MANAGER_ANSWER_LIMIT, async {
            let manager = default
                .connect_other(other, project_id, platform.as_str())
                .await?;
            manager_push_destinations(manager, ctx, project_id, platform, built_stack).await
        })
        .await
        .map_err(|_| timed_out("Its answer", OTHER_MANAGER_ANSWER_LIMIT))??;
        let push = alien_build::push_released_images(
            built_stack,
            released,
            platform,
            &destinations.settings,
            destinations.image_destinations(),
        );
        tokio::time::timeout(OTHER_MANAGER_PUSH_LIMIT, push)
            .await
            .map_err(|_| timed_out("The push", OTHER_MANAGER_PUSH_LIMIT))
    };
    let pushes = default.other_managers.iter().map(|other| async move {
        let pushed: Result<()> = async {
            let mut pushed = push_to(other).await?;
            // The same rename that `push_platform_stack` resolves again for, on this manager.
            if pushed.as_ref().is_err_and(repository_renamed) {
                pushed = push_to(other).await?;
            }
            pushed.context(ErrorData::ReleaseFailed {
                message: format!("Failed to push images for {} platform", platform.as_str()),
            })
        }
        .await;
        if let Err(error) = pushed {
            let _progress = crate::ui::pause_progress();
            eprintln!(
                "Warning: the images did not reach instance '{}': {}\n  Its deployments can't run this release. Fix this, then run `alien release` again.",
                other.manager_name,
                error_reason(&error)
            );
        }
    });
    futures::future::join_all(pushes).await;
}

/// Create push settings from manual CLI arguments
fn create_manual_push_settings(args: &ReleaseArgs, image_repo: &str) -> Result<PushSettings> {
    let auth = match args.registry_auth.as_deref().unwrap_or("anonymous") {
        "anonymous" => RegistryAuth::Anonymous,
        "basic" => {
            let username = args.registry_username.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::AuthCredentialsMissing {
                    field: "registry-username".to_string(),
                })
            })?;
            let password = args.registry_password.as_ref().ok_or_else(|| {
                AlienError::new(ErrorData::AuthCredentialsMissing {
                    field: "registry-password".to_string(),
                })
            })?;
            RegistryAuth::Basic(username.clone(), password.clone())
        }
        other => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "registry_auth".to_string(),
                message: format!(
                    "Unknown registry auth type: '{}'. Supported: anonymous, basic",
                    other
                ),
            }));
        }
    };

    let protocol = match args.registry_protocol.as_deref().unwrap_or("https") {
        "http" => ClientProtocol::Http,
        "https" => ClientProtocol::Https,
        other => {
            return Err(AlienError::new(ErrorData::ValidationError {
                field: "registry_protocol".to_string(),
                message: format!(
                    "Unknown registry protocol: '{}'. Supported: http, https",
                    other
                ),
            }));
        }
    };

    Ok(PushSettings {
        repository: image_repo.to_string(),
        destination_label: Some(format!("custom registry {}", image_repo)),
        options: dockdash::PushOptions {
            auth,
            protocol,
            ..Default::default()
        },
    })
}

/// Build push settings that push through the manager's OCI proxy.
///
/// The manager IS the container registry. Images are pushed to
/// `{manager_url}/v2/{repo_name}/{name}:{tag}` using the caller's auth token.
/// The proxy forwards to the upstream cloud registry transparently.
/// Push settings for the manager's registry proxy, plus the registry host
/// deployments pull from when the manager advertises one that differs from
/// the address this CLI pushes through.
async fn build_proxy_push_settings(
    manager: &ManagerContext,
    platform: &Platform,
    project_id: &str,
) -> Result<(PushSettings, Option<String>)> {
    let manager_url = &manager.manager_url;

    // Repository name — the upstream repo prefix. The proxy forwards the OCI
    // path as-is, so this must match the upstream repository name.
    // First try the statically-known repository_name (from platform mode).
    // If not available, call the manager's build-config endpoint to discover it.
    let (repo_name, registry_host) = if let Some(ref name) = manager.repository_name {
        (name.clone(), None)
    } else {
        // Standalone mode: call the manager's build-config endpoint directly
        // to discover the repository name for this platform.
        let url = format!(
            "{}/v1/build-config?platform={}",
            manager.manager_url, platform
        );

        let mut req = manager.http_client.get(&url);
        if let Some(ref token) = manager.auth_token {
            req = req.header("Authorization", format!("Bearer {}", token));
        }

        let resp = req
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to call build-config endpoint".to_string(),
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "No repository name available for proxy push (build-config returned {}: {}). \
                     Use --image-repo to specify a container registry.",
                    status, body
                ),
            }));
        }

        let bc: serde_json::Value =
            resp.json()
                .await
                .into_alien_error()
                .context(ErrorData::ConfigurationError {
                    message: "Failed to parse build-config response".to_string(),
                })?;

        let registry_host = bc
            .get("registryHost")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let repo_name = bc
            .get("repositoryName")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                AlienError::new(ErrorData::ConfigurationError {
                    message: "build-config response missing repositoryName. \
                              Use --image-repo to specify a container registry."
                        .to_string(),
                })
            })?;
        (repo_name, registry_host)
    };

    // A resolved repository has already been provisioned by manager resolution.
    let repo_name = if manager.repository_name.is_none()
        && matches!(platform, Platform::Aws | Platform::Gcp | Platform::Azure)
    {
        let mut request = manager
            .http_client
            .post(format!("{manager_url}/v1/image-repositories"))
            .json(&serde_json::json!({ "projectId": project_id, "platform": platform }));
        if let Some(token) = &manager.auth_token {
            request = request.bearer_auth(token);
        }
        let response =
            request
                .send()
                .await
                .into_alien_error()
                .context(ErrorData::ConfigurationError {
                    message: "Failed to provision the project's image repository".to_string(),
                })?;
        let response = response.error_for_status().into_alien_error().context(
            ErrorData::ConfigurationError {
                message: "Manager could not provision the project's image repository".to_string(),
            },
        )?;
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct RepositoryResponse {
            repository: String,
        }
        response
            .json::<RepositoryResponse>()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to parse the image repository response".to_string(),
            })?
            .repository
    } else {
        repo_name
    };

    let settings = manager_proxy_push_settings(manager_url, &repo_name, *platform, manager)?;
    let push_host = alien_core::image_rewrite::strip_url_scheme(manager_url).to_string();
    Ok((
        settings,
        registry_host.filter(|public| *public != push_host),
    ))
}

async fn provision_sandbox_push_repository(
    manager: &ManagerContext,
    platform: &Platform,
    project_id: &str,
    hosted: bool,
) -> Result<Option<String>> {
    let manager_url = &manager.manager_url;
    // An older standalone manager advertises no separate destination. Keep its existing
    // repository without issuing a request to an unsupported provisioning endpoint.
    if !hosted {
        let url = format!("{manager_url}/v1/build-config?platform={platform}");
        let mut request = manager.http_client.get(&url);
        if let Some(token) = &manager.auth_token {
            request = request.bearer_auth(token);
        }
        let config: serde_json::Value = request
            .send()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to discover sandbox registry capability".to_string(),
            })?
            .error_for_status()
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Manager refused build configuration".to_string(),
            })?
            .json()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Invalid build configuration".to_string(),
            })?;
        if config
            .get("sandboxRepositoryPrefix")
            .and_then(|value| value.as_str())
            .is_none()
        {
            return Ok(None);
        }
    }
    let (url, body, key) = if hosted {
        (
            format!("{manager_url}/v1/artifact-registry/repositories?platform=aws"),
            serde_json::json!({ "name": project_id, "sandbox": true }),
            "name",
        )
    } else {
        (
            format!("{manager_url}/v1/image-repositories"),
            serde_json::json!({ "projectId": project_id, "platform": platform, "sandbox": true }),
            "repository",
        )
    };
    let sandbox = create_manager_repository(manager, &url, &body, key, "sandbox").await?;
    Ok(Some(manager_proxy_repository(manager_url, &sandbox)?.0))
}

/// Asks a hosted manager for the project's repository for AWS container and daemon images.
/// Those are pulled only through the manager's registry, so the manager may store them where AWS
/// does not replicate them to every region, which worker images need. A manager that keeps one
/// repository per project ignores the request field and answers with that repository.
async fn provision_proxy_only_push_repository(
    manager: &ManagerContext,
    project_id: &str,
) -> Result<String> {
    let manager_url = &manager.manager_url;
    let repository = create_manager_repository(
        manager,
        &format!("{manager_url}/v1/artifact-registry/repositories?platform=aws"),
        &serde_json::json!({ "name": project_id, "proxyOnly": true }),
        "name",
        "container",
    )
    .await?;
    Ok(manager_proxy_repository(manager_url, &repository)?.0)
}

/// Creates (or finds) a repository through the manager and returns the name it answers with
/// under `key`. `kind` names the images it is for in errors.
async fn create_manager_repository(
    manager: &ManagerContext,
    url: &str,
    body: &serde_json::Value,
    key: &str,
    kind: &str,
) -> Result<String> {
    let mut request = manager.http_client.post(url).json(body);
    if let Some(token) = &manager.auth_token {
        request = request.bearer_auth(token);
    }
    let response = request
        .send()
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to provision {kind} image repository"),
        })?
        .error_for_status()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Manager refused {kind} image repository provisioning"),
        })?;
    let body: serde_json::Value =
        response
            .json()
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Invalid {kind} image repository response"),
            })?;
    body.get(key)
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message: format!("The {kind} image repository response has no repository name"),
            })
        })
}

/// The full repository reference for `repository` on the manager's registry proxy, and the
/// protocol to push to it with. Images go through the same proxy whatever the platform.
fn manager_proxy_repository(
    registry_host: &str,
    repository: &str,
) -> Result<(String, ClientProtocol)> {
    // A manager served over plain HTTP (a trial install without a
    // certificate) must be pushed to over HTTP, whatever its host name.
    let plain_http = registry_host.starts_with("http://");
    // OCI clients address a registry as host:port, not as a URL.
    let registry_host = alien_core::image_rewrite::strip_url_scheme(registry_host);
    let (registry_host, protocol) =
        translate_registry_url_for_cli(registry_host, &Platform::Local)?;
    let protocol = if plain_http {
        ClientProtocol::Http
    } else {
        protocol
    };
    Ok((format!("{registry_host}/{repository}"), protocol))
}

/// Push settings for `repository` on the manager's OCI proxy at `registry_host`, which forwards
/// the push to the upstream cloud registry. `registry_host` may carry a URL scheme.
fn manager_proxy_push_settings(
    registry_host: &str,
    repository: &str,
    platform: Platform,
    manager: &ManagerContext,
) -> Result<PushSettings> {
    let (repository, protocol) = manager_proxy_repository(registry_host, repository)?;

    // OCI speaks Basic — the token rides in the password slot, the
    // workspace rides in the username slot. OCI clients can't add custom
    // headers, and the username slot is exactly where cloud registries
    // pass tenant/identity info (GCR uses `oauth2accesstoken`, ECR uses
    // `AWS`). Without a workspace, the username stays as the existing
    // "token" placeholder.
    let auth = match (&manager.auth_token, &manager.workspace) {
        (Some(token), Some(workspace)) => RegistryAuth::Basic(workspace.clone(), token.clone()),
        (Some(token), None) => RegistryAuth::Basic("token".to_string(), token.clone()),
        (None, _) => RegistryAuth::Anonymous,
    };

    info!("   Pushing through manager proxy at {}", repository);

    Ok(PushSettings {
        repository,
        destination_label: Some(manager_push_destination_label(manager)),
        options: dockdash::PushOptions {
            auth,
            protocol,
            monolithic_push: registry_proxy_push_policy(platform),
            ..Default::default()
        },
    })
}

fn manager_push_destination_label(manager: &ManagerContext) -> String {
    match (
        manager.manager_name.as_deref(),
        manager.manager_is_system,
        manager.manager_cloud.as_deref(),
    ) {
        (Some(name), Some(true), _) => format!("{name} (Alien-hosted)"),
        (Some(name), Some(false), Some(cloud)) => format!("{name} private manager ({cloud})"),
        (Some(name), Some(false), None) => format!("{name} private manager"),
        (Some(name), _, _) => name.to_string(),
        (None, _, _) => manager.manager_url.clone(),
    }
}

/// Translate registry URL for CLI access.
///
/// The local platform's artifact registry runs on localhost but is exposed to containers
/// as host.docker.internal. The CLI runs on the host, so it needs localhost URLs.
/// This translation applies regardless of platform -- in development setups a single
/// local manager may serve all platforms.
///
/// # Arguments
/// * `repository_uri` - Registry URL from manager (e.g., "host.docker.internal:5000/artifacts/repo")
/// * `platform` - Target platform being deployed to
///
/// # Returns
/// Tuple of (translated_uri, protocol) where protocol is HTTP for localhost, HTTPS otherwise
fn translate_registry_url_for_cli(
    repository_uri: &str,
    platform: &Platform,
) -> Result<(String, ClientProtocol)> {
    // Parse registry URL to extract hostname
    let hostname = if let Some(slash_pos) = repository_uri.find('/') {
        &repository_uri[..slash_pos]
    } else {
        repository_uri
    };

    // Extract just the hostname part (before port if present)
    let hostname_without_port = if let Some(colon_pos) = hostname.rfind(':') {
        &hostname[..colon_pos]
    } else {
        hostname
    };

    // Translate host.docker.internal to localhost for CLI access.
    if hostname_without_port == "host.docker.internal" {
        if platform != &Platform::Local {
            info!(
                platform = %platform.as_str(),
                "Using local registry for non-local platform (typical in development)"
            );
        }

        let translated_uri = repository_uri.replace("host.docker.internal", "localhost");

        info!(
            original = %repository_uri,
            translated = %translated_uri,
            "Translated container URL to host URL"
        );

        return Ok((translated_uri, ClientProtocol::Http));
    }

    // Determine protocol based on hostname
    let protocol = if hostname_without_port == "localhost" || hostname_without_port == "127.0.0.1" {
        ClientProtocol::Http
    } else {
        ClientProtocol::Https
    };

    Ok((repository_uri.to_string(), protocol))
}

fn display_platform_name(platform: &str) -> &str {
    match platform {
        "aws" => "AWS",
        "gcp" => "Google Cloud Platform",
        "azure" => "Azure",
        "kubernetes" => "Kubernetes",
        "local" => "Local",
        other => other,
    }
}

fn promote_command_hint(
    ctx: &ExecutionMode,
    project_link: &crate::project_link::ProjectLink,
    release_id: &str,
) -> String {
    let mut command_parts = vec![format!(
        "alien --base-url '{}'",
        ctx.base_url().replace('\'', "'\\''"),
    )];
    if !project_link.workspace.is_empty() {
        command_parts.push(format!("--workspace {}", project_link.workspace));
    }
    command_parts.push(format!(
        "releases promote {release_id} --project {} --channel production",
        project_link.project_id,
    ));
    command_parts.join(" ")
}

fn onboard_command_hint(config: &ReleaseConfig) -> String {
    let selected_platforms = config
        .platforms
        .iter()
        .filter_map(|platform| Platform::from_str(platform).ok())
        .collect::<Vec<_>>();
    let mut command_parts = vec!["alien onboard <customer-name>".to_string()];
    // A platform setup link needs its allowed emails; a manager token does not.
    if config.manager.is_none() {
        command_parts.push("--allow <email|@domain>".to_string());
    }

    if !config.platforms.is_empty() {
        command_parts.push(format!("--platforms {}", config.platforms.join(",")));
    }

    let required_inputs = config
        .onboarding_inputs
        .iter()
        .filter(|input| input.required && input.when.is_none())
        .filter(|input| input.provided_by.contains(&StackInputProvider::Developer))
        .filter(|input| !is_deployer_secret_input(input))
        .filter(|input| input_applies_to_any_platform(input, &selected_platforms))
        .collect::<Vec<_>>();

    for input in required_inputs.iter().take(3) {
        command_parts.push(format!(
            "{} {}={}",
            if matches!(input.kind, StackInputKind::Secret) {
                "--secret-input"
            } else {
                "--input"
            },
            input.id,
            stack_input_placeholder(input),
        ));
    }

    if required_inputs.len() > 3 {
        command_parts.push("...".to_string());
    }

    command_parts.join(" ")
}

fn input_applies_to_any_platform(input: &StackInputDefinition, platforms: &[Platform]) -> bool {
    let Some(input_platforms) = &input.platforms else {
        return true;
    };
    platforms
        .iter()
        .any(|platform| input_platforms.contains(platform))
}

fn stack_input_placeholder(input: &StackInputDefinition) -> &'static str {
    if matches!(input.kind, StackInputKind::Boolean) {
        "true"
    } else {
        "..."
    }
}

fn format_platform_summary(platforms: &[String]) -> String {
    platforms
        .iter()
        .map(|platform| display_platform_name(platform).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Validate that all requested platforms are supported by the stack.
/// Returns Ok(()) if stack has no supported_platforms (all allowed) or all platforms are in the list.
fn validate_platforms_against_stack(platforms: &[String], stack: &Stack) -> Result<()> {
    let supported = match stack.supported_platforms() {
        Some(s) => s,
        None => return Ok(()),
    };

    for p in platforms {
        if let Ok(platform) = Platform::from_str(p) {
            if !supported.contains(&platform) {
                let supported_list: Vec<&str> = supported.iter().map(|p| p.as_str()).collect();
                return Err(AlienError::new(ErrorData::ValidationError {
                    field: "platforms".to_string(),
                    message: format!(
                        "Platform '{}' is not supported by this stack. Declared platforms: [{}]",
                        p,
                        supported_list.join(", ")
                    ),
                }));
            }
        }
    }

    Ok(())
}

fn parse_kubernetes_base_platform(
    has_kubernetes_platform: bool,
    base_platform: Option<&str>,
) -> Result<Option<Platform>> {
    let Some(base_platform) = base_platform else {
        return Ok(None);
    };

    let parsed = Platform::from_str(base_platform).map_err(|e| {
        AlienError::new(ErrorData::ValidationError {
            field: "base-platform".to_string(),
            message: e,
        })
    })?;

    if !has_kubernetes_platform {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "base-platform".to_string(),
            message: "--base-platform is only supported when releasing --platforms kubernetes"
                .to_string(),
        }));
    }

    match parsed {
        Platform::Aws | Platform::Gcp | Platform::Azure => Ok(Some(parsed)),
        Platform::Kubernetes | Platform::Machines | Platform::Local | Platform::Test => {
            Err(AlienError::new(ErrorData::ValidationError {
                field: "base-platform".to_string(),
                message: "--base-platform must be one of: aws, gcp, azure".to_string(),
            }))
        }
    }
}

/// Rebase copied prebuilt artifact paths to the current checkout.
///
/// `alien build` writes local artifact directories into stack.json. CI may build
/// those artifacts in one checkout and merge `.alien-*` build directories into
/// another checkout, so a prebuilt release must resolve stale
/// `.alien[-target]/build/{platform}/{artifact}` paths before pushing. The
/// artifact path may point at a different platform than the release currently
/// being pushed when platforms share a built image.
/// Point image references pushed through `push_host` at `public_host`, the
/// address deployments pull from. The images are the same; only the registry
/// host in the reference changes.
fn retarget_stack_registry(stack: &mut Stack, push_host: &str, public_host: &str) {
    let prefix = format!("{push_host}/");
    let retarget = |image: &str| {
        image
            .strip_prefix(&prefix)
            .map(|rest| format!("{public_host}/{rest}"))
    };
    for (_resource_id, entry) in stack.resources_mut() {
        if let Some(worker) = entry.config.downcast_ref::<Worker>() {
            if let WorkerCode::Image { image } = &worker.code {
                if let Some(image) = retarget(image) {
                    let mut updated = worker.clone();
                    updated.code = WorkerCode::Image { image };
                    entry.config = alien_core::Resource::new(updated);
                }
            }
        } else if let Some(container) = entry.config.downcast_ref::<Container>() {
            if let ContainerCode::Image { image } = &container.code {
                if let Some(image) = retarget(image) {
                    let mut updated = container.clone();
                    updated.code = ContainerCode::Image { image };
                    entry.config = alien_core::Resource::new(updated);
                }
            }
        } else if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
            if let DaemonCode::Image { image } = &daemon.code {
                if let Some(image) = retarget(image) {
                    let mut updated = daemon.clone();
                    updated.code = DaemonCode::Image { image };
                    entry.config = alien_core::Resource::new(updated);
                }
            }
        } else if let Some(sandbox) = entry.config.downcast_ref::<Sandbox>() {
            if let SandboxCode::Image { image, .. } = &sandbox.code {
                if let Some(image) = retarget(image) {
                    let mut updated = sandbox.clone();
                    updated.code = SandboxCode::Image {
                        image,
                        bundled_from: None,
                    };
                    entry.config = alien_core::Resource::new(updated);
                }
            }
        }
    }
}

fn rebase_prebuilt_stack_image_paths(stack: &mut Stack, output_dir: &Path) -> Result<()> {
    for (_resource_id, resource_entry) in stack.resources_mut() {
        if let Some(func) = resource_entry.config.downcast_ref::<Worker>() {
            match &func.code {
                WorkerCode::Image { image } => {
                    if let Some(rebased) =
                        rebase_prebuilt_image_path("worker", &func.id, image, output_dir)?
                    {
                        let mut updated = func.clone();
                        updated.code = WorkerCode::Image { image: rebased };
                        resource_entry.config = alien_core::Resource::new(updated);
                    }
                }
                WorkerCode::Source { .. } => {
                    return Err(prebuilt_source_error("Worker", &func.id));
                }
            }
        } else if let Some(container) = resource_entry.config.downcast_ref::<Container>() {
            match &container.code {
                ContainerCode::Image { image } => {
                    if let Some(rebased) =
                        rebase_prebuilt_image_path("container", &container.id, image, output_dir)?
                    {
                        let mut updated = container.clone();
                        updated.code = ContainerCode::Image { image: rebased };
                        resource_entry.config = alien_core::Resource::new(updated);
                    }
                }
                ContainerCode::Source { .. } => {
                    return Err(prebuilt_source_error("Container", &container.id));
                }
            }
        } else if let Some(daemon) = resource_entry.config.downcast_ref::<Daemon>() {
            match &daemon.code {
                DaemonCode::Image { image } => {
                    if let Some(rebased) =
                        rebase_prebuilt_image_path("daemon", &daemon.id, image, output_dir)?
                    {
                        let mut updated = daemon.clone();
                        updated.code = DaemonCode::Image { image: rebased };
                        resource_entry.config = alien_core::Resource::new(updated);
                    }
                }
                DaemonCode::Source { .. } => {
                    return Err(prebuilt_source_error("Daemon", &daemon.id));
                }
            }
        } else if let Some(sandbox) = resource_entry.config.downcast_ref::<Sandbox>() {
            match &sandbox.code {
                SandboxCode::Image { image, .. } => {
                    if let Some(rebased) =
                        rebase_prebuilt_image_path("sandbox", &sandbox.id, image, output_dir)?
                    {
                        let mut updated = sandbox.clone();
                        updated.code = SandboxCode::Image {
                            image: rebased,
                            bundled_from: None,
                        };
                        resource_entry.config = alien_core::Resource::new(updated);
                    }
                }
                SandboxCode::Source { .. } => {
                    return Err(prebuilt_source_error("Sandbox", &sandbox.id));
                }
            }
        }
    }
    Ok(())
}

fn rebase_prebuilt_image_path(
    resource_type: &str,
    resource_id: &str,
    image: &str,
    output_dir: &Path,
) -> Result<Option<String>> {
    let image_path = PathBuf::from(image);
    if image_path.exists() {
        return Ok(None);
    }

    if let Some((artifact_platform, artifact_dir)) = artifact_location_from_build_path(&image_path)
    {
        let rebased_path = output_dir
            .join("build")
            .join(&artifact_platform)
            .join(&artifact_dir);
        if rebased_path.exists() && rebased_path.is_dir() {
            info!(
                "Rebased prebuilt {} '{}' image artifact from '{}' to '{}'",
                resource_type,
                resource_id,
                image,
                rebased_path.display()
            );
            return Ok(Some(rebased_path.to_string_lossy().into_owned()));
        }

        return Err(AlienError::new(ErrorData::ValidationError {
            field: "prebuilt".to_string(),
            message: format!(
                "{} '{}' references prebuilt artifact '{}', but '{}' does not exist. \
                 Rebuild the prebuilt artifacts or run without --prebuilt.",
                resource_type,
                resource_id,
                image,
                rebased_path.display()
            ),
        }));
    }

    if image_path.is_absolute() || image.starts_with("./") || image.starts_with("../") {
        return Err(AlienError::new(ErrorData::ValidationError {
            field: "prebuilt".to_string(),
            message: format!(
                "{} '{}' references local image path '{}', but it does not exist. \
                 Rebuild the prebuilt artifacts or run without --prebuilt.",
                resource_type, resource_id, image
            ),
        }));
    }

    Ok(None)
}

fn artifact_location_from_build_path(path: &Path) -> Option<(String, String)> {
    let components = path
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect::<Vec<_>>();

    components.windows(4).find_map(|window| {
        let is_build_output = window[0] == ".alien"
            || window[0]
                .strip_prefix(".alien-")
                .is_some_and(|suffix| !suffix.is_empty());
        if is_build_output && window[1] == "build" {
            Some((window[2].to_string(), window[3].to_string()))
        } else {
            None
        }
    })
}

fn prebuilt_source_error(resource_type: &str, resource_id: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::ValidationError {
        field: "prebuilt".to_string(),
        message: format!(
            "{} '{}' has source code instead of a built image. \
             --prebuilt requires .alien/build artifacts.",
            resource_type, resource_id
        ),
    })
}

// --- Push cache ---
//
// Maps each local artifact's `push_cache_key` to the remote image URI it was
// pushed as. This lets `alien release` skip pushing when the same build
// artifacts were already pushed in a prior release.

/// Push cache file name, stored at `.alien/build/{platform}/push-cache-v2.json`.
const PUSH_CACHE_FILE: &str = "push-cache-v2.json";

/// Pushes the built stack's local images, reusing the pushed reference of any artifact already
/// pushed to the same repository. `push_stack` tags every push afresh, so this cache is what
/// keeps an unchanged artifact's reference stable across runs.
#[cfg(test)]
async fn push_stack_with_cache(
    built_stack: Stack,
    platform: Platform,
    output_dir: &PathBuf,
    push_settings: &PushSettings,
) -> alien_error::Result<Stack, alien_build::error::ErrorData> {
    push_stack_with_cache_to_destinations(
        built_stack,
        platform,
        output_dir,
        push_settings,
        ImageDestinations::default(),
    )
    .await
}

/// Pin every image in `pushed` to a digest, as `repository@sha256:<digest>`.
/// An image built here gets the digest of what the registry holds, once it is
/// checked to be the image in its local archives: a registry can't choose what
/// gets signed. An image the release didn't build must already name a digest.
async fn pin_stack_images(
    pushed: &mut Stack,
    built: &Stack,
    options: &dockdash::PushOptions,
) -> Result<()> {
    for (resource_id, entry) in pushed.resources_mut() {
        let failed = |image: &str, reason: &str| ErrorData::ReleaseFailed {
            message: format!("Can't sign the image of '{resource_id}' ({image}): {reason}"),
        };
        if entry.config.downcast_ref::<Sandbox>().is_some() {
            return Err(AlienError::new(failed(
                "sandbox",
                "signed releases don't support sandboxes yet; their image is assembled in the registry",
            )));
        }
        let Some(image) = code_image_mut(&mut entry.config) else {
            continue;
        };
        let archives = built
            .resources()
            .find(|(id, _)| *id == resource_id)
            .and_then(|(_, built)| code_image(&built.config))
            .map(local_archives)
            .unwrap_or_default();
        if archives.is_empty() {
            if image_digest(image).is_none() {
                return Err(AlienError::new(failed(
                    image,
                    "it wasn't built by this release, so name it by digest (image@sha256:...)",
                )));
            }
            continue;
        }
        let digest = alien_build::registry::verified_digest(image, &archives, options)
            .await
            .context(failed(image, "the pushed image doesn't check out"))?;
        *image = format!("{}@{digest}", image_repository(image));
    }
    Ok(())
}

/// The OCI archives in a built resource's local image directory, if `image` is one.
fn local_archives(image: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(image) else {
        return Vec::new();
    };
    let mut archives: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| {
            path.extension().is_some_and(|extension| extension == "tar")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".oci."))
        })
        .collect();
    archives.sort();
    archives
}

/// `image` without its tag or digest. A `:` before the last `/` is a registry
/// port, not a tag.
fn image_repository(image: &str) -> &str {
    let without_digest = image
        .split_once('@')
        .map_or(image, |(repository, _)| repository);
    match without_digest.rsplit_once(':') {
        Some((repository, tag)) if !tag.contains('/') => repository,
        _ => without_digest,
    }
}

async fn push_stack_with_cache_to_destinations(
    mut built_stack: Stack,
    platform: Platform,
    output_dir: &PathBuf,
    push_settings: &PushSettings,
    destinations: ImageDestinations<'_>,
) -> alien_error::Result<Stack, alien_build::error::ErrorData> {
    if platform == Platform::Aws {
        alien_build::validate_aws_worker_artifacts(&built_stack)?;
    }
    let platform_str = platform.as_str();
    let mut push_cache = load_push_cache(output_dir, platform_str);
    drop_images_missing_from_registry(
        &built_stack,
        &mut push_cache,
        push_settings,
        destinations,
        platform,
    )
    .await;
    let pre_push_stack = built_stack.clone();

    let cache_hits = apply_push_cache_with_destinations(
        &mut built_stack,
        &push_cache,
        &push_settings.repository,
        destinations,
        platform,
    );
    if cache_hits > 0 {
        info!(
            "   Skipping push for {} resource(s) (already pushed)",
            cache_hits
        );
    }

    info!("   Pushing images to {}...", push_settings.repository);

    let push_started = Instant::now();
    let pushed =
        alien_build::push_stack_to_destinations(built_stack, platform, push_settings, destinations)
            .await?;
    info!(
        "Push for platform '{}' completed in {:.2}s",
        platform_str,
        push_started.elapsed().as_secs_f64()
    );

    collect_push_cache_entries(&pushed, &pre_push_stack, &mut push_cache, platform);
    if let Err(e) = save_push_cache(output_dir, platform_str, &push_cache) {
        warn!(error = %e, "Failed to save push cache");
    }

    Ok(pushed)
}

/// Forget cached pushes this stack would reuse that the registry can't
/// confirm it still has (a manager whose state was reset, a pruned
/// repository), so they're pushed again instead of released as references to
/// nothing. A lookup the registry refuses (a push-only token can't read
/// manifests) also means pushing again: that is always correct, just slower.
async fn drop_images_missing_from_registry(
    stack: &Stack,
    cache: &mut HashMap<String, String>,
    push_settings: &PushSettings,
    destinations: ImageDestinations<'_>,
    platform: Platform,
) {
    let mut reused = stack.clone();
    if apply_push_cache_with_destinations(
        &mut reused,
        cache,
        &push_settings.repository,
        destinations,
        platform,
    ) == 0
    {
        return;
    }
    let mut hits = HashMap::new();
    collect_push_cache_entries(&reused, stack, &mut hits, platform);
    for (key, image) in hits {
        match alien_build::registry::manifest_digest(&image, &push_settings.options).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                info!("   {image} is no longer in the registry; pushing it again");
                cache.remove(&key);
            }
            Err(e) => {
                info!(
                    "   Couldn't confirm {image} is still in the registry ({e}); pushing it again"
                );
                cache.remove(&key);
            }
        }
    }
}

fn push_cache_file_name(platform: &str) -> String {
    if platform == "aws" {
        // Older entries may resolve to multi-architecture or zstd Worker images.
        "push-cache-v3.json".to_string()
    } else if platform == "local" {
        format!(
            "push-cache-v2-{}.json",
            alien_core::BinaryTarget::current_os().runtime_platform_id()
        )
    } else {
        PUSH_CACHE_FILE.to_string()
    }
}

/// Load the push cache for a platform. Returns an empty map on any error.
fn load_push_cache(output_dir: &PathBuf, platform: &str) -> HashMap<String, String> {
    let cache_path = output_dir
        .join("build")
        .join(platform)
        .join(push_cache_file_name(platform));
    match fs::read_to_string(&cache_path) {
        Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Save the push cache for a platform.
fn save_push_cache(
    output_dir: &PathBuf,
    platform: &str,
    cache: &HashMap<String, String>,
) -> Result<()> {
    let cache_path = output_dir
        .join("build")
        .join(platform)
        .join(push_cache_file_name(platform));
    let content = serde_json::to_string_pretty(cache)
        .into_alien_error()
        .context(ErrorData::JsonError {
            operation: "serialize".to_string(),
            reason: "Failed to serialize push cache".to_string(),
        })?;
    // Written through a temp file: a truncated cache reads back as empty, which re-pushes
    // every artifact under a new tag. Each write gets its own temp file, so two releases in
    // one directory never rename each other's half-written cache.
    let write_failed = || ErrorData::FileOperationFailed {
        operation: "write".to_string(),
        file_path: cache_path.display().to_string(),
        reason: "Failed to write push cache".to_string(),
    };
    let mut tmp = tempfile::NamedTempFile::new_in(cache_path.parent().unwrap_or(Path::new(".")))
        .into_alien_error()
        .context(write_failed())?;
    tmp.write_all(content.as_bytes())
        .into_alien_error()
        .context(write_failed())?;
    tmp.persist(&cache_path)
        .map_err(|error| error.error)
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "rename".to_string(),
            file_path: cache_path.display().to_string(),
            reason: "Failed to replace push cache".to_string(),
        })?;
    Ok(())
}

/// The push cache key of a local artifact: its resource kind and directory name, such as
/// `worker:worker-a1b2c3d4` for `/path/to/.alien/build/aws/worker-a1b2c3d4`. A sandbox's key also
/// folds in the agent this CLI layers onto it on `platform`, as its artifact hash does at build, so
/// releasing a `--prebuilt` artifact with a CLI carrying another agent pushes that agent.
/// A sandbox pushed before its manifest dropped the builder's annotations has another digest than
/// a copy pushed to another manager now, so its old entry is not reused.
fn push_cache_key(kind: &str, path: &str, platform: Platform) -> Option<String> {
    let name = PathBuf::from(path).file_name()?.to_str()?.to_string();
    let name = if kind == Sandbox::RESOURCE_TYPE.as_ref() {
        format!("v2:{}", alien_build::sandbox_image_hash(name, platform))
    } else {
        name
    };
    Some(format!("{kind}:{name}"))
}

/// Apply cached push URIs to a stack, replacing local image paths with
/// previously-pushed remote URIs where the content hash matches.
/// Returns the number of cache hits.
#[cfg(test)]
fn apply_push_cache(
    stack: &mut Stack,
    cache: &HashMap<String, String>,
    repository: &str,
    platform: Platform,
) -> usize {
    apply_push_cache_with_destinations(
        stack,
        cache,
        repository,
        ImageDestinations::default(),
        platform,
    )
}

fn apply_push_cache_with_destinations(
    stack: &mut Stack,
    cache: &HashMap<String, String>,
    repository: &str,
    destinations: ImageDestinations<'_>,
    platform: Platform,
) -> usize {
    if cache.is_empty() {
        return 0;
    }

    let mut hits = 0;

    for (_resource_id, resource_entry) in stack.resources_mut() {
        let cache_kind = resource_entry.config.resource_type().as_ref().to_string();
        let repository = destinations.repository_for(&cache_kind, repository);
        if let Some(func) = resource_entry.config.downcast_mut::<Worker>() {
            if let WorkerCode::Image { ref image } = func.code {
                if let Some(key) = push_cache_key(&cache_kind, image, platform) {
                    if let Some(cached_uri) = cache
                        .get(&key)
                        .filter(|uri| image_uri_belongs_to_repository(uri, repository))
                    {
                        info!(
                            "Push cache hit for function '{}': {} → {}",
                            func.id, key, cached_uri
                        );
                        func.code = WorkerCode::Image {
                            image: cached_uri.clone(),
                        };
                        hits += 1;
                    }
                }
            }
        } else if let Some(container) = resource_entry.config.downcast_mut::<Container>() {
            if let ContainerCode::Image { ref image } = container.code {
                if let Some(key) = push_cache_key(&cache_kind, image, platform) {
                    if let Some(cached_uri) = cache
                        .get(&key)
                        .filter(|uri| image_uri_belongs_to_repository(uri, repository))
                    {
                        info!(
                            "Push cache hit for container '{}': {} → {}",
                            container.id, key, cached_uri
                        );
                        container.code = ContainerCode::Image {
                            image: cached_uri.clone(),
                        };
                        hits += 1;
                    }
                }
            }
        } else if let Some(daemon) = resource_entry.config.downcast_mut::<Daemon>() {
            if let DaemonCode::Image { ref image } = daemon.code {
                if let Some(key) = push_cache_key(&cache_kind, image, platform) {
                    if let Some(cached_uri) = cache
                        .get(&key)
                        .filter(|uri| image_uri_belongs_to_repository(uri, repository))
                    {
                        info!(
                            "Push cache hit for daemon '{}': {} → {}",
                            daemon.id, key, cached_uri
                        );
                        daemon.code = DaemonCode::Image {
                            image: cached_uri.clone(),
                        };
                        hits += 1;
                    }
                }
            }
        } else if let Some(sandbox) = resource_entry.config.downcast_mut::<Sandbox>() {
            if let SandboxCode::Image { ref image, .. } = sandbox.code {
                if let Some(key) = push_cache_key(&cache_kind, image, platform) {
                    if let Some(cached_uri) = cache
                        .get(&key)
                        .filter(|uri| image_uri_belongs_to_repository(uri, repository))
                    {
                        info!(
                            "Push cache hit for sandbox '{}': {} → {}",
                            sandbox.id, key, cached_uri
                        );
                        sandbox.code = SandboxCode::Image {
                            image: cached_uri.clone(),
                            bundled_from: None,
                        };
                        hits += 1;
                    }
                }
            }
        }
    }

    hits
}

fn image_uri_belongs_to_repository(image_uri: &str, repository: &str) -> bool {
    image_uri
        .strip_prefix(repository)
        .is_some_and(|suffix| suffix.starts_with(':') || suffix.starts_with('@'))
}

/// Collect pushed image URIs from the stack into the cache map.
/// Only collects remote URIs (not local paths).
fn collect_push_cache_entries(
    stack: &Stack,
    pre_push_stack: &Stack,
    cache: &mut HashMap<String, String>,
    platform: Platform,
) {
    // Iterate both stacks together to map original local paths → pushed URIs
    let pre_push_images: HashMap<String, String> = pre_push_stack
        .resources()
        .filter_map(|(id, entry)| {
            if let Some(func) = entry.config.downcast_ref::<Worker>() {
                if let WorkerCode::Image { ref image } = func.code {
                    return Some((id.clone(), image.clone()));
                }
            }
            if let Some(container) = entry.config.downcast_ref::<Container>() {
                if let ContainerCode::Image { ref image } = container.code {
                    return Some((id.clone(), image.clone()));
                }
            }
            if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
                if let DaemonCode::Image { ref image } = daemon.code {
                    return Some((id.clone(), image.clone()));
                }
            }
            if let Some(sandbox) = entry.config.downcast_ref::<Sandbox>() {
                if let SandboxCode::Image { ref image, .. } = sandbox.code {
                    return Some((id.clone(), image.clone()));
                }
            }
            None
        })
        .collect();

    for (resource_id, resource_entry) in stack.resources() {
        let pushed_uri = if let Some(func) = resource_entry.config.downcast_ref::<Worker>() {
            if let WorkerCode::Image { ref image } = func.code {
                Some(image.clone())
            } else {
                None
            }
        } else if let Some(container) = resource_entry.config.downcast_ref::<Container>() {
            if let ContainerCode::Image { ref image } = container.code {
                Some(image.clone())
            } else {
                None
            }
        } else if let Some(daemon) = resource_entry.config.downcast_ref::<Daemon>() {
            if let DaemonCode::Image { ref image } = daemon.code {
                Some(image.clone())
            } else {
                None
            }
        } else if let Some(sandbox) = resource_entry.config.downcast_ref::<Sandbox>() {
            if let SandboxCode::Image { ref image, .. } = sandbox.code {
                Some(image.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(uri) = pushed_uri {
            // Only cache if the URI looks like a remote URI (not a local path)
            let path = PathBuf::from(&uri);
            if path.exists() && path.is_dir() {
                continue; // Still local, wasn't pushed
            }

            // Find the original local path for this resource to use as cache key
            if let Some(original_path) = pre_push_images.get(resource_id) {
                if let Some(key) = push_cache_key(
                    resource_entry.config.resource_type().as_ref(),
                    original_path,
                    platform,
                ) {
                    cache.insert(key, uri);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dev release records the folders its bundles were beside for the dev server, which may
    /// run in another process; a release to a standalone manager records nothing.
    #[test]
    fn a_dev_release_records_its_extension_module_folders() {
        let project = tempfile::tempdir().unwrap();
        let dirs = vec![PathBuf::from("/work/acme/generated")];
        let standalone = ExecutionMode::Standalone {
            server_url: "http://localhost:1".to_string(),
            api_key: "key".to_string(),
        };
        record_dev_module_dirs(&standalone, project.path(), Some(&dirs)).unwrap();
        assert!(!project.path().join(".alien").exists());

        record_dev_module_dirs(&ExecutionMode::Dev { port: 1 }, project.path(), Some(&dirs))
            .unwrap();
        let recorded: Vec<PathBuf> = serde_json::from_slice(
            &fs::read(project.path().join(".alien/extension-module-dirs.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(recorded, dirs);
    }
    use alien_core::ResourceLifecycle;
    use axum::response::IntoResponse;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn proxy_push_provisions_the_requested_gcp_project() {
        for project in ["default", "prj_a"] {
            let server = httpmock::MockServer::start_async().await;
            let repository = format!("cloud/artifacts-{}/{}", project.replace('_', "-"), project);
            let config = server
                .mock_async(|when, then| {
                    when.method("GET")
                        .path("/v1/build-config")
                        .query_param("platform", "gcp");
                    then.status(200).json_body(serde_json::json!({
                        "repositoryName": "cloud/artifacts", "registryHost": "public.example.com"
                    }));
                })
                .await;
            let provision = server
                .mock_async(|when, then| {
                    when.method("POST")
                        .path("/v1/image-repositories")
                        .header("authorization", "Bearer test-token")
                        .json_body(serde_json::json!({"projectId": project, "platform": "gcp"}));
                    then.status(200)
                        .json_body(serde_json::json!({"repository": repository}));
                })
                .await;
            let ctx = ExecutionMode::Standalone {
                server_url: server.base_url(),
                api_key: "test-token".to_string(),
            };
            let manager = ctx.resolve_manager(project, "gcp").await.unwrap();
            let (settings, public_host) =
                build_proxy_push_settings(&manager, &Platform::Gcp, project)
                    .await
                    .unwrap();
            assert_eq!(
                settings.repository,
                format!("{}/{repository}", server.address())
            );
            assert_eq!(public_host.as_deref(), Some("public.example.com"));
            config.assert_async().await;
            provision.assert_async().await;
        }
    }

    #[tokio::test]
    async fn proxy_push_reuses_the_resolved_repository() {
        let server = httpmock::MockServer::start_async().await;
        let unexpected = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(403);
            })
            .await;
        let ctx = ExecutionMode::Standalone {
            server_url: server.base_url(),
            api_key: "test-token".to_string(),
        };
        let mut manager = ctx.resolve_manager("prj_a", "gcp").await.unwrap();
        manager.repository_name = Some("cloud/artifacts-prj-a/prj_a".to_string());
        let (settings, _) = build_proxy_push_settings(&manager, &Platform::Gcp, "prj_a")
            .await
            .unwrap();
        assert_eq!(
            settings.repository,
            format!("{}/cloud/artifacts-prj-a/prj_a", server.address())
        );
        assert_eq!(unexpected.hits_async().await, 0);
    }

    #[test]
    fn no_promote_accepts_the_default_channel_but_rejects_an_explicit_channel() {
        let args = ReleaseArgs::try_parse_from(["release", "--no-promote", "--prebuilt", "--json"])
            .expect("create-only works without changing any defaults");
        assert!(args.no_promote);
        assert!(args.prebuilt);
        assert_eq!(args.channel, "production");
        assert!(ReleaseArgs::try_parse_from([
            "release",
            "--no-promote",
            "--channel",
            "production"
        ])
        .is_err());
    }

    #[tokio::test]
    async fn no_promote_rejects_manager_modes_before_configuration_or_network_access() {
        for ctx in [
            ExecutionMode::Dev { port: 9 },
            ExecutionMode::Standalone {
                server_url: "http://127.0.0.1:9".to_string(),
                api_key: "test-key".to_string(),
            },
        ] {
            let args = ReleaseArgs::try_parse_from(["release", "--no-promote"]).unwrap();
            let error = release_command(args, ctx)
                .await
                .expect_err("platform mode is required");
            assert_eq!(error.code, "CONFIGURATION_ERROR");
            assert!(error
                .message
                .contains("--no-promote requires platform mode"));
        }
    }

    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn no_promote_reuses_prebuilt_stack_and_omits_channel_in_both_release_requests() {
        let server = httpmock::MockServer::start_async().await;
        let project_id = "prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let release_id = "rel_aaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let response = serde_json::json!({
            "id": release_id, "projectId": project_id,
            "workspaceId": "ws_aaaaaaaaaaaaaaaaaaaaaaaa",
            "version": release_id, "createdAt": "2026-01-01T00:00:00Z",
            "setupFingerprints": {},
        });
        let stack = Stack::new("prebuilt-app".to_string())
            .add(test_container("writer", "registry.example.com/writer@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()), ResourceLifecycle::Live)
            .build();
        let expected_stack = serde_json::to_value(&stack).unwrap();
        let built = server
            .mock_async(|when, then| {
                when.method("POST")
                    .path("/v1/releases")
                    .query_param("workspace", "sample-workspace")
                    .json_body(serde_json::json!({
                        "project": project_id, "promote": false,
                        "title": "Fix checkout", "stack": { "test": expected_stack },
                    }));
                then.status(201).json_body(response.clone());
            })
            .await;
        let declared = server
            .mock_async(|when, then| {
                when.method("POST")
                    .path("/v1/releases")
                    .query_param("workspace", "sample-workspace")
                    .json_body(serde_json::json!({
                        "project": project_id, "promote": false, "version": "hotfix",
                    }));
                then.status(201).json_body(response.clone());
            })
            .await;
        let ctx = ExecutionMode::Platform {
            base_url: server.base_url(),
            api_key: Some("test-key".to_string()),
            no_browser: true,
            workspace: Some("sample-workspace".to_string()),
            project: Some("sample".to_string()),
        };
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().join(".alien");
        let build_dir = output_dir.join("build/test");
        fs::create_dir_all(&build_dir).unwrap();
        let stack_bytes = serde_json::to_vec(&stack).unwrap();
        fs::write(build_dir.join("stack.json"), &stack_bytes).unwrap();
        let args = ReleaseArgs::try_parse_from([
            "release",
            "--prebuilt",
            "--no-promote",
            "--title",
            "Fix checkout",
        ])
        .unwrap();
        let config = ReleaseConfig {
            project_dir: output.path().to_path_buf(),
            extension_module_dirs: None,
            output_dir,
            manager: None,
            workspace_name: "sample-workspace".to_string(),
            project_link: crate::project_link::ProjectLink::new(
                "sample-workspace".to_string(),
                project_id.to_string(),
                "sample".to_string(),
            ),
            git_metadata: None,
            platforms: vec!["test".to_string()],
            onboarding_inputs: vec![],
            signing: SigningState {
                plan: SigningPlan::Unsigned("not under test".to_string()),
                protected: 0,
                channel: "production".to_string(),
                promoted: true,
                json: false,
                quiet: true,
            },
        };
        assert_eq!(
            release_task_core(args, config, &ctx)
                .await
                .unwrap()
                .release_id,
            release_id
        );
        assert_eq!(fs::read(build_dir.join("stack.json")).unwrap(), stack_bytes);
        assert_eq!(
            declare_platform_release(
                &ctx,
                project_id,
                Some("sample-workspace"),
                "hotfix",
                None,
                None,
                None
            )
            .await
            .unwrap(),
            release_id
        );
        built.assert_async().await;
        declared.assert_async().await;
    }

    // The extension checks run before any push or request, and only for a stack that lists an
    // extension; the test above covers a stack without one.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn a_prebuilt_stack_whose_extension_bundle_is_missing_is_refused_before_any_request() {
        let error = release_a_prebuilt_stack_with_an_extension(
            SigningPlan::Unsigned("not under test".to_string()),
            0,
        )
        .await;
        assert!(
            error.contains("no generated module's folder has its bundle"),
            "{error}"
        );
    }

    /// An extension's code runs in the customer's environment, outside what a release signs, so
    /// a release of a stack that lists one can't be signed: protected deployments refuse it.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn a_release_with_an_extension_is_refused_where_protected_deployments_follow() {
        let error = release_a_prebuilt_stack_with_an_extension(signing_plan(), 1).await;

        assert!(
            error.contains("protected deployments follow production")
                && error.contains("signed releases don't support extensions yet")
                && error.contains("`acme`"),
            "{error}"
        );
    }

    /// With no protected deployment on the channel, the release goes on unsigned: it reaches
    /// the extension checks that follow.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn a_release_with_an_extension_goes_on_unsigned_without_protected_deployments() {
        let error = release_a_prebuilt_stack_with_an_extension(signing_plan(), 0).await;

        assert!(
            error.contains("no generated module's folder has its bundle"),
            "{error}"
        );
    }

    /// A plan that signs with a one-admin signer list.
    #[cfg(feature = "platform")]
    fn signing_plan() -> SigningPlan {
        let alice = alien_signing::SecretKey::from_secret_bytes(&[1; 32]).unwrap();
        let list = alien_signing::SignedStatement::new(
            &alien_signing::Envelope {
                kind: alien_signing::Kind::SignerList.as_str().to_string(),
                project: "prj".to_string(),
                install: None,
                sequence: 1,
                not_after: None,
                signer_list_version: 1,
                body: alien_signing::SignerListBody {
                    previous: None,
                    admin_threshold: 1,
                    signers: vec![alien_signing::Signer {
                        id: "alice".to_string(),
                        key: alice.public_key().as_str().to_string(),
                        kind: alien_signing::SignerKind::Device,
                        backend: None,
                        roles: vec![alien_signing::Role::Admin, alien_signing::Role::Release],
                        label: None,
                    }],
                    deny: Vec::new(),
                    keep: Vec::new(),
                    recovered: false,
                },
            }
            .to_payload()
            .unwrap(),
        )
        .sign_with("alice", &alice)
        .unwrap();
        let fingerprint = alien_signing::fingerprint(&list.open().unwrap().digest);
        let chain = alien_signing::SignerChain::from_statements(&fingerprint, &[list]).unwrap();
        SigningPlan::Sign(Box::new(signing::release::ReleaseSigner {
            signer: crate::signing::StatementSigner::Key {
                id: "alice".to_string(),
                key: alice,
            },
            chain,
        }))
    }

    /// Releases a prebuilt stack that lists the extension `acme` with `plan` and `protected`
    /// deployments on its channel, and returns why it
    /// failed. Nothing reaches the platform.
    #[cfg(feature = "platform")]
    async fn release_a_prebuilt_stack_with_an_extension(
        plan: SigningPlan,
        protected: u64,
    ) -> String {
        let server = httpmock::MockServer::start_async().await;
        let created = server
            .mock_async(|when, then| {
                when.method("POST").path("/v1/releases");
                then.status(201);
            })
            .await;
        let mut stack = Stack::new("prebuilt-app".to_string())
            .add(test_container("writer", "registry.example.com/writer@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string()), ResourceLifecycle::Live)
            .build();
        stack.extensions.push(alien_core::ExtensionManifest {
            name: "acme".to_string(),
            version: "0.1.0".to_string(),
            digest: format!("sha256:{}", "0".repeat(64)),
            resource_types: Default::default(),
            egress: Vec::new(),
        });
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().join(".alien");
        let build_dir = output_dir.join("build/test");
        fs::create_dir_all(&build_dir).unwrap();
        fs::write(
            build_dir.join("stack.json"),
            serde_json::to_vec(&stack).unwrap(),
        )
        .unwrap();
        let ctx = ExecutionMode::Platform {
            base_url: server.base_url(),
            api_key: Some("test-key".to_string()),
            no_browser: true,
            workspace: Some("sample-workspace".to_string()),
            project: Some("sample".to_string()),
        };
        let args = ReleaseArgs::try_parse_from(["release", "--prebuilt", "--no-promote"]).unwrap();
        let config = ReleaseConfig {
            project_dir: output.path().to_path_buf(),
            extension_module_dirs: None,
            output_dir,
            manager: None,
            workspace_name: "sample-workspace".to_string(),
            project_link: crate::project_link::ProjectLink::new(
                "sample-workspace".to_string(),
                "prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                "sample".to_string(),
            ),
            git_metadata: None,
            platforms: vec!["test".to_string()],
            onboarding_inputs: vec![],
            signing: SigningState {
                plan,
                protected,
                channel: "production".to_string(),
                promoted: true,
                json: false,
                quiet: true,
            },
        };
        let Err(error) = release_task_core(args, config, &ctx).await else {
            panic!("the release is refused");
        };
        created.assert_hits_async(0).await;
        error.to_string()
    }

    #[tokio::test]
    async fn cached_aws_worker_still_validates_its_local_archive_before_registry_access() {
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().to_path_buf();
        let artifact = output_dir.join("build/aws/job-oldhash");
        std::fs::create_dir_all(&artifact).unwrap();
        let layer = dockdash::Layer::builder()
            .unwrap()
            .data("/app/job", b"legacy application", Some(0o755))
            .unwrap()
            .build()
            .await
            .unwrap();
        dockdash::Image::builder()
            .platform("linux", &dockdash::Arch::ARM64)
            .layer(layer)
            .output_to(artifact.join("linux-aarch64.oci.tar"))
            .build()
            .await
            .unwrap();
        let worker = Worker::new("job".to_string())
            .permissions("job".to_string())
            .code(WorkerCode::Image {
                image: artifact.display().to_string(),
            })
            .build();
        let stack = Stack::new("cached-worker".to_string())
            .add(worker, ResourceLifecycle::Live)
            .build();
        let server = httpmock::MockServer::start_async().await;
        let requests = server
            .mock_async(|when, then| {
                when.any_request();
                then.status(500);
            })
            .await;
        let repository = format!("{}/tests/worker", server.address());
        let cache = HashMap::from([(
            "worker:job-oldhash".to_string(),
            format!("{repository}:legacy"),
        )]);
        save_push_cache(&output_dir, "aws", &cache).unwrap();
        let settings = PushSettings {
            repository,
            destination_label: None,
            options: dockdash::PushOptions {
                protocol: ClientProtocol::Http,
                ..Default::default()
            },
        };
        let error = push_stack_with_cache(stack, Platform::Aws, &output_dir, &settings)
            .await
            .unwrap_err();
        assert_eq!(error.code, "INVALID_RESOURCE_CONFIG");
        assert!(error.to_string().contains("zstd"));
        assert_eq!(requests.hits_async().await, 0);
    }

    #[test]
    fn legacy_aws_push_cache_is_not_reused_but_other_platform_caches_are() {
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().to_path_buf();
        let legacy = HashMap::from([(
            "worker:job-oldhash".to_string(),
            "registry.example.com/job:multiarch".to_string(),
        )]);
        for platform in ["aws", "gcp"] {
            let dir = output_dir.join("build").join(platform);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join(PUSH_CACHE_FILE),
                serde_json::to_vec(&legacy).unwrap(),
            )
            .unwrap();
        }
        assert!(load_push_cache(&output_dir, "aws").is_empty());
        assert_eq!(load_push_cache(&output_dir, "gcp"), legacy);
        let current = HashMap::from([(
            "worker:job-newhash".to_string(),
            "registry.example.com/job:arm64-gzip".to_string(),
        )]);
        save_push_cache(&output_dir, "aws", &current).unwrap();
        assert_eq!(load_push_cache(&output_dir, "aws"), current);
        assert_eq!(load_push_cache(&output_dir, "gcp"), legacy);
    }

    #[test]
    fn concurrent_push_cache_writes_each_land_whole() {
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().to_path_buf();
        std::fs::create_dir_all(output_dir.join("build/aws")).unwrap();

        let writers = (0..8)
            .map(|writer| {
                let output_dir = output_dir.clone();
                std::thread::spawn(move || {
                    let cache = HashMap::from([(format!("worker-{writer}"), writer.to_string())]);
                    for _ in 0..25 {
                        save_push_cache(&output_dir, "aws", &cache)
                            .expect("a concurrent write should not fail");
                    }
                })
            })
            .collect::<Vec<_>>();
        for writer in writers {
            writer.join().unwrap();
        }

        assert_eq!(load_push_cache(&output_dir, "aws").len(), 1);
        let files = std::fs::read_dir(output_dir.join("build/aws"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [std::ffi::OsString::from(push_cache_file_name("aws"))]
        );
    }

    #[tokio::test]
    async fn prebuilt_release_does_not_load_source_configuration() {
        let temporary_dir = tempfile::tempdir().unwrap();
        let missing_project = temporary_dir.path().join("missing");

        let stack = load_source_stack_for_release(true, &missing_project)
            .await
            .expect("prebuilt releases should not inspect the source project");

        assert!(stack.is_none());
    }

    fn daemon_with_image(image: &str) -> Daemon {
        Daemon::new("operator".to_string())
            .permissions("execution".to_string())
            .code(DaemonCode::Image {
                image: image.to_string(),
            })
            .build()
    }

    fn sandbox_with_image(image: &str) -> Sandbox {
        Sandbox::new("sbx".to_string())
            .code(SandboxCode::Image {
                image: image.to_string(),
                bundled_from: None,
            })
            .egress(alien_core::SandboxEgress::Internet)
            .lifecycle(alien_core::SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build()
    }

    /// A sandbox earns the same cache the other compute types do, so an unchanged one is not
    /// re-pushed on every release. A bundle URI is left alone: it names no local artifact.
    #[test]
    fn push_cache_applies_and_collects_for_sandboxes() {
        let local_dir = tempfile::tempdir().unwrap();
        let artifact_dir = local_dir.path().join("sbx-9f8e7d6c");
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let local_path = artifact_dir.to_string_lossy().into_owned();

        let mut stack = Stack::new("cache-test".to_string())
            .add(sandbox_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        // Keyed by the artifact and the agent layered onto it, so another agent misses.
        let key = push_cache_key("sandbox", &local_path, Platform::Aws).expect("a key");
        assert_ne!(key, "sandbox:sbx-9f8e7d6c");
        // An entry from before sandbox manifests dropped their annotations names another digest.
        let annotated = alien_build::sandbox_image_hash("sbx-9f8e7d6c".to_string(), Platform::Aws);
        assert_ne!(key, format!("sandbox:{annotated}"));
        let cache = HashMap::from([(key.clone(), "registry.example.com/base:tag".to_string())]);
        let hits = apply_push_cache(
            &mut stack,
            &cache,
            "registry.example.com/base",
            Platform::Aws,
        );
        assert_eq!(hits, 1, "sandbox local path should hit the cache");
        let sandbox = stack
            .resources()
            .find_map(|(_, e)| e.config.downcast_ref::<Sandbox>().cloned())
            .expect("sandbox should exist");
        assert_eq!(
            sandbox.code,
            SandboxCode::Image {
                image: "registry.example.com/base:tag".to_string(),
                bundled_from: None,
            }
        );

        let pre_push = Stack::new("cache-test".to_string())
            .add(sandbox_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        let pushed = Stack::new("cache-test".to_string())
            .add(
                sandbox_with_image("registry.example.com/base:pushed"),
                ResourceLifecycle::Live,
            )
            .build();
        let mut collected = HashMap::new();
        collect_push_cache_entries(&pushed, &pre_push, &mut collected, Platform::Aws);
        assert_eq!(
            collected.get(&key).map(String::as_str),
            Some("registry.example.com/base:pushed")
        );

        let mut bundle_stack = Stack::new("cache-test".to_string())
            .add(
                sandbox_with_image("s3://acme-bundles-us-east-1/sandbox-bundle/abc/bundle.zip"),
                ResourceLifecycle::Frozen,
            )
            .build();
        assert_eq!(
            apply_push_cache(
                &mut bundle_stack,
                &cache,
                "registry.example.com/base",
                Platform::Aws
            ),
            0,
            "a bundle URI names no artifact the cache could have pushed"
        );
    }

    /// A GCP sandbox's image carries the agent layered at push, so an entry pushed under another
    /// agent (none, as on AWS) is not reused there, and one pushed under this CLI's agent is.
    #[test]
    fn a_gcp_sandbox_is_reused_only_under_the_agent_this_cli_layers() {
        let local_dir = tempfile::tempdir().unwrap();
        let artifact_dir = local_dir.path().join("sbx-9f8e7d6c");
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let local_path = artifact_dir.to_string_lossy().into_owned();
        let built = Stack::new("cache-test".to_string())
            .add(sandbox_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        let pushed = Stack::new("cache-test".to_string())
            .add(
                sandbox_with_image("registry.example.com/base:pushed"),
                ResourceLifecycle::Live,
            )
            .build();

        let mut without_agent = HashMap::new();
        collect_push_cache_entries(&pushed, &built, &mut without_agent, Platform::Aws);
        assert_eq!(
            apply_push_cache(
                &mut built.clone(),
                &without_agent,
                "registry.example.com/base",
                Platform::Gcp,
            ),
            0
        );

        let mut with_agent = HashMap::new();
        collect_push_cache_entries(&pushed, &built, &mut with_agent, Platform::Gcp);
        assert_eq!(
            apply_push_cache(
                &mut built.clone(),
                &with_agent,
                "registry.example.com/base",
                Platform::Gcp,
            ),
            1
        );
    }

    #[test]
    fn push_cache_applies_and_collects_for_daemons() {
        let local_dir = tempfile::tempdir().unwrap();
        let artifact_dir = local_dir.path().join("operator-a1b2c3d4");
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let local_path = artifact_dir.to_string_lossy().into_owned();

        // apply: a cached URI for the artifact dir's key replaces the daemon's local path.
        let mut stack = Stack::new("cache-test".to_string())
            .add(daemon_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        let cache = HashMap::from([(
            "daemon:operator-a1b2c3d4".to_string(),
            "registry.example.com/operator:tag".to_string(),
        )]);
        let hits = apply_push_cache(
            &mut stack,
            &cache,
            "registry.example.com/operator",
            Platform::Aws,
        );
        assert_eq!(hits, 1, "daemon local path should hit the cache");
        let daemon = stack
            .resources()
            .find_map(|(_, e)| e.config.downcast_ref::<Daemon>().cloned())
            .expect("daemon should exist");
        assert_eq!(
            daemon.code,
            DaemonCode::Image {
                image: "registry.example.com/operator:tag".to_string()
            }
        );

        // collect: pushed daemon URI lands in the cache keyed by the original dir name.
        let pre_push = Stack::new("cache-test".to_string())
            .add(daemon_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        let pushed = Stack::new("cache-test".to_string())
            .add(
                daemon_with_image("registry.example.com/operator:pushed"),
                ResourceLifecycle::Live,
            )
            .build();
        let mut collected = HashMap::new();
        collect_push_cache_entries(&pushed, &pre_push, &mut collected, Platform::Aws);
        assert_eq!(
            collected
                .get("daemon:operator-a1b2c3d4")
                .map(String::as_str),
            Some("registry.example.com/operator:pushed")
        );
    }

    #[test]
    fn native_worker_cache_does_not_replace_a_linux_resource_sharing_its_artifacts() {
        let local_dir = tempfile::tempdir().unwrap();
        let artifact_dir = local_dir.path().join("shared-artifacts");
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let local_path = artifact_dir.to_string_lossy().into_owned();
        let mut stack = Stack::new("cache-test".to_string())
            .add(
                Worker::new("worker".to_string())
                    .code(WorkerCode::Image {
                        image: local_path.clone(),
                    })
                    .permissions("execution".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .add(sandbox_with_image(&local_path), ResourceLifecycle::Live)
            .build();
        let cache = HashMap::from([(
            "worker:shared-artifacts".to_string(),
            "registry.example.com/base:native".to_string(),
        )]);
        assert_eq!(
            apply_push_cache(
                &mut stack,
                &cache,
                "registry.example.com/base",
                Platform::Aws
            ),
            1
        );
        let sandbox = stack
            .resources()
            .find_map(|(_, entry)| entry.config.downcast_ref::<Sandbox>())
            .unwrap();
        assert_eq!(
            sandbox.code,
            SandboxCode::Image {
                image: local_path,
                bundled_from: None
            }
        );
    }

    #[test]
    fn push_cache_does_not_cross_destination_repositories() {
        let local_dir = tempfile::tempdir().unwrap();
        let artifact_dir = local_dir.path().join("worker-a1b2c3d4");
        std::fs::create_dir_all(&artifact_dir).unwrap();
        let local_path = artifact_dir.to_string_lossy().into_owned();
        let mut stack = Stack::new("cache-test".to_string())
            .add(
                Worker::new("worker".to_string())
                    .code(WorkerCode::Image {
                        image: local_path.clone(),
                    })
                    .permissions("execution".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();
        let cache = HashMap::from([(
            "worker:worker-a1b2c3d4".to_string(),
            "manager.dev.example/artifacts-project-a:worker-tag".to_string(),
        )]);

        let hits = apply_push_cache(
            &mut stack,
            &cache,
            "manager.prod.example/artifacts-project-b",
            Platform::Aws,
        );

        assert_eq!(hits, 0);
        let worker = stack
            .resources()
            .find_map(|(_, entry)| entry.config.downcast_ref::<Worker>())
            .expect("worker should exist");
        assert_eq!(worker.code, WorkerCode::Image { image: local_path });
    }

    #[test]
    fn stack_with_no_daemons_does_not_require_x86_64() {
        let stack = Stack::new("nothing".to_string()).build();
        assert!(!stack_requires_x86_64_on_aws(&stack));
    }

    #[test]
    fn stack_with_cluster_no_nested_virt_does_not_require_x86_64() {
        use alien_core::{CapacityGroup, ComputeCluster};
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: None,
                profile: None,
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: None,
                data_disk_gib_range: None,
            })
            .build();
        let stack = Stack::new("no-nested".to_string())
            .add(cluster, ResourceLifecycle::Frozen)
            .add(
                daemon_with_image("ghcr.io/test/agent:1"),
                ResourceLifecycle::Live,
            )
            .build();
        assert!(!stack_requires_x86_64_on_aws(&stack));
    }

    #[test]
    fn stack_with_cluster_capacity_group_nested_virt_requires_x86_64() {
        use alien_core::{CapacityGroup, ComputeCluster};
        let cluster = ComputeCluster::new("compute".to_string())
            .capacity_group(CapacityGroup {
                group_id: "general".to_string(),
                instance_type: Some("m8i.xlarge".to_string()),
                profile: None,
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        let stack = Stack::new("nested".to_string())
            .add(cluster, ResourceLifecycle::Frozen)
            .add(
                daemon_with_image("ghcr.io/test/agent:1"),
                ResourceLifecycle::Live,
            )
            .build();
        assert!(stack_requires_x86_64_on_aws(&stack));
    }

    #[test]
    fn parse_kubernetes_base_platform_accepts_clouds_for_kubernetes_releases() {
        assert_eq!(
            parse_kubernetes_base_platform(true, Some("aws")).unwrap(),
            Some(Platform::Aws)
        );
        assert_eq!(
            parse_kubernetes_base_platform(true, Some("gcp")).unwrap(),
            Some(Platform::Gcp)
        );
        assert_eq!(
            parse_kubernetes_base_platform(true, Some("azure")).unwrap(),
            Some(Platform::Azure)
        );
    }

    #[test]
    fn parse_kubernetes_base_platform_rejects_releases_without_kubernetes() {
        assert!(parse_kubernetes_base_platform(false, Some("aws")).is_err());
    }

    #[test]
    fn parse_kubernetes_base_platform_rejects_non_cloud_platforms() {
        assert!(parse_kubernetes_base_platform(true, Some("kubernetes")).is_err());
        assert!(parse_kubernetes_base_platform(true, Some("local")).is_err());
    }

    #[test]
    fn group_auto_builds_keeps_equivalent_targets_in_order() {
        let plans = vec![
            test_plan(
                "aws",
                alien_build::settings::PlatformBuildSettings::Aws {
                    managing_account_id: None,
                },
            ),
            test_plan("gcp", alien_build::settings::PlatformBuildSettings::Gcp {}),
            test_plan(
                "azure",
                alien_build::settings::PlatformBuildSettings::Azure {},
            ),
        ];

        let groups = group_auto_builds(plans);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0].platform, "aws");
        assert_eq!(
            groups[1]
                .iter()
                .map(|plan| plan.platform.as_str())
                .collect::<Vec<_>>(),
            vec!["gcp", "azure"]
        );
    }

    #[test]
    fn local_release_auto_build_defaults_to_linux_targets() {
        let temp = tempfile::tempdir().unwrap();
        let settings = auto_build_settings_for_platform(
            "local",
            &temp.path().join(".alien"),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(
            settings.targets,
            Some(alien_core::BinaryTarget::LINUX.to_vec())
        );
    }

    #[test]
    fn machines_release_auto_build_uses_machines_platform() {
        let temp = tempfile::tempdir().unwrap();
        let settings = auto_build_settings_for_platform(
            "machines",
            &temp.path().join(".alien"),
            None,
            None,
            None,
        )
        .unwrap();

        assert_eq!(settings.platform.runtime_platform(), Platform::Machines);
        assert_eq!(settings.targets, None);
    }

    #[test]
    fn rebase_prebuilt_stack_image_paths_rewrites_copied_artifact_path() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join(".alien");
        let artifact_dir = output_dir.join("build").join("gcp").join("writer-12345678");
        std::fs::create_dir_all(&artifact_dir).unwrap();

        let original_image = "/tmp/original-checkout/.alien/build/gcp/writer-12345678";
        let mut stack = Stack::new("demo".to_string())
            .add(
                test_container("writer", original_image.to_string()),
                alien_core::ResourceLifecycle::Live,
            )
            .build();

        rebase_prebuilt_stack_image_paths(&mut stack, &output_dir).unwrap();

        let (_, entry) = stack.resources().next().unwrap();
        let container = entry.config.downcast_ref::<Container>().unwrap();
        assert_eq!(
            container_image(container),
            artifact_dir.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn rebase_prebuilt_stack_image_paths_rewrites_merged_target_artifact_path() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join(".alien");
        let artifact_dir = output_dir.join("build").join("aws").join("web-12345678");
        std::fs::create_dir_all(&artifact_dir).unwrap();

        let original_image = "/tmp/original-checkout/.alien-arm64/build/aws/web-12345678";
        let mut stack = Stack::new("demo".to_string())
            .add(
                test_container("web", original_image.to_string()),
                alien_core::ResourceLifecycle::Live,
            )
            .build();

        rebase_prebuilt_stack_image_paths(&mut stack, &output_dir).unwrap();

        let (_, entry) = stack.resources().next().unwrap();
        let container = entry.config.downcast_ref::<Container>().unwrap();
        assert_eq!(
            container_image(container),
            artifact_dir.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn rebase_prebuilt_stack_image_paths_keeps_remote_image_refs() {
        let temp = tempfile::tempdir().unwrap();
        let output_dir = temp.path().join(".alien");
        let image = "registry.example.com/demo/writer:latest";
        let mut stack = Stack::new("demo".to_string())
            .add(
                test_container("writer", image.to_string()),
                alien_core::ResourceLifecycle::Live,
            )
            .build();

        rebase_prebuilt_stack_image_paths(&mut stack, &output_dir).unwrap();

        let (_, entry) = stack.resources().next().unwrap();
        let container = entry.config.downcast_ref::<Container>().unwrap();
        assert_eq!(container_image(container), image);
    }

    fn test_plan(
        platform: &str,
        platform_settings: alien_build::settings::PlatformBuildSettings,
    ) -> AutoBuildPlan {
        AutoBuildPlan {
            platform: platform.to_string(),
            settings: alien_build::settings::BuildSettings {
                output_directory: ".alien".to_string(),
                platform: platform_settings,
                targets: None,
                cache_url: None,
                override_base_image: None,
                debug_mode: false,
                rebuild: false,
                pull_base_images: false,
                require_pinned_base_images: false,
            },
        }
    }

    /// A manager mid-rollout: its repository resolution names `acme-artifacts/prj_a` until the
    /// registry is renamed after the first resolve, then `artifacts/prj_a`. Its registry refuses
    /// the writes `refuses` picks under the old name exactly as a renamed manager does, and serves
    /// every other request from a real registry. Returns the manager URL and how often the
    /// repository was resolved.
    async fn start_renaming_manager(
        refuses: fn(&http::request::Parts) -> bool,
    ) -> (String, Arc<AtomicUsize>) {
        let registry = container_registry::ContainerRegistry::builder()
            .build_for_testing()
            .run_in_background();
        let upstream = format!("http://{}", registry.bound_addr());
        let resolves = Arc::new(AtomicUsize::new(0));
        let resolved = resolves.clone();
        let resolve = move || {
            let repository = if resolved.fetch_add(1, Ordering::SeqCst) == 0 {
                "acme-artifacts/prj_a"
            } else {
                "artifacts/prj_a"
            };
            std::future::ready(axum::Json(serde_json::json!({
                "repositoryName": repository,
                "name": repository,
            })))
        };
        let client = reqwest::Client::new();
        let app = axum::Router::new()
            .route("/v1/build-config", axum::routing::get(resolve.clone()))
            .route(
                "/v1/artifact-registry/repositories/prj_a",
                axum::routing::get(resolve),
            )
            .fallback(move |request: axum::extract::Request| {
                let client = client.clone();
                let upstream = upstream.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    if parts.uri.path().starts_with("/v2/acme-artifacts/") && refuses(&parts) {
                        let refusal = serde_json::json!({"errors": [{
                            "code": "DENIED",
                            "message": alien_core::bindings::LEGACY_REPOSITORY_PUSH_REFUSAL,
                        }]});
                        return (http::StatusCode::FORBIDDEN, refusal.to_string()).into_response();
                    }
                    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    let mut forwarded = client
                        .request(parts.method, format!("{upstream}{}", parts.uri))
                        .body(body);
                    for (name, value) in &parts.headers {
                        if name != http::header::AUTHORIZATION && name != http::header::HOST {
                            forwarded = forwarded.header(name, value);
                        }
                    }
                    let response = forwarded.send().await.unwrap();
                    let mut answer = http::Response::builder().status(response.status());
                    for (name, value) in response.headers() {
                        answer = answer.header(name, value);
                    }
                    answer
                        .body(axum::body::Body::from(response.bytes().await.unwrap()))
                        .unwrap()
                        .into_response()
                }
            });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let _registry = registry;
            axum::serve(listener, app).await.unwrap()
        });
        (url, resolves)
    }

    fn is_write(parts: &http::request::Parts) -> bool {
        !matches!(parts.method, http::Method::GET | http::Method::HEAD)
    }

    /// The rename lands between the per-architecture pushes and the image index that joins them.
    fn is_image_index_push(parts: &http::request::Parts) -> bool {
        parts.method == http::Method::PUT
            && parts
                .headers
                .get(http::header::CONTENT_TYPE)
                .is_some_and(|value| value == "application/vnd.oci.image.index.v1+json")
    }

    /// A push refused because the registry was renamed after the repository was resolved is
    /// pushed again under the name resolution gives now, and the stack names only that one:
    /// whether the rename refuses the first upload of a single-architecture image or only the
    /// image index of a multi-architecture one.
    #[tokio::test]
    async fn a_push_refused_by_a_registry_rename_is_pushed_again_under_the_current_name() {
        let cases: [(fn(&http::request::Parts) -> bool, &[&str]); 2] = [
            (is_write, &["linux-x64"]),
            (is_image_index_push, &["linux-x64", "linux-aarch64"]),
        ];
        for (refuses, targets) in cases {
            let (manager_url, resolves) = start_renaming_manager(refuses).await;
            let output = tempfile::tempdir().unwrap();
            let output_dir = output.path().to_path_buf();
            let artifact = output_dir.join("build/kubernetes/web-hash");
            std::fs::create_dir_all(&artifact).unwrap();
            for target in targets {
                let layer = dockdash::Layer::builder()
                    .unwrap()
                    .data("/app/web", target.as_bytes(), Some(0o755))
                    .unwrap()
                    .build()
                    .await
                    .unwrap();
                let arch = if *target == "linux-x64" {
                    dockdash::Arch::Amd64
                } else {
                    dockdash::Arch::ARM64
                };
                dockdash::Image::builder()
                    .platform("linux", &arch)
                    .layer(layer)
                    .output_to(artifact.join(format!("{target}.oci.tar")))
                    .build()
                    .await
                    .unwrap();
            }
            let stack = Stack::new("renamed".to_string())
                .add(
                    test_container("web", artifact.display().to_string()),
                    ResourceLifecycle::Live,
                )
                .build();
            let ctx = ExecutionMode::Standalone {
                server_url: manager_url.clone(),
                api_key: "test-token".to_string(),
            };
            let args = ReleaseArgs::try_parse_from(["release"]).unwrap();

            let pushed = push_platform_stack(
                &args,
                &ctx,
                "prj_a",
                Platform::Kubernetes,
                stack,
                &output_dir,
                false,
            )
            .await
            .unwrap_or_else(|e| panic!("{targets:?}: the push is retried: {e:?}"))
            .0;

            let host = manager_url.trim_start_matches("http://");
            let images: Vec<String> = pushed
                .resources()
                .filter_map(|(_, entry)| entry.config.downcast_ref::<Container>())
                .map(|container| container_image(container).to_string())
                .collect();
            assert_eq!(images.len(), 1, "{targets:?}");
            assert!(
                images[0].starts_with(&format!("{host}/artifacts/prj_a@sha256:")),
                "{targets:?}: {images:?}"
            );
            assert_eq!(resolves.load(Ordering::SeqCst), 2, "{targets:?}");
            let reference = oci_client::Reference::try_from(images[0].as_str()).unwrap();
            let client = oci_client::Client::new(oci_client::client::ClientConfig {
                protocol: oci_client::client::ClientProtocol::Http,
                ..Default::default()
            });
            client
                .fetch_manifest_digest(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
                .await
                .unwrap_or_else(|e| panic!("{targets:?}: the released image is missing: {e}"));
        }
    }

    /// Every release names its pushed images by digest (main does since #1487);
    /// signing additionally checks each digest against the archive it was
    /// built from, and refuses to sign an image it can't vouch for.
    #[tokio::test]
    async fn signed_and_unsigned_releases_pin_images_to_the_same_digest() {
        let (manager_url, _) = start_renaming_manager(|_| false).await;
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().to_path_buf();
        let artifact = output_dir.join("build/kubernetes/web-hash");
        std::fs::create_dir_all(&artifact).unwrap();
        let layer = dockdash::Layer::builder()
            .unwrap()
            .data("/app/web", b"web", Some(0o755))
            .unwrap()
            .build()
            .await
            .unwrap();
        dockdash::Image::builder()
            .platform("linux", &dockdash::Arch::Amd64)
            .layer(layer)
            .output_to(artifact.join("linux-x64.oci.tar"))
            .build()
            .await
            .unwrap();
        let stack = Stack::new("pinned".to_string())
            .add(
                test_container("web", artifact.display().to_string()),
                ResourceLifecycle::Live,
            )
            .build();
        let ctx = ExecutionMode::Standalone {
            server_url: manager_url.clone(),
            api_key: "test-token".to_string(),
        };
        let args = ReleaseArgs::try_parse_from(["release"]).unwrap();
        let image = |stack: &Stack| {
            let (_, entry) = stack.resources().next().unwrap();
            container_image(entry.config.downcast_ref::<Container>().unwrap()).to_string()
        };

        let unsigned = push_platform_stack(
            &args,
            &ctx,
            "prj_a",
            Platform::Kubernetes,
            stack.clone(),
            &output_dir,
            false,
        )
        .await
        .unwrap()
        .0;
        let host = manager_url.trim_start_matches("http://");
        let unsigned_ref = image(&unsigned);
        assert!(
            unsigned_ref.starts_with(&format!("{host}/acme-artifacts/prj_a@sha256:")),
            "an unsigned release names its image by digest, as main does: {unsigned_ref}"
        );

        let signed = push_platform_stack(
            &args,
            &ctx,
            "prj_a",
            Platform::Kubernetes,
            stack,
            &output_dir,
            true,
        )
        .await
        .unwrap();
        assert_eq!(signed.1, None, "every image built here is pinned");
        let pinned = image(&signed.0);
        let client = oci_client::Client::new(oci_client::client::ClientConfig {
            protocol: oci_client::client::ClientProtocol::Http,
            ..Default::default()
        });
        let digest = unsigned_ref.rsplit_once('@').unwrap().1.to_string();
        // This manager names another repository on the second resolve; the
        // content, and so the digest, is the same.
        assert_eq!(pinned, format!("{host}/artifacts/prj_a@{digest}"));
        let served = client
            .fetch_manifest_digest(
                &oci_client::Reference::try_from(pinned.as_str()).unwrap(),
                &oci_client::secrets::RegistryAuth::Anonymous,
            )
            .await
            .unwrap();
        assert_eq!(
            served, digest,
            "the pinned reference resolves to the pushed image"
        );
    }

    /// The registry can't vouch for an image this release didn't build, so
    /// signing needs the developer to name it by digest; without one the
    /// release goes out unsigned, saying why.
    #[tokio::test]
    async fn signing_an_image_not_built_here_needs_its_digest() {
        let (manager_url, _) = start_renaming_manager(|_| false).await;
        let output = tempfile::tempdir().unwrap();
        let ctx = ExecutionMode::Standalone {
            server_url: manager_url.clone(),
            api_key: "test-token".to_string(),
        };
        let args = ReleaseArgs::try_parse_from(["release"]).unwrap();
        let stack_with = |image: &str| {
            Stack::new("remote".to_string())
                .add(
                    test_container("web", image.to_string()),
                    ResourceLifecycle::Live,
                )
                .build()
        };
        let push = |stack: Stack, sign: bool| {
            let output_dir = output.path().to_path_buf();
            let (args, ctx) = (&args, &ctx);
            async move {
                push_platform_stack(
                    args,
                    ctx,
                    "prj_a",
                    Platform::Kubernetes,
                    stack,
                    &output_dir,
                    sign,
                )
                .await
            }
        };

        let (_, unpinned) = push(stack_with("registry.example.com/team/web:v1"), true)
            .await
            .unwrap();
        let reason = unpinned.expect("a tag the release didn't push can't be signed");
        assert!(reason.contains("name it by digest"), "{reason}");

        let pinned = format!("registry.example.com/team/web@sha256:{}", "a".repeat(64));
        let (_, unpinned) = push(stack_with(&pinned), true)
            .await
            .expect("a digest the developer named is signed as is");
        assert_eq!(unpinned, None);
        push(stack_with("registry.example.com/team/web:v1"), false)
            .await
            .expect("an unsigned release keeps accepting tags");
    }

    #[test]
    fn image_repository_strips_only_the_tag() {
        assert_eq!(
            image_repository("host:5000/team/app:v1"),
            "host:5000/team/app"
        );
        assert_eq!(image_repository("host:5000/team/app"), "host:5000/team/app");
        assert_eq!(image_repository("host/app:v1@sha256:abc"), "host/app");
    }

    /// A hosted manager in front of a real registry. It names the project's repository
    /// `artifacts/prj_a`; when `splits` it answers a `proxyOnly` request with
    /// `primary-artifacts/prj_a`, as the hosted manager does, and otherwise ignores the field, as a
    /// manager from before it does. Records each repository request body. `others`, when set, is
    /// what the platform answers as the project's other managers; an older platform answers none.
    #[cfg(feature = "platform")]
    async fn start_hosted_manager(
        splits: bool,
        others: Arc<std::sync::Mutex<Option<serde_json::Value>>>,
    ) -> (String, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
        use axum::{extract::Json, routing::get};

        let registry = container_registry::ContainerRegistry::builder()
            .build_for_testing()
            .run_in_background();
        let upstream = format!("http://{}", registry.bound_addr());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let manager_url = url.clone();
        let client = reqwest::Client::new();
        let app = axum::Router::new()
            .route(
                "/v1/resolve",
                get(move || {
                    let mut resolved = serde_json::json!({
                        "managerUrl": manager_url,
                        "projectId": "prj_a",
                    });
                    if let Some(others) = others.lock().unwrap().clone() {
                        resolved["otherManagers"] = others;
                    }
                    async move { axum::Json(resolved) }
                }),
            )
            .route(
                "/v1/artifact-registry/repositories/prj_a",
                get(|| async { axum::Json(serde_json::json!({ "name": "artifacts/prj_a" })) }),
            )
            .route(
                "/v1/artifact-registry/repositories",
                axum::routing::post(move |Json(body): Json<serde_json::Value>| {
                    let recorded = recorded.clone();
                    async move {
                        let proxy_only = body["proxyOnly"] == serde_json::json!(true);
                        recorded.lock().unwrap().push(body);
                        let name = if splits && proxy_only {
                            "primary-artifacts/prj_a"
                        } else {
                            "artifacts/prj_a"
                        };
                        axum::Json(serde_json::json!({ "id": name, "name": name, "uri": name }))
                    }
                }),
            )
            .fallback(move |request: axum::extract::Request| {
                let client = client.clone();
                let upstream = upstream.clone();
                async move {
                    let (parts, body) = request.into_parts();
                    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    let mut forwarded = client
                        .request(parts.method, format!("{upstream}{}", parts.uri))
                        .body(body);
                    for (name, value) in &parts.headers {
                        if name != http::header::AUTHORIZATION && name != http::header::HOST {
                            forwarded = forwarded.header(name, value);
                        }
                    }
                    let response = forwarded.send().await.unwrap();
                    let mut answer = http::Response::builder().status(response.status());
                    for (name, value) in response.headers() {
                        answer = answer.header(name, value);
                    }
                    answer
                        .body(axum::body::Body::from(response.bytes().await.unwrap()))
                        .unwrap()
                        .into_response()
                }
            });
        tokio::spawn(async move {
            let _registry = registry;
            axum::serve(listener, app).await.unwrap()
        });
        (url, requests)
    }

    /// Writes a Linux ARM64 image holding `marker` where `alien build` leaves a resource's image,
    /// with the gzip layers a Lambda worker image needs.
    async fn write_arm64_artifact(dir: &Path, marker: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let layer = dockdash::Layer::builder()
            .unwrap()
            .compression(dockdash::LayerCompression::Gzip)
            .data("/app/marker", marker.as_bytes(), Some(0o644))
            .unwrap()
            .build()
            .await
            .unwrap();
        dockdash::Image::builder()
            .platform("linux", &dockdash::Arch::ARM64)
            .layer(layer)
            .output_to(dir.join(format!(
                "{}.oci.tar",
                alien_core::BinaryTarget::LinuxArm64.runtime_platform_id()
            )))
            .build()
            .await
            .unwrap();
    }

    /// An AWS release through a hosted manager pushes container and daemon images, which only
    /// the manager's registry serves, to the repository the manager keeps for them, and the
    /// worker's image to the project repository, the one AWS copies to the worker's region. A
    /// manager that keeps one repository receives every image there, as before.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn aws_container_and_daemon_images_go_where_the_manager_keeps_proxy_only_images() {
        for splits in [true, false] {
            let (url, requests) = start_hosted_manager(splits, Arc::default()).await;
            let output = tempfile::tempdir().unwrap();
            let output_dir = output.path().to_path_buf();
            let build = output_dir.join("build/aws");
            for name in ["web", "agent", "jobs"] {
                write_arm64_artifact(&build.join(name), name).await;
            }
            let artifact = |name: &str| build.join(name).display().to_string();
            let daemon = Daemon::new("agent".to_string())
                .permissions("execution".to_string())
                .code(DaemonCode::Image {
                    image: artifact("agent"),
                })
                .build();
            let worker = Worker::new("jobs".to_string())
                .code(WorkerCode::Image {
                    image: artifact("jobs"),
                })
                .permissions("execution".to_string())
                .build();
            let stack = Stack::new("split".to_string())
                .add(
                    test_container("web", artifact("web")),
                    ResourceLifecycle::Live,
                )
                .add(daemon, ResourceLifecycle::Live)
                .add(worker, ResourceLifecycle::Live)
                .build();
            let ctx = ExecutionMode::Platform {
                base_url: url.clone(),
                api_key: Some("test-key".to_string()),
                no_browser: true,
                workspace: Some("sample-workspace".to_string()),
                project: Some("prj_a".to_string()),
            };
            let args = ReleaseArgs::try_parse_from(["release"]).unwrap();

            let pushed = push_platform_stack(
                &args,
                &ctx,
                "prj_a",
                Platform::Aws,
                stack,
                &output_dir,
                false,
            )
            .await
            .unwrap_or_else(|e| panic!("splits={splits}: push failed: {e:?}"))
            .0;

            let host = url.trim_start_matches("http://");
            let proxy_only = if splits {
                "primary-artifacts/prj_a"
            } else {
                "artifacts/prj_a"
            };
            let images: HashMap<String, String> = pushed
                .resources()
                .map(|(id, entry)| {
                    let image = if let Some(container) = entry.config.downcast_ref::<Container>() {
                        container_image(container).to_string()
                    } else if let Some(daemon) = entry.config.downcast_ref::<Daemon>() {
                        match &daemon.code {
                            DaemonCode::Image { image } => image.clone(),
                            DaemonCode::Source { .. } => panic!("expected image daemon"),
                        }
                    } else if let Some(worker) = entry.config.downcast_ref::<Worker>() {
                        match &worker.code {
                            WorkerCode::Image { image } => image.clone(),
                            WorkerCode::Source { .. } => panic!("expected image worker"),
                        }
                    } else {
                        panic!("unexpected resource {id}")
                    };
                    (id.clone(), image)
                })
                .collect();
            for (id, repository) in [
                ("web", proxy_only),
                ("agent", proxy_only),
                ("jobs", "artifacts/prj_a"),
            ] {
                let image = &images[id];
                assert!(
                    image.starts_with(&format!("{host}/{repository}:")),
                    "splits={splits}: {id} was pushed to {image}"
                );
                // The release names an image the registry really holds.
                let reference = oci_client::Reference::try_from(image.as_str()).unwrap();
                oci_client::Client::new(oci_client::client::ClientConfig {
                    protocol: oci_client::client::ClientProtocol::Http,
                    ..Default::default()
                })
                .fetch_manifest_digest(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
                .await
                .unwrap_or_else(|e| panic!("splits={splits}: {image} is missing: {e}"));
            }
            assert_eq!(
                requests.lock().unwrap().as_slice(),
                [serde_json::json!({ "name": "prj_a", "proxyOnly": true })],
                "splits={splits}: one request for the proxy-only repository, none for others"
            );
        }
    }

    /// A deployment pulls from its own manager's registry, so an AWS release puts every image in
    /// each manager's own repository for it, under the tag or digest the release names. A manager
    /// added after a first release gets the images from the next one, even when nothing was built
    /// in between, and one that is down doesn't fail the release.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn aws_images_reach_every_manager_of_the_project() {
        for signed in [false, true] {
            let others = Arc::new(std::sync::Mutex::new(None));
            let (url, _) = start_hosted_manager(false, others.clone()).await;
            let (second_url, _) = start_hosted_manager(true, Arc::default()).await;
            let output = tempfile::tempdir().unwrap();
            let output_dir = output.path().to_path_buf();
            let build = output_dir.join("build/aws");
            for name in ["web", "jobs"] {
                write_arm64_artifact(&build.join(name), name).await;
            }
            let artifact = |name: &str| build.join(name).display().to_string();
            let worker = Worker::new("jobs".to_string())
                .code(WorkerCode::Image {
                    image: artifact("jobs"),
                })
                .permissions("execution".to_string())
                .build();
            let public = format!("docker.io/library/redis@sha256:{}", "a".repeat(64));
            let stack = Stack::new("everywhere".to_string())
                .add(
                    test_container("web", artifact("web")),
                    ResourceLifecycle::Live,
                )
                .add(
                    test_container("cache", public.clone()),
                    ResourceLifecycle::Live,
                )
                .add(worker, ResourceLifecycle::Live)
                .build();
            let ctx = ExecutionMode::Platform {
                base_url: url.clone(),
                api_key: Some("test-key".to_string()),
                no_browser: true,
                workspace: Some("sample-workspace".to_string()),
                project: Some("prj_a".to_string()),
            };
            let args = ReleaseArgs::try_parse_from(["release"]).unwrap();
            let release = || async {
                let (pushed, unpinned) = push_platform_stack(
                    &args,
                    &ctx,
                    "prj_a",
                    Platform::Aws,
                    stack.clone(),
                    &output_dir,
                    signed,
                )
                .await
                .unwrap_or_else(|e| panic!("signed={signed}: push failed: {e:?}"));
                assert_eq!(unpinned, None, "signed={signed}");
                pushed
                    .resources()
                    .map(|(id, entry)| {
                        let image = code_image(&entry.config).expect("an image");
                        (id.clone(), image.to_string())
                    })
                    .collect::<HashMap<_, _>>()
            };
            let digest = |image: String| async move {
                alien_build::registry::manifest_digest(
                    &image,
                    &dockdash::PushOptions {
                        protocol: ClientProtocol::Http,
                        ..Default::default()
                    },
                )
                .await
                .unwrap()
            };
            let host = url.trim_start_matches("http://");
            let second_host = second_url.trim_start_matches("http://");
            let on_second = |id: &str, image: &str| {
                let reference = image
                    .strip_prefix(&format!("{host}/artifacts/prj_a"))
                    .unwrap_or_else(|| panic!("signed={signed}: {id} is released as {image}"))
                    .to_string();
                let repository = if id == "web" {
                    "primary-artifacts/prj_a"
                } else {
                    "artifacts/prj_a"
                };
                format!("{second_host}/{repository}{reference}")
            };

            let first = release().await;
            assert_eq!(first["cache"], public);
            for id in ["web", "jobs"] {
                assert_eq!(digest(on_second(id, &first[id])).await, None);
            }

            // Accepts connections and never answers.
            let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let silent_url = format!("http://{}", silent.local_addr().unwrap());
            *others.lock().unwrap() = Some(serde_json::json!([
                { "managerName": "down", "managerUrl": "http://127.0.0.1:1" },
                { "managerName": "silent", "managerUrl": silent_url },
                { "managerName": "second", "managerUrl": second_url },
            ]));
            let released = release().await;
            assert_eq!(released, first, "the release names one address per image");
            for id in ["web", "jobs"] {
                let expected = digest(released[id].clone()).await;
                assert!(expected.is_some(), "signed={signed}: {id} is missing");
                assert_eq!(
                    digest(on_second(id, &released[id])).await,
                    expected,
                    "signed={signed}: {id} on the second manager"
                );
            }
        }
    }

    /// Each manager renames its own repositories in its own rollout, so a push another manager
    /// refuses for that is pushed again there under its current name.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn a_rename_on_another_manager_is_pushed_again_there() {
        let (second_url, resolves) = start_renaming_manager(is_write).await;
        let others = serde_json::json!([{ "managerName": "second", "managerUrl": second_url }]);
        let (url, _) =
            start_hosted_manager(false, Arc::new(std::sync::Mutex::new(Some(others)))).await;
        let output = tempfile::tempdir().unwrap();
        let output_dir = output.path().to_path_buf();
        let artifact = output_dir.join("build/aws/jobs");
        write_arm64_artifact(&artifact, "jobs").await;
        let worker = Worker::new("jobs".to_string())
            .code(WorkerCode::Image {
                image: artifact.display().to_string(),
            })
            .permissions("execution".to_string())
            .build();
        let stack = Stack::new("renamed".to_string())
            .add(worker, ResourceLifecycle::Live)
            .build();
        let ctx = ExecutionMode::Platform {
            base_url: url.clone(),
            api_key: Some("test-key".to_string()),
            no_browser: true,
            workspace: Some("sample-workspace".to_string()),
            project: Some("prj_a".to_string()),
        };
        let args = ReleaseArgs::try_parse_from(["release"]).unwrap();

        let (released, _) = push_platform_stack(
            &args,
            &ctx,
            "prj_a",
            Platform::Aws,
            stack,
            &output_dir,
            false,
        )
        .await
        .expect("pushes");

        let (_, entry) = released.resources().next().unwrap();
        let on_second = code_image(&entry.config).unwrap().replace(
            url.trim_start_matches("http://"),
            second_url.trim_start_matches("http://"),
        );
        assert!(on_second.contains("/artifacts/prj_a:"), "{on_second}");
        let options = dockdash::PushOptions {
            protocol: ClientProtocol::Http,
            ..Default::default()
        };
        let digest = alien_build::registry::manifest_digest(&on_second, &options).await;
        assert!(digest.unwrap().is_some(), "{on_second} is missing");
        assert_eq!(resolves.load(Ordering::SeqCst), 2);
    }

    fn test_container(name: &str, image: String) -> Container {
        Container::new(name.to_string())
            .code(ContainerCode::Image { image })
            .cpu(alien_core::ResourceSpec {
                min: "0.5".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "512Mi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("execution".to_string())
            .build()
    }

    fn container_image(container: &Container) -> &str {
        match &container.code {
            ContainerCode::Image { image } => image,
            ContainerCode::Source { .. } => panic!("expected image container"),
        }
    }

    /// A release is created only after every image is pushed, so the release flow must refuse a
    /// missing channel before it loads the stack. The test runs in a directory with no stack:
    /// an existing channel gets past the check and fails on the stack, a missing one fails on
    /// the channel.
    #[cfg(feature = "platform")]
    #[tokio::test]
    async fn a_missing_release_channel_fails_before_the_stack_is_loaded() {
        use axum::{extract::Query, routing::get, Json, Router};

        let project = || {
            serde_json::json!({
                "id": "prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "name": "sample",
                "workspaceId": "ws_aaaaaaaaaaaaaaaaaaaaaaaa",
                "createdAt": "2026-01-01T00:00:00Z",
            })
        };
        let app = Router::new()
            .route(
                "/v1/projects/sample",
                get(move || async move { Json(project()) }),
            )
            .route(
                "/v1/release-channels",
                get(|Query(query): Query<HashMap<String, String>>| async move {
                    assert_eq!(
                        query.get("project").map(String::as_str),
                        Some("prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                    );
                    assert_eq!(
                        query.get("workspace").map(String::as_str),
                        Some("sample-workspace")
                    );
                    Json(serde_json::json!({ "items": [{
                        "workspaceId": "ws_aaaaaaaaaaaaaaaaaaaaaaaa",
                        "projectId": "prj_aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                        "name": "production",
                        "currentReleaseId": null,
                        "createdAt": "2026-01-01T00:00:00Z",
                        "updatedAt": "2026-01-01T00:00:00Z",
                    }] }))
                }),
            )
            // No protected deployment follows the channel, so the release may go unsigned.
            .route(
                "/v1/deployments",
                get(|| async { Json(serde_json::json!({ "items": [] })) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let ctx = ExecutionMode::Platform {
            base_url,
            api_key: Some("test-key".to_string()),
            no_browser: true,
            workspace: Some("sample-workspace".to_string()),
            project: Some("sample".to_string()),
        };
        let release = |channel: &str| {
            ReleaseArgs::try_parse_from(["release", "--channel", channel]).expect("valid args")
        };

        let missing = load_release_config(&release("canary"), &ctx, false, false)
            .await
            .err()
            .expect("a missing channel is refused");
        assert!(
            missing
                .message
                .contains("`alien releases create-channel canary`"),
            "{}",
            missing.message
        );

        let existing = load_release_config(&release("production"), &ctx, false, false)
            .await
            .err()
            .expect("there is no stack to release here");
        assert!(
            existing.message.contains("Failed to load configuration"),
            "an existing channel passes the check and the flow reaches the stack: {}",
            existing.message
        );
    }

    #[test]
    fn sandbox_cache_destination_does_not_reuse_a_legacy_push() {
        let local = "/tmp/build/aws/sandbox-synthetic";
        let old = "registry.example/acme-prj_a:old";
        let new = "registry.example/sandbox-acme/acme-prj_a:new";
        let stack = Stack::new("test".to_string())
            .add(sandbox_with_image(local), ResourceLifecycle::Live)
            .build();
        let key = push_cache_key("sandbox", local, Platform::Aws).unwrap();
        let mut cache = HashMap::from([(key.clone(), old.to_string())]);
        let mut candidate = stack.clone();
        assert_eq!(
            apply_push_cache_with_destinations(
                &mut candidate,
                &cache,
                "registry.example/acme-prj_a",
                ImageDestinations {
                    sandbox: Some("registry.example/sandbox-acme/acme-prj_a"),
                    proxy_only: None,
                },
                Platform::Aws
            ),
            0
        );
        cache.insert(key, new.to_string());
        assert_eq!(
            apply_push_cache_with_destinations(
                &mut candidate,
                &cache,
                "registry.example/acme-prj_a",
                ImageDestinations {
                    sandbox: Some("registry.example/sandbox-acme/acme-prj_a"),
                    proxy_only: None,
                },
                Platform::Aws
            ),
            1
        );
    }

    /// A container pushed to the project repository before the manager kept proxy-only images
    /// apart is pushed again, so an old cached reference does not keep it in the replicated
    /// repository. Once pushed to its own repository, it is reused.
    #[test]
    fn proxy_only_destination_does_not_reuse_a_project_repository_push() {
        let local = "/tmp/build/aws/web-synthetic";
        let stack = Stack::new("test".to_string())
            .add(
                test_container("web", local.to_string()),
                ResourceLifecycle::Live,
            )
            .build();
        let destinations = ImageDestinations {
            sandbox: None,
            proxy_only: Some("registry.example/primary-artifacts-prj_a"),
        };
        let key = push_cache_key("container", local, Platform::Aws).unwrap();
        let mut cache = HashMap::from([(
            key.clone(),
            "registry.example/artifacts-prj_a:web-old".to_string(),
        )]);
        let mut candidate = stack.clone();
        assert_eq!(
            apply_push_cache_with_destinations(
                &mut candidate,
                &cache,
                "registry.example/artifacts-prj_a",
                destinations,
                Platform::Aws
            ),
            0
        );
        cache.insert(
            key,
            "registry.example/primary-artifacts-prj_a:web-new".to_string(),
        );
        assert_eq!(
            apply_push_cache_with_destinations(
                &mut candidate,
                &cache,
                "registry.example/artifacts-prj_a",
                destinations,
                Platform::Aws
            ),
            1
        );
        let web = candidate
            .resources()
            .find_map(|(_, entry)| entry.config.downcast_ref::<Container>())
            .unwrap();
        assert_eq!(
            container_image(web),
            "registry.example/primary-artifacts-prj_a:web-new"
        );
    }

    #[tokio::test]
    async fn old_standalone_manager_keeps_its_existing_sandbox_repository() {
        let server = httpmock::MockServer::start_async().await;
        let config = server
            .mock_async(|when, then| {
                when.method("GET").path("/v1/build-config");
                then.status(200)
                    .json_body(serde_json::json!({"repositoryName": "acme"}));
            })
            .await;
        let ctx = ExecutionMode::Standalone {
            server_url: server.base_url(),
            api_key: "test-token".to_string(),
        };
        let manager = ctx.resolve_manager("prj_a", "aws").await.unwrap();
        assert_eq!(
            provision_sandbox_push_repository(&manager, &Platform::Aws, "prj_a", false)
                .await
                .unwrap(),
            None
        );
        config.assert_async().await;
    }
    #[tokio::test]
    async fn dev_repository_name_does_not_select_the_hosted_endpoint() {
        let server = httpmock::MockServer::start_async().await;
        let config = server
            .mock_async(|when, then| {
                when.method("GET").path("/v1/build-config");
                then.status(200)
                    .json_body(serde_json::json!({"repositoryName": "artifacts/default"}));
            })
            .await;
        let ctx = ExecutionMode::Standalone {
            server_url: server.base_url(),
            api_key: "test-token".to_string(),
        };
        let mut manager = ctx.resolve_manager("default", "aws").await.unwrap();
        manager.repository_name = Some("artifacts/default".to_string());
        manager.auth_token = None;
        assert_eq!(
            provision_sandbox_push_repository(&manager, &Platform::Aws, "default", false)
                .await
                .unwrap(),
            None
        );
        config.assert_async().await;
    }

    /// A stack saved by an older `alien build` reaches the release without the build-time checks
    /// added since, so `--prebuilt` runs them itself.
    #[tokio::test]
    async fn prebuilt_release_runs_the_build_time_checks() {
        let mut web = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: "example.test/web:latest".to_string(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "1".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "1Gi".to_string(),
                desired: "1Gi".to_string(),
            })
            .port(8080)
            .replicas(1)
            .permissions("test".to_string())
            .build();
        web.public_endpoints.push(alien_core::PublicEndpoint {
            name: "web".to_string(),
            port: 8080,
            protocol: alien_core::ExposeProtocol::Http,
            host_label: None,
            wildcard_subdomains: false,
        });
        let mut stack = Stack::new("test-stack".to_string())
            .add(web, ResourceLifecycle::Live)
            .build();
        stack.permissions.profiles.insert(
            "test".to_string(),
            alien_core::PermissionProfile::new().global(Vec::<&str>::new()),
        );

        let error = check_prebuilt_stack(&stack, Platform::Machines)
            .await
            .expect_err("a machines stack with a public container must not be released");
        let rendered = format!("{error:?}");
        assert!(
            rendered.contains(
                "Public endpoints on container 'web' are not supported on platform 'machines'"
            ),
            "{rendered}"
        );

        let web = stack
            .resources
            .get_mut("web")
            .and_then(|entry| entry.config.downcast_mut::<Container>())
            .expect("web container");
        web.public_endpoints.clear();
        check_prebuilt_stack(&stack, Platform::Machines)
            .await
            .expect("a private container is valid on machines");
    }
}
