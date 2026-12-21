mod built_architectures;
pub(crate) mod command_output;
mod commands_receiver;
pub mod dependencies;
pub mod error;
pub mod gcp_sandbox_image;
mod image_size;
mod lambda_image;
#[cfg(test)]
mod lambda_tests;
pub mod merge;
pub mod pinned_base_images;
pub mod plan;
pub mod registry;
pub mod sandbox_bundle;
pub mod sandbox_identity;
mod sandbox_manifest;
#[cfg(test)]
mod sandbox_publish_tests;
pub mod settings;
pub mod toolchain;

use alien_core::{
    alien_event, bindings::LEGACY_REPOSITORY_PUSH_REFUSAL, release_statement::code_image,
    AlienEvent, BinaryTarget, Container, ContainerCode, Daemon, DaemonCode, Platform, Sandbox,
    SandboxCode, Stack, ToolchainConfig, Worker, WorkerCode,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_preflights::runner::PreflightRunner;
use command_output::image_build_error_with_output;
use dockdash::{Image as DockDashImage, Layer as DockDashLayer, PullPolicy};
use error::{DockdashResultExt, ErrorData, Result};
use fs2::FileExt;
use oci_client::client::{Client as OciClient, ClientConfig as OciClientConfig};
use oci_client::manifest::{
    ImageIndexEntry, OciImageIndex, Platform as OciPlatform, IMAGE_MANIFEST_LIST_MEDIA_TYPE,
    IMAGE_MANIFEST_MEDIA_TYPE, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE,
};
use oci_client::Reference;
use rand::distr::Alphanumeric;
use rand::Rng;
use settings::{BinaryTargetExt, BuildSettings, PlatformBuildSettings, PushSettings};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::fs;
use tokio::process::Command;
use tokio::time::sleep;

use tracing::{info, warn};

const BASE_IMAGE_BUILD_MAX_ATTEMPTS: usize = 3;
const IMAGE_PUSH_MAX_ATTEMPTS: usize = 3;
const ARTIFACT_CACHE_METADATA_FILE: &str = ".alien-build-cache.json";

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct ArtifactCacheMetadata {
    cache_key: String,
}

#[derive(Debug, serde::Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoMetadataPackage>,
    resolve: Option<CargoMetadataResolve>,
    workspace_root: PathBuf,
}

#[derive(Debug, serde::Deserialize)]
struct CargoMetadataPackage {
    id: String,
    manifest_path: PathBuf,
    source: Option<String>,
}

#[derive(Debug, serde::Deserialize)]
struct CargoMetadataResolve {
    root: Option<String>,
    nodes: Vec<CargoMetadataNode>,
}

#[derive(Debug, serde::Deserialize)]
struct CargoMetadataNode {
    id: String,
    dependencies: Vec<String>,
}

/// Dedupe key for identifying workloads (workers or containers) that can share
/// the same binary or image build.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DedupeKey {
    src: String,
    toolchain: ToolchainKey,
    /// The `USER` the image is built with (see [`kubernetes_image_user`]). Workloads that get
    /// different users never share an image.
    image_user: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ToolchainKey {
    Rust {
        binary_name: String,
    },
    TypeScript {
        binary_name: String,
    },
    Python {
        python_version: Option<String>,
        package: Option<String>,
        command: Vec<String>,
    },
    Docker {
        dockerfile: String,
        target: Option<String>,
        build_args: Vec<(String, String)>,
    },
}

impl DedupeKey {
    /// The key a workload builds under: workloads whose images get different users (restricted
    /// profile, explicit `runAsUser`, opt-out) never share an image.
    fn for_workload(
        src: &str,
        toolchain: &ToolchainConfig,
        settings: &BuildSettings,
        security: Option<&alien_core::ContainerSecurity>,
    ) -> Self {
        let mut key = Self::from_source_and_toolchain(src, toolchain);
        key.image_user = kubernetes_image_user(settings, security);
        key
    }

    /// Extract dedupe key from source path and toolchain config
    fn from_source_and_toolchain(src: &str, toolchain: &ToolchainConfig) -> Self {
        match toolchain {
            ToolchainConfig::Rust { binary_name } => Self {
                src: src.to_string(),
                toolchain: ToolchainKey::Rust {
                    binary_name: binary_name.clone(),
                },
                image_user: None,
            },
            ToolchainConfig::TypeScript { binary_name } => Self {
                src: src.to_string(),
                toolchain: ToolchainKey::TypeScript {
                    binary_name: binary_name.clone().unwrap_or_else(|| "default".to_string()),
                },
                image_user: None,
            },
            ToolchainConfig::Python {
                python_version,
                package,
                command,
            } => Self {
                src: src.to_string(),
                toolchain: ToolchainKey::Python {
                    python_version: python_version.clone(),
                    package: package.clone(),
                    command: command.clone(),
                },
                image_user: None,
            },
            ToolchainConfig::Docker {
                dockerfile,
                build_args,
                target,
            } => {
                let mut sorted_build_args: Vec<(String, String)> = build_args
                    .as_ref()
                    .map(|args| args.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                    .unwrap_or_default();
                sorted_build_args.sort();
                Self {
                    src: src.to_string(),
                    toolchain: ToolchainKey::Docker {
                        dockerfile: dockerfile
                            .clone()
                            .unwrap_or_else(|| "Dockerfile".to_string()),
                        target: target.clone(),
                        build_args: sorted_build_args,
                    },
                    image_user: None,
                }
            }
        }
    }
}

/// True when the caller explicitly requested only non-Linux (host-binary) targets, so a
/// container — which is always a Linux image — has nothing to build here. `None` (the
/// default, host OS) returns false, so a plain `alien build --platforms local` still builds
/// containers as a host-Linux image; only an explicit `--targets darwin-arm64` (the macOS /
/// Windows runner group of a native-runner CI build) skips them.
fn requested_host_binary_only(targets: Option<&[BinaryTarget]>) -> bool {
    targets.is_some_and(|ts| !ts.is_empty() && ts.iter().all(|t| t.oci_os() != "linux"))
}

/// Builds a given `Stack`, processing `WorkerCode::Source` into `WorkerCode::Image`,
/// building and pushing container images, generating platform-specific templates,
/// and saving the result to the output directory.
#[alien_event(AlienEvent::BuildingStack {
    stack: stack.id().to_string(),
})]
pub async fn build_stack(mut stack: Stack, settings: &BuildSettings) -> Result<Stack> {
    let build_stack_started = Instant::now();
    info!(
        "Starting stack build process for platform: {:?}...",
        settings.platform.runtime_platform()
    );

    // Release auto-builds and library callers can construct BuildSettings directly instead of
    // going through the CLI planner. Enforce the platform's architecture contract here so every
    // path fails before doing build work or writing artifacts.
    let default_targets = if settings.targets.is_none()
        && settings.platform.base_platform().is_some()
        && plan::exact_compute_architecture(&stack)?.is_none()
    {
        Some(settings.get_targets())
    } else {
        None
    };
    let targets = plan::resolve_targets_for_stack_platform(
        &stack,
        settings.platform.runtime_platform(),
        settings.targets.as_deref().or(default_targets.as_deref()),
    )?;
    let mut resolved_settings = settings.clone();
    if matches!(
        settings.platform.runtime_platform(),
        Platform::Aws | Platform::Gcp | Platform::Azure | Platform::Kubernetes | Platform::Machines
    ) {
        resolved_settings.targets = Some(targets);
    }
    let settings = &resolved_settings;

    // Run preflights (compile-time checks only)
    let preflight_runner = PreflightRunner::new();
    let preflight_started = Instant::now();
    let preflight_summary = AlienEvent::RunningPreflights {
        stack: stack.id().to_string(),
        platform: settings.platform.runtime_platform().as_str().to_string(),
        warnings: Vec::new(),
    }
    .in_scope(|handle| {
        let stack = &stack;
        let preflight_runner = &preflight_runner;
        async move {
            let summary = preflight_runner
                .run_build_time_preflights_on(
                    &stack,
                    settings.platform.runtime_platform(),
                    alien_preflights::ClusterCloud::of_target(settings.platform.base_platform()),
                )
                .await
                .context(ErrorData::StackProcessorFailed {
                    message: "Failed to run build-time preflights".to_string(),
                })?;
            if summary.warning_count > 0 {
                if let Err(error) = handle
                    .update(AlienEvent::RunningPreflights {
                        stack: stack.id().to_string(),
                        platform: settings.platform.runtime_platform().as_str().to_string(),
                        warnings: summary.get_warnings(),
                    })
                    .await
                {
                    warn!(?error, "Failed to report build-time preflight warnings");
                }
            }
            Ok::<_, alien_error::AlienError<ErrorData>>(summary)
        }
    })
    .await?;

    // Log preflight results
    if preflight_summary.warning_count > 0 {
        for warning in preflight_summary.get_warnings() {
            tracing::warn!("Preflight warning: {}", warning);
        }
    }

    info!(
        "Build-time preflights completed in {:.2}s: {} checks passed, {} warnings",
        preflight_started.elapsed().as_secs_f64(),
        preflight_summary.passed_checks,
        preflight_summary.warning_count
    );

    let base_output_dir = PathBuf::from(&settings.output_directory);
    let platform_name = settings.platform.runtime_platform().as_str();
    let output_dir = base_output_dir.join("build").join(platform_name);
    info!("Target output directory: {}", output_dir.display());

    // Keep prior hashed artifacts in place so concurrent builds/releases do not
    // invalidate each other's image directories. The latest stack.json overwrite
    // still makes the newest build authoritative.
    fs::create_dir_all(&output_dir)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "create directory".to_string(),
            file_path: output_dir.display().to_string(),
            reason: "I/O error during directory creation".to_string(),
        })?;
    info!("Ensured output directory exists: {}", output_dir.display());

    let stack_id = stack.id().to_string();

    // Only this build may say a receiver reads the capability file: drop any
    // value the stack definition carried, then set it for what is built below.
    for (_, entry) in stack.resources_mut() {
        if let Some(container) = entry.config.downcast_mut::<Container>() {
            container.commands_capability_file = false;
        } else if let Some(daemon) = entry.config.downcast_mut::<Daemon>() {
            daemon.commands_capability_file = false;
        } else if let Some(worker) = entry.config.downcast_mut::<alien_core::Worker>() {
            worker.runtime_identity_exchange = false;
        }
    }
    built_architectures::clear(&mut stack);
    let built_from_source = built_architectures::built_from_source(&stack);

    // Collect functions that need building
    let mut functions_to_build = Vec::new();
    let mut daemons_to_build: Vec<(String, Daemon, String, ToolchainConfig)> = Vec::new();
    let mut sandboxes_to_build: Vec<(String, Sandbox, String, ToolchainConfig)> = Vec::new();
    let mut sandboxes_to_inspect = Vec::new();

    for (id, resource_entry) in stack.resources() {
        if let Some(func) = resource_entry.config.downcast_ref::<alien_core::Worker>() {
            info!("Processing function: {}", func.id);
            match &func.code {
                WorkerCode::Source { src, toolchain } => {
                    info!(
                        "Worker '{}' has source code. Queued for parallel build.",
                        func.id
                    );
                    functions_to_build.push((
                        id.clone(), // Include resource ID in the tuple
                        func.clone(),
                        src.clone(),
                        toolchain.clone(),
                    ));
                }
                WorkerCode::Image { .. } => {
                    info!("Worker '{}' already has an image. Skipping.", func.id);
                }
            }
        } else if let Some(daemon) = resource_entry.config.downcast_ref::<Daemon>() {
            info!("Processing daemon: {}", daemon.id);
            match &daemon.code {
                DaemonCode::Source { src, toolchain } => {
                    info!(
                        "Daemon '{}' has source code. Queued for parallel build.",
                        daemon.id
                    );
                    daemons_to_build.push((
                        id.clone(),
                        daemon.clone(),
                        src.clone(),
                        toolchain.clone(),
                    ));
                }
                DaemonCode::Image { .. } => {
                    info!("Daemon '{}' already has an image. Skipping.", daemon.id);
                }
            }
        } else if let Some(sandbox) = resource_entry.config.downcast_ref::<Sandbox>() {
            info!("Processing sandbox: {}", sandbox.id);
            match &sandbox.code {
                SandboxCode::Source { src, toolchain } => {
                    // A sandbox base image is a root filesystem, not a compiled binary laid on one,
                    // so the other toolchains have no meaning here rather than a missing
                    // implementation.
                    if !matches!(toolchain, ToolchainConfig::Docker { .. }) {
                        return Err(AlienError::new(ErrorData::BuildConfigInvalid {
                            message: format!(
                                "Sandbox '{}' is built from source with a {} toolchain. A sandbox \
                                 base image is a root filesystem, so it is built from a \
                                 Dockerfile; give it a docker toolchain, or name a prebuilt image \
                                 in code.image.",
                                sandbox.id,
                                toolchain_name(toolchain)
                            ),
                        }));
                    }
                    info!(
                        "Sandbox '{}' has source code. Queued for parallel build.",
                        sandbox.id
                    );
                    sandboxes_to_build.push((
                        id.clone(),
                        sandbox.clone(),
                        src.clone(),
                        toolchain.clone(),
                    ));
                }
                SandboxCode::Image { .. } => {
                    sandboxes_to_inspect.push((id.clone(), sandbox.clone()));
                }
            }
        }
    }

    // Inspect before any build tasks are spawned: an invalid prebuilt image must not leave
    // other resource builds detached. New OCI bases take the same packaging path as source.
    for (resource_id, sandbox) in sandboxes_to_inspect {
        let aws_connector = alien_core::sandbox_egress::sandbox_plans_connector(&sandbox);
        let sandbox =
            prepare_prebuilt_sandbox(sandbox, settings, &output_dir, aws_connector).await?;
        if let Some((_, entry)) = stack.resources_mut().find(|(id, _)| *id == &resource_id) {
            entry.config = alien_core::Resource::new(sandbox);
        }
    }

    // Collect containers that need building or exporting. On a host-binary-only build
    // there is nothing to collect — see `requested_host_binary_only`; the containers'
    // Linux images come from the Linux runner groups and are combined by `alien build merge`.
    let mut containers_to_build = Vec::new();
    let mut containers_to_export = Vec::new();
    let skip_containers = requested_host_binary_only(settings.targets.as_deref());

    if skip_containers {
        let container_count = stack
            .resources()
            .filter(|(_, e)| e.config.downcast_ref::<Container>().is_some())
            .count();
        if container_count > 0 {
            info!(
                "Skipping {} container(s) for host-binary-only targets {:?}; their Linux images come from the Linux runner groups.",
                container_count,
                settings.get_targets()
            );
        }
    } else {
        for (id, resource_entry) in stack.resources() {
            if let Some(container) = resource_entry.config.downcast_ref::<Container>() {
                info!("Processing container: {}", container.id);
                match &container.code {
                    ContainerCode::Source { src, toolchain } => {
                        info!(
                            "Container '{}' has source code. Queued for parallel build.",
                            container.id
                        );
                        containers_to_build.push((
                            id.clone(),
                            container.clone(),
                            src.clone(),
                            toolchain.clone(),
                        ));
                    }
                    ContainerCode::Image { image } => {
                        info!(
                            "Container '{}' has image reference '{}'. Queued for pull and export.",
                            container.id, image
                        );
                        containers_to_export.push((id.clone(), container.clone(), image.clone()));
                    }
                }
            }
        }
    }

    // Build all workers in parallel with fail-fast behavior.
    // Deduplicate workers that produce the same image (same src, toolchain inputs, and image user).
    if !functions_to_build.is_empty() {
        // Get targets for this build
        let build_targets = settings.get_targets();

        let mut dedupe_groups: HashMap<DedupeKey, Vec<(String, Worker)>> = HashMap::new();
        for (resource_id, func, src, toolchain) in functions_to_build {
            let dedupe_key =
                DedupeKey::for_workload(&src, &toolchain, settings, func.security.as_ref());
            dedupe_groups
                .entry(dedupe_key)
                .or_default()
                .push((resource_id, func));
        }
        // Sort each group so the representative worker (and artifact directory prefix)
        // is deterministic across runs and across multi-runner partial builds.
        for group in dedupe_groups.values_mut() {
            group.sort_by(|(a, _), (b, _)| a.cmp(b));
        }

        let unique_builds = dedupe_groups.len();
        let total_workers = dedupe_groups.values().map(|v| v.len()).sum::<usize>();

        info!(
            "Building {} workers ({} unique builds) for {} target(s): {:?}",
            total_workers,
            unique_builds,
            build_targets.len(),
            build_targets
        );

        if unique_builds < total_workers {
            info!(
                "Deduplication: {} workers share builds, will build {} unique artifacts instead of {}",
                total_workers - unique_builds,
                unique_builds,
                total_workers
            );
        }

        // Get current event bus to propagate to spawned tasks
        let current_bus = alien_core::EventBus::current();

        // Create cancellation token for fail-fast behavior
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let build_tasks: Vec<_> = dedupe_groups
            .into_iter()
            .map(|(dedupe_key, workers_group)| {
                let (_representative_resource_id, representative_worker) =
                    workers_group.first().unwrap();
                let func_id = representative_worker.id.clone();
                let (src, toolchain) = match &representative_worker.code {
                    WorkerCode::Source { src, toolchain } => (src.clone(), toolchain.clone()),
                    _ => unreachable!("We only collected Source workers"),
                };
                let stack_id = stack_id.clone();
                let settings = settings.clone();
                let output_dir = output_dir.clone();
                let bus = current_bus.clone();
                let cancel_token = cancel_token.clone();

                tokio::spawn(async move {
                    // Clone func_id for use in error logging
                    let func_id_for_warning = func_id.clone();

                    // Define the actual work function
                    let build_work = async move {
                        let related_resources: Vec<String> =
                            workers_group.iter().map(|(_, w)| w.id.clone()).collect();

                        if workers_group.len() > 1 {
                            info!(
                                "Building shared image for {} workers: {:?}",
                                workers_group.len(),
                                related_resources
                            );
                        } else {
                            info!("Starting parallel build for resource: {}", func_id);
                        }

                        // Check if we're already cancelled
                        if cancel_token.is_cancelled() {
                            return (
                                workers_group,
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: func_id.clone(),
                                })),
                            );
                        }

                        // Build for all targets (handles both single and multiple targets)
                        let result = tokio::select! {
                            result = build_resource(
                                &src,
                                &toolchain,
                                &func_id,
                                &stack_id,
                                &settings,
                                &output_dir,
                                toolchain::WorkloadKind::Worker,
                                &related_resources,
                                dedupe_key.image_user,
                            ) => result,
                            _ = cancel_token.cancelled() => {
                                info!("Build for worker '{}' was cancelled", func_id);
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: func_id.clone()
                                }))
                            }
                        };

                        match &result {
                            Ok(image_uri) => {
                                if workers_group.len() > 1 {
                                    info!(
                                        "Successfully built shared OCI image for {} workers to: {}",
                                        workers_group.len(),
                                        image_uri
                                    );
                                } else {
                                    info!(
                                        "Successfully built OCI image for resource '{}' to: {}",
                                        func_id, image_uri
                                    );
                                }
                            }
                            Err(e) => {
                                info!("Failed to build worker '{}': {}", func_id, e);
                            }
                        }

                        (workers_group, result)
                    };

                    // CRITICAL: Run with event bus context to ensure events propagate properly
                    match bus {
                        Some(bus) => bus.run(|| build_work).await,
                        None => {
                            tracing::debug!(
                                "No event bus context available for parallel build of worker '{}'",
                                func_id_for_warning
                            );
                            build_work.await
                        }
                    }
                })
            })
            .collect();

        // Wait for first failure or all completions (fail-fast)
        let mut build_results = Vec::new(); // Stores (resource_id, updated_func)
        let mut completed_tasks = 0;

        // Use futures::future::select_all to get results as they complete
        let mut remaining_tasks = build_tasks;
        let mut first_error: Option<AlienError<ErrorData>> = None;

        while !remaining_tasks.is_empty() {
            let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
            remaining_tasks = rest;

            match result {
                Ok((workers_group, build_result)) => {
                    match build_result {
                        Ok(image_uri) => {
                            for (resource_id, func) in workers_group {
                                let mut updated_func = func;
                                if let WorkerCode::Source { toolchain, .. } = &updated_func.code {
                                    updated_func.runtime_identity_exchange =
                                        worker_runtime_exchanges_identity(toolchain, settings);
                                }
                                updated_func.code = WorkerCode::Image {
                                    image: image_uri.clone(),
                                };
                                build_results.push((resource_id, updated_func));
                            }
                            completed_tasks += 1;
                        }
                        Err(e) => {
                            // Build failed - cancel all remaining tasks and return immediately
                            if first_error.is_none() {
                                first_error = Some(e);
                                cancel_token.cancel();

                                // Cancel the remaining tasks by aborting them
                                for task in remaining_tasks {
                                    task.abort();
                                }
                                break;
                            }
                        }
                    }
                }
                Err(join_error) => {
                    // Task panicked or was aborted
                    if join_error.is_cancelled() {
                        info!("Build task was cancelled");
                    } else {
                        tracing::warn!("Build task failed: {}", join_error);
                        if first_error.is_none() {
                            first_error = Some(AlienError::new(ErrorData::BuildConfigInvalid {
                                message: format!("Build task failed: {}", join_error),
                            }));
                            cancel_token.cancel();
                        }
                    }
                }
            }
        }

        // If we had an error, return it
        if let Some(error) = first_error {
            return Err(error);
        }

        // Update the stack with the successfully built functions
        for (resource_id, updated_func) in build_results {
            if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id)
            {
                resource_entry.1.config = alien_core::Resource::new(updated_func);
            }
        }

        info!(
            "Completed parallel building of {} unique builds for {} workers",
            completed_tasks, total_workers
        );
    }

    // Build all daemons in parallel with fail-fast behavior.
    // Daemons are long-lived native subprocesses that run runtime-less under
    // direct supervision, with no runtime wrapper or transport environment.
    // Their build path mirrors workers: produce an OCI tarball per target,
    // then rewrite the resource's `code` to `DaemonCode::Image` so the local
    // platform's LocalDaemonController can hand the path to extract_daemon_image.
    if !daemons_to_build.is_empty() {
        let build_targets = settings.get_targets();

        info!(
            "Building {} daemons for {} target(s): {:?}",
            daemons_to_build.len(),
            build_targets.len(),
            build_targets
        );

        let current_bus = alien_core::EventBus::current();
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let build_tasks: Vec<_> = daemons_to_build
            .into_iter()
            .map(|(resource_id, daemon, src, toolchain)| {
                let daemon_id = daemon.id.clone();
                let stack_id = stack_id.clone();
                let settings = settings.clone();
                let output_dir = output_dir.clone();
                let bus = current_bus.clone();
                let cancel_token = cancel_token.clone();

                tokio::spawn(async move {
                    let daemon_id_for_warning = daemon_id.clone();

                    let build_work = async move {
                        info!("Starting parallel build for resource: {}", daemon_id);

                        if cancel_token.is_cancelled() {
                            return (
                                resource_id.clone(),
                                daemon,
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: daemon_id.clone(),
                                })),
                            );
                        }

                        let result = tokio::select! {
                            result = build_resource(
                                &src,
                                &toolchain,
                                &daemon_id,
                                &stack_id,
                                &settings,
                                &output_dir,
                                toolchain::WorkloadKind::Daemon,
                                &[],
                                kubernetes_image_user(&settings, daemon.security.as_ref()),
                            ) => result,
                            _ = cancel_token.cancelled() => {
                                info!("Build for daemon '{}' was cancelled", daemon_id);
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: daemon_id.clone()
                                }))
                            }
                        };

                        match &result {
                            Ok(image_uri) => {
                                info!(
                                    "Successfully built OCI image for resource '{}' to: {}",
                                    daemon_id, image_uri
                                );
                            }
                            Err(e) => {
                                info!("Failed to build daemon '{}': {}", daemon_id, e);
                            }
                        }

                        (resource_id, daemon, result)
                    };

                    match bus {
                        Some(bus) => bus.run(|| build_work).await,
                        None => {
                            tracing::debug!(
                                "No event bus context available for parallel build of daemon '{}'",
                                daemon_id_for_warning
                            );
                            build_work.await
                        }
                    }
                })
            })
            .collect();

        let mut build_results: Vec<(String, Daemon)> = Vec::new();
        let mut completed_tasks = 0;
        let mut remaining_tasks = build_tasks;
        let mut first_error: Option<AlienError<ErrorData>> = None;

        while !remaining_tasks.is_empty() {
            let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
            remaining_tasks = rest;

            match result {
                Ok((resource_id, daemon, build_result)) => match build_result {
                    Ok(image_uri) => {
                        let mut updated_daemon = daemon;
                        updated_daemon.commands_capability_file = updated_daemon.commands_enabled
                            && match &updated_daemon.code {
                                DaemonCode::Source { src, toolchain } => {
                                    commands_receiver::receiver_reads_capability_file(
                                        src,
                                        toolchain,
                                        &settings.get_targets(),
                                    )
                                    .await
                                }
                                DaemonCode::Image { .. } => false,
                            };
                        updated_daemon.code = DaemonCode::Image { image: image_uri };
                        build_results.push((resource_id, updated_daemon));
                        completed_tasks += 1;
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(e);
                            cancel_token.cancel();
                            for task in remaining_tasks {
                                task.abort();
                            }
                            break;
                        }
                    }
                },
                Err(join_error) => {
                    if join_error.is_cancelled() {
                        info!("Build task was cancelled");
                    } else {
                        tracing::warn!("Build task failed: {}", join_error);
                        if first_error.is_none() {
                            first_error = Some(AlienError::new(ErrorData::BuildConfigInvalid {
                                message: format!("Build task failed: {}", join_error),
                            }));
                            cancel_token.cancel();
                        }
                    }
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        for (resource_id, updated_daemon) in build_results {
            if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id)
            {
                resource_entry.1.config = alien_core::Resource::new(updated_daemon);
            }
        }

        info!("Completed parallel building of {} daemons", completed_tasks);
    }

    // A sandbox base image is the root filesystem a session runs in. It is built and pushed like
    // any other compute image. On AWS the bundle layers the sandbox agent on afterwards and AWS
    // builds the MicroVM from that bundle inside the customer's account.
    if !sandboxes_to_build.is_empty() {
        let sandbox_settings = sandbox_base_settings(settings);
        let build_targets = sandbox_settings.get_targets();

        info!(
            "Building {} sandbox base images for {} target(s): {:?}",
            sandboxes_to_build.len(),
            build_targets.len(),
            build_targets
        );

        let current_bus = alien_core::EventBus::current();
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let build_tasks: Vec<_> = sandboxes_to_build
            .into_iter()
            .map(|(resource_id, mut sandbox, src, toolchain)| {
                let aws_connector = alien_core::sandbox_egress::sandbox_plans_connector(&sandbox);
                let sandbox_id = sandbox.id.clone();
                let stack_id = stack_id.clone();
                let settings = sandbox_settings.clone();
                let output_dir = output_dir.clone();
                let bus = current_bus.clone();
                let cancel_token = cancel_token.clone();

                tokio::spawn(async move {
                    let sandbox_id_for_warning = sandbox_id.clone();

                    let build_work = async move {
                        info!("Starting parallel build for resource: {}", sandbox_id);

                        if cancel_token.is_cancelled() {
                            return (
                                resource_id.clone(),
                                sandbox,
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: sandbox_id.clone(),
                                })),
                            );
                        }

                        let result = tokio::select! {
                            result = build_resource(
                                &src,
                                &toolchain,
                                &sandbox_id,
                                &stack_id,
                                &settings,
                                &output_dir,
                                toolchain::WorkloadKind::SandboxBase,
                                &[],
                                None,
                            ) => result,
                            _ = cancel_token.cancelled() => {
                                info!("Build for sandbox '{}' was cancelled", sandbox_id);
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: sandbox_id.clone()
                                }))
                            }
                        };

                        let result = match result {
                            Ok(image_uri) => {
                                async {
                                    sandbox_identity::validate_declared_uid(
                                        &sandbox,
                                        Path::new(&image_uri),
                                    )
                                    .await?;
                                    sandbox.image_user = sandbox_identity::built_image_user(
                                        &sandbox,
                                        Path::new(&image_uri),
                                        &settings.get_targets(),
                                        settings.platform.runtime_platform(),
                                        aws_connector,
                                    )
                                    .await?;
                                    refuse_image_over_microvm_disk(
                                        &sandbox,
                                        Path::new(&image_uri),
                                        &settings.get_targets(),
                                        settings.platform.runtime_platform(),
                                    )
                                    .await?;
                                    Ok(image_uri)
                                }
                                .await
                            }
                            Err(error) => Err(error),
                        };

                        match &result {
                            Ok(image_uri) => {
                                info!(
                                    "Successfully built OCI image for resource '{}' to: {}",
                                    sandbox_id, image_uri
                                );
                            }
                            Err(e) => {
                                info!("Failed to build sandbox '{}': {}", sandbox_id, e);
                            }
                        }

                        (resource_id, sandbox, result)
                    };

                    match bus {
                        Some(bus) => bus.run(|| build_work).await,
                        None => {
                            tracing::debug!(
                                "No event bus context available for parallel build of sandbox '{}'",
                                sandbox_id_for_warning
                            );
                            build_work.await
                        }
                    }
                })
            })
            .collect();

        let mut build_results: Vec<(String, Sandbox)> = Vec::new();
        let mut completed_tasks = 0;
        let mut remaining_tasks = build_tasks;
        let mut first_error: Option<AlienError<ErrorData>> = None;

        while !remaining_tasks.is_empty() {
            let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
            remaining_tasks = rest;

            match result {
                Ok((resource_id, sandbox, build_result)) => match build_result {
                    Ok(image_uri) => {
                        let mut updated_sandbox = sandbox;
                        updated_sandbox.code = SandboxCode::Image {
                            image: image_uri,
                            bundled_from: None,
                        };
                        build_results.push((resource_id, updated_sandbox));
                        completed_tasks += 1;
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(e);
                            cancel_token.cancel();
                            for task in remaining_tasks {
                                task.abort();
                            }
                            break;
                        }
                    }
                },
                Err(join_error) => {
                    if join_error.is_cancelled() {
                        info!("Build task was cancelled");
                    } else {
                        tracing::warn!("Build task failed: {}", join_error);
                        if first_error.is_none() {
                            first_error = Some(AlienError::new(ErrorData::BuildConfigInvalid {
                                message: format!("Build task failed: {}", join_error),
                            }));
                            cancel_token.cancel();
                        }
                    }
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        for (resource_id, updated_sandbox) in build_results {
            if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id)
            {
                resource_entry.1.config = alien_core::Resource::new(updated_sandbox);
            }
        }

        info!(
            "Completed parallel building of {} sandbox base images",
            completed_tasks
        );
    }

    // Build all containers in parallel with fail-fast behavior
    // OPTIMIZATION: Deduplicate containers that use the same binary (same src + toolchain + binary_name)
    if !containers_to_build.is_empty() {
        // For containers, we need Linux targets even on Local platform because
        // Docker always runs Linux containers (via Linux VM on macOS/Windows).
        // Match the host architecture but always use Linux OS.
        let container_settings = if matches!(settings.platform, PlatformBuildSettings::Local { .. })
        {
            let mut s = settings.clone();
            s.targets = Some(vec![BinaryTarget::linux_container_target()]);
            s
        } else {
            settings.clone()
        };

        let build_targets = container_settings.get_targets();

        // Group containers by dedupe key (src, toolchain inputs, image user)
        let mut dedupe_groups: HashMap<DedupeKey, Vec<(String, Container)>> = HashMap::new();
        for (resource_id, container, src, toolchain) in containers_to_build {
            let dedupe_key = DedupeKey::for_workload(
                &src,
                &toolchain,
                &container_settings,
                container.security.as_ref(),
            );
            dedupe_groups
                .entry(dedupe_key)
                .or_default()
                .push((resource_id, container));
        }
        for group in dedupe_groups.values_mut() {
            group.sort_by(|(a, _), (b, _)| a.cmp(b));
        }

        let unique_builds = dedupe_groups.len();
        let total_containers = dedupe_groups.values().map(|v| v.len()).sum::<usize>();

        info!(
            "Building {} containers ({} unique binaries) for {} target(s): {:?}",
            total_containers,
            unique_builds,
            build_targets.len(),
            build_targets
        );

        if unique_builds < total_containers {
            info!(
                "Deduplication: {} containers share binaries, will build {} unique binaries instead of {}",
                total_containers - unique_builds,
                unique_builds,
                total_containers
            );
        }

        // Get current event bus to propagate to spawned tasks
        let current_bus = alien_core::EventBus::current();

        // Create cancellation token for fail-fast behavior
        let cancel_token = tokio_util::sync::CancellationToken::new();

        // Build one binary per unique dedupe key
        let build_tasks: Vec<_> = dedupe_groups
            .into_iter()
            .map(|(dedupe_key, containers_group)| {
                // Take the first container as representative for building
                let (_representative_resource_id, representative_container) =
                    containers_group.first().unwrap();
                let container_id = representative_container.id.clone();

                // Extract src and toolchain from the representative container
                let (src, toolchain) = match &representative_container.code {
                    ContainerCode::Source { src, toolchain } => (src.clone(), toolchain.clone()),
                    _ => unreachable!("We only collected Source containers"),
                };

                let stack_id = stack_id.clone();
                let settings = container_settings.clone();
                let output_dir = output_dir.clone();
                let bus = current_bus.clone();
                let cancel_token = cancel_token.clone();

                tokio::spawn(async move {
                    let container_id_for_warning = container_id.clone();

                    let build_work = async move {
                        // Build related_resources list: all container IDs in this dedup group
                        let related_resources: Vec<String> = containers_group
                            .iter()
                            .map(|(_, c)| c.id.clone())
                            .collect();

                        if containers_group.len() > 1 {
                            info!(
                                "Building shared binary for {} containers: {:?}",
                                containers_group.len(),
                                related_resources
                            );
                        } else {
                            info!("Starting parallel build for container: {}", container_id);
                        }

                        // Check if we're already cancelled
                        if cancel_token.is_cancelled() {
                            return (dedupe_key.clone(), containers_group, Err(AlienError::new(ErrorData::BuildCanceled {
                                resource_name: container_id.clone()
                            })));
                        }

                        // Build for all targets - reuse build logic since containers use same toolchains
                        let result = tokio::select! {
                            result = build_resource(
                                &src,
                                &toolchain,
                                &container_id,
                                &stack_id,
                                &settings,
                                &output_dir,
                                toolchain::WorkloadKind::Container,
                                &related_resources,
                                // The key groups only containers whose images get the same user.
                                dedupe_key.image_user,
                            ) => result,
                            _ = cancel_token.cancelled() => {
                                info!("Build for container '{}' was cancelled", container_id);
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: container_id.clone()
                                }))
                            }
                        };

                        match &result {
                            Ok(image_uri) => {
                                if containers_group.len() > 1 {
                                    info!(
                                        "Successfully built shared binary for {} containers to: {}",
                                        containers_group.len(), image_uri
                                    );
                                } else {
                                    info!(
                                        "Successfully built OCI image for container '{}' to: {}",
                                        container_id, image_uri
                                    );
                                }
                            }
                            Err(e) => {
                                info!("Failed to build container '{}': {}", container_id, e);
                            }
                        }

                        (dedupe_key, containers_group, result)
                    };

                    match bus {
                        Some(bus) => bus.run(|| build_work).await,
                        None => {
                            tracing::debug!(
                                "No event bus context available for parallel build of container '{}'",
                                container_id_for_warning
                            );
                            build_work.await
                        }
                    }
                })
            })
            .collect();

        // Wait for first failure or all completions (fail-fast)
        let mut build_results = Vec::new();
        let mut completed_tasks = 0;

        let mut remaining_tasks = build_tasks;
        let mut first_error: Option<AlienError<ErrorData>> = None;

        while !remaining_tasks.is_empty() {
            let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
            remaining_tasks = rest;

            match result {
                Ok((_dedupe_key, containers_group, build_result)) => {
                    match build_result {
                        Ok(image_uri) => {
                            // Success - update ALL containers in this group with the same image
                            // One binary serves the group, so one answer does too.
                            let reads_capability_file = match &containers_group[0].1.code {
                                ContainerCode::Source { src, toolchain } => {
                                    commands_receiver::receiver_reads_capability_file(
                                        src,
                                        toolchain,
                                        &settings.get_targets(),
                                    )
                                    .await
                                }
                                ContainerCode::Image { .. } => false,
                            };
                            for (resource_id, container) in containers_group {
                                let mut updated_container = container;
                                updated_container.commands_capability_file =
                                    updated_container.commands_enabled && reads_capability_file;
                                updated_container.code = ContainerCode::Image {
                                    image: image_uri.clone(),
                                };
                                build_results.push((resource_id, updated_container));
                            }
                            completed_tasks += 1;
                        }
                        Err(e) => {
                            // Build failed - cancel all remaining tasks
                            if first_error.is_none() {
                                first_error = Some(e);
                                cancel_token.cancel();

                                for task in remaining_tasks {
                                    task.abort();
                                }
                                break;
                            }
                        }
                    }
                }
                Err(join_error) => {
                    if join_error.is_cancelled() {
                        info!("Container build task was cancelled");
                    } else {
                        tracing::warn!("Container build task failed: {}", join_error);
                        if first_error.is_none() {
                            first_error = Some(AlienError::new(ErrorData::BuildConfigInvalid {
                                message: format!("Container build task failed: {}", join_error),
                            }));
                            cancel_token.cancel();
                        }
                    }
                }
            }
        }

        // If we had an error, return it
        if let Some(error) = first_error {
            return Err(error);
        }

        // Update the stack with the successfully built containers
        for (resource_id, updated_container) in build_results {
            if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id)
            {
                resource_entry.1.config = alien_core::Resource::new(updated_container);
            }
        }

        info!(
            "Completed parallel building of {} unique binaries for {} containers",
            completed_tasks, total_containers
        );
    }

    // Export pre-built container images (pull and convert to OCI tarballs)
    if !containers_to_export.is_empty() {
        let container_settings = if matches!(settings.platform, PlatformBuildSettings::Local { .. })
        {
            let mut s = settings.clone();
            s.targets = Some(vec![BinaryTarget::linux_container_target()]);
            s
        } else {
            settings.clone()
        };

        let build_targets = container_settings.get_targets();

        info!(
            "Exporting {} pre-built container images for {} target(s): {:?}",
            containers_to_export.len(),
            build_targets.len(),
            build_targets
        );

        let current_bus = alien_core::EventBus::current();
        let cancel_token = tokio_util::sync::CancellationToken::new();

        let export_tasks: Vec<_> = containers_to_export
            .into_iter()
            .map(|(resource_id, container, image)| {
                let container_id = container.id.clone();
                let settings = container_settings.clone();
                let output_dir = output_dir.clone();
                let bus = current_bus.clone();
                let cancel_token = cancel_token.clone();

                tokio::spawn(async move {
                    let container_id_for_warning = container_id.clone();

                    let export_work = async move {
                        info!(
                            "Starting pull and export for container '{}' image: {}",
                            container_id, image
                        );

                        if cancel_token.is_cancelled() {
                            return (
                                resource_id.clone(),
                                container,
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: container_id.clone(),
                                })),
                            );
                        }

                        let result = tokio::select! {
                            result = pull_and_export_image(
                                &image,
                                &container_id,
                                toolchain::WorkloadKind::Container,
                                &settings,
                                &output_dir,
                            ) => result,
                            _ = cancel_token.cancelled() => {
                                info!("Export for container '{}' was cancelled", container_id);
                                Err(AlienError::new(ErrorData::BuildCanceled {
                                    resource_name: container_id.clone()
                                }))
                            }
                        };

                        match &result {
                            Ok(image_uri) => {
                                info!(
                                    "Successfully exported container '{}' to: {}",
                                    container_id, image_uri
                                );
                            }
                            Err(e) => {
                                info!("Failed to export container '{}': {}", container_id, e);
                            }
                        }

                        (resource_id, container, result)
                    };

                    match bus {
                        Some(bus) => bus.run(|| export_work).await,
                        None => {
                            tracing::warn!(
                                "No event bus context available for export of container '{}'",
                                container_id_for_warning
                            );
                            export_work.await
                        }
                    }
                })
            })
            .collect();

        let mut export_results = Vec::new();
        let mut completed_tasks = 0;
        let mut remaining_tasks = export_tasks;
        let mut first_error: Option<AlienError<ErrorData>> = None;

        while !remaining_tasks.is_empty() {
            let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
            remaining_tasks = rest;

            match result {
                Ok((resource_id, container, export_result)) => match export_result {
                    Ok(image_uri) => {
                        let mut updated_container = container;
                        updated_container.code = ContainerCode::Image { image: image_uri };
                        export_results.push((resource_id, updated_container));
                        completed_tasks += 1;
                    }
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(e);
                            cancel_token.cancel();

                            for task in remaining_tasks {
                                task.abort();
                            }
                            break;
                        }
                    }
                },
                Err(join_error) => {
                    if join_error.is_cancelled() {
                        info!("Container export task was cancelled");
                    } else {
                        tracing::warn!("Container export task failed: {}", join_error);
                        if first_error.is_none() {
                            first_error = Some(AlienError::new(ErrorData::BuildConfigInvalid {
                                message: format!("Container export task failed: {}", join_error),
                            }));
                            cancel_token.cancel();
                        }
                    }
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        for (resource_id, updated_container) in export_results {
            if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id)
            {
                resource_entry.1.config = alien_core::Resource::new(updated_container);
            }
        }

        info!("Completed exporting {} container images", completed_tasks);
    }

    strip_local_daemon_only_compute_clusters(&mut stack, settings.platform.runtime_platform());

    // Kubernetes places Pods by the image's architecture, so record what was built.
    if settings.platform.runtime_platform() == alien_core::Platform::Kubernetes {
        let architectures = built_architectures::architectures_of_targets(&settings.get_targets());
        built_architectures::stamp(&mut stack, &built_from_source, &architectures);
    }

    // Save the modified stack configuration to stack.json
    let stack_json_path = output_dir.join("stack.json");
    let stack_json_content = serde_json::to_string_pretty(&stack)
        .into_alien_error()
        .context(ErrorData::JsonSerializationError {
            message: "Failed to serialize stack configuration to JSON".to_string(),
        })?;
    fs::write(&stack_json_path, stack_json_content)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "write".to_string(),
            file_path: stack_json_path.display().to_string(),
            reason: "I/O error during stack.json file write".to_string(),
        })?;
    info!(
        "Saved built stack configuration to {}",
        stack_json_path.display()
    );

    info!(
        "Stack build process completed in {:.2}s.",
        build_stack_started.elapsed().as_secs_f64()
    );
    Ok(stack)
}

fn strip_local_daemon_only_compute_clusters(stack: &mut Stack, platform: Platform) {
    if platform != Platform::Local {
        return;
    }

    let daemon_clusters: HashSet<String> = stack
        .resources()
        .filter_map(|(_, entry)| entry.config.downcast_ref::<Daemon>())
        .filter_map(|daemon| daemon.cluster.clone())
        .collect();

    if daemon_clusters.is_empty() {
        return;
    }

    let container_clusters: HashSet<String> = stack
        .resources()
        .filter_map(|(_, entry)| entry.config.downcast_ref::<Container>())
        .filter_map(|container| container.cluster.clone())
        .collect();

    let removed_clusters: HashSet<String> = stack
        .resources()
        .filter(|(id, entry)| {
            entry.config.resource_type().as_ref() == "compute-cluster"
                && daemon_clusters.contains(*id)
                && !container_clusters.contains(*id)
        })
        .map(|(id, _)| id.clone())
        .collect();

    if removed_clusters.is_empty() {
        return;
    }

    stack
        .resources
        .retain(|id, _| !removed_clusters.contains(id));

    for (_, entry) in stack.resources_mut() {
        let Some(daemon) = entry.config.downcast_mut::<Daemon>() else {
            continue;
        };
        if daemon
            .cluster
            .as_ref()
            .is_some_and(|cluster| removed_clusters.contains(cluster))
        {
            daemon.cluster = None;
        }
    }
}

/// Check local AWS Worker images before a release cache can replace their paths.
/// Remote image references supplied explicitly by the stack are left unchanged.
pub fn validate_aws_worker_artifacts(stack: &Stack) -> Result<()> {
    for target in collect_push_targets(stack)? {
        if target.resource_type == "worker" {
            lambda_image::validate(
                &target.local_image_dir.join(format!(
                    "{}.oci.tar",
                    BinaryTarget::LinuxArm64.runtime_platform_id()
                )),
                target.resource_name(),
            )?;
        }
    }
    Ok(())
}

/// A compute resource that has a locally-built image directory and needs to be pushed to a registry.
#[derive(Debug)]
struct ResourcePushTarget {
    /// Stack resource keys that should be updated with the pushed image URI.
    resource_ids: Vec<String>,
    /// Resource IDs sharing this push target. The first name is used for logging and image tagging.
    resource_names: Vec<String>,
    /// Display name for events/logging ("worker", "container", etc.)
    resource_type: &'static str,
    /// Local directory containing OCI tarballs produced by `alien build`
    local_image_dir: PathBuf,
}

impl ResourcePushTarget {
    fn resource_name(&self) -> &str {
        self.resource_names
            .first()
            .expect("push target should have at least one resource name")
    }

    fn display_resource_name(&self) -> String {
        if self.resource_names.len() > 1 {
            format!("{} (shared)", self.resource_names.join(", "))
        } else {
            self.resource_name().to_string()
        }
    }

    /// A tag no other push uses. The resource name is part of the tag, not a path segment.
    fn unique_tag(&self) -> String {
        unique_image_tag(self.resource_name())
    }

    fn push_result_updates(&self, image_uri: String) -> Vec<(String, String)> {
        self.resource_ids
            .iter()
            .map(|resource_id| (resource_id.clone(), image_uri.clone()))
            .collect()
    }
}

fn push_target_for_local_image<'a>(
    targets: &'a mut Vec<ResourcePushTarget>,
    resource_type: &'static str,
    local_image_dir: &Path,
) -> Option<&'a mut ResourcePushTarget> {
    targets.iter_mut().find(|target| {
        target.resource_type == resource_type && target.local_image_dir == local_image_dir
    })
}

fn add_push_target_resource(
    targets: &mut Vec<ResourcePushTarget>,
    resource_id: String,
    resource_name: String,
    resource_type: &'static str,
    local_image_dir: PathBuf,
) {
    if let Some(target) = push_target_for_local_image(targets, resource_type, &local_image_dir) {
        target.resource_ids.push(resource_id);
        target.resource_names.push(resource_name);
        return;
    }

    targets.push(ResourcePushTarget {
        resource_ids: vec![resource_id],
        resource_names: vec![resource_name],
        resource_type,
        local_image_dir,
    });
}

/// Scans all resources in the stack and returns those with locally-built images that need
/// pushing to a registry.
///
/// Returns an error if any compute resource still has unbuilt source code — that means
/// `alien build` was not run first.
///
/// To add a compute resource type, branch here, in [`apply_pushed_images`], and in the CLI
/// `release` push-cache sites: prebuilt rebase, cache apply, cache collect. One missing from
/// those three still pushes, but re-pushes on every release.
fn collect_push_targets(stack: &Stack) -> Result<Vec<ResourcePushTarget>> {
    let mut targets = Vec::new();

    for (resource_id, resource_entry) in stack.resources() {
        if let Some(func) = resource_entry.config.downcast_ref::<Worker>() {
            match &func.code {
                WorkerCode::Image { image } => {
                    let path = PathBuf::from(image);
                    if path.exists() && path.is_dir() {
                        info!(
                            "Worker '{}' has local image directory, queuing for push",
                            func.id
                        );
                        add_push_target_resource(
                            &mut targets,
                            resource_id.clone(),
                            func.id.clone(),
                            "worker",
                            path,
                        );
                    } else {
                        info!("Worker '{}' already has remote image: {}", func.id, image);
                    }
                }
                WorkerCode::Source { .. } => {
                    return Err(AlienError::new(ErrorData::InvalidResourceConfig {
                        resource_id: func.id.clone(),
                        reason: "Worker has source code instead of built image. Run 'alien build' first.".to_string(),
                    }));
                }
            }
        } else if let Some(container) = resource_entry.config.downcast_ref::<Container>() {
            match &container.code {
                ContainerCode::Image { image } => {
                    let path = PathBuf::from(image);
                    if path.exists() && path.is_dir() {
                        info!(
                            "Container '{}' has local image directory, queuing for push",
                            container.id
                        );
                        add_push_target_resource(
                            &mut targets,
                            resource_id.clone(),
                            container.id.clone(),
                            "container",
                            path,
                        );
                    } else {
                        info!(
                            "Container '{}' already has remote image: {}",
                            container.id, image
                        );
                    }
                }
                ContainerCode::Source { .. } => {
                    return Err(AlienError::new(ErrorData::InvalidResourceConfig {
                        resource_id: container.id.clone(),
                        reason: "Container has source code instead of built image. Run 'alien build' first.".to_string(),
                    }));
                }
            }
        } else if let Some(daemon) = resource_entry.config.downcast_ref::<Daemon>() {
            match &daemon.code {
                DaemonCode::Image { image } => {
                    let path = PathBuf::from(image);
                    if path.exists() && path.is_dir() {
                        info!(
                            "Daemon '{}' has local image directory, queuing for push",
                            daemon.id
                        );
                        add_push_target_resource(
                            &mut targets,
                            resource_id.clone(),
                            daemon.id.clone(),
                            "daemon",
                            path,
                        );
                    } else {
                        info!("Daemon '{}' already has remote image: {}", daemon.id, image);
                    }
                }
                DaemonCode::Source { .. } => {
                    return Err(AlienError::new(ErrorData::InvalidResourceConfig {
                        resource_id: daemon.id.clone(),
                        reason: "Daemon has source code instead of built image. Run 'alien build' first.".to_string(),
                    }));
                }
            }
        } else if let Some(sandbox) = resource_entry.config.downcast_ref::<Sandbox>() {
            match &sandbox.code {
                SandboxCode::Image { image, .. } => {
                    let path = PathBuf::from(image);
                    if path.exists() && path.is_dir() {
                        info!(
                            "Sandbox '{}' has local image directory, queuing for push",
                            sandbox.id
                        );
                        add_push_target_resource(
                            &mut targets,
                            resource_id.clone(),
                            sandbox.id.clone(),
                            "sandbox",
                            path,
                        );
                    } else {
                        // A bundle URI and an Azure catalog name reach this branch too: neither
                        // is a directory, and neither is Alien's to push.
                        info!(
                            "Sandbox '{}' already has remote image: {}",
                            sandbox.id, image
                        );
                    }
                }
                SandboxCode::Source { .. } => {
                    return Err(AlienError::new(ErrorData::InvalidResourceConfig {
                        resource_id: sandbox.id.clone(),
                        reason: "Sandbox has source code instead of built image. Run 'alien build' first.".to_string(),
                    }));
                }
            }
        }
    }

    Ok(targets)
}

/// Applies pushed registry URIs back to their respective resources in the stack.
///
/// To add support for a new compute resource type, add an `else if` branch here, in
/// [`collect_push_targets`], and in the three push-cache sites in the CLI's `release`.
fn apply_pushed_images(stack: &mut Stack, updates: Vec<(String, String)>) {
    for (resource_id, image_uri) in updates {
        if let Some(resource_entry) = stack.resources_mut().find(|(id, _)| *id == &resource_id) {
            if let Some(func) = resource_entry.1.config.downcast_mut::<Worker>() {
                func.code = WorkerCode::Image { image: image_uri };
            } else if let Some(container) = resource_entry.1.config.downcast_mut::<Container>() {
                container.code = ContainerCode::Image { image: image_uri };
            } else if let Some(daemon) = resource_entry.1.config.downcast_mut::<Daemon>() {
                daemon.code = DaemonCode::Image { image: image_uri };
            } else if let Some(sandbox) = resource_entry.1.config.downcast_mut::<Sandbox>() {
                sandbox.code = SandboxCode::Image {
                    image: image_uri,
                    bundled_from: None,
                };
            }
        }
    }
}

/// Push built images from local OCI tarballs to a container registry.
/// Reads a stack with local image directory references, pushes them to the registry,
/// and returns an updated stack with pushed image URLs (in memory, not saved to disk).
/// Push images to one destination, preserving the original registry API.
pub async fn push_stack(
    stack: Stack,
    platform: Platform,
    push_settings: &PushSettings,
) -> Result<Stack> {
    push_stack_to_destinations(stack, platform, push_settings, ImageDestinations::default()).await
}

/// Repositories, on the registry of the push settings, that take some resources' images instead
/// of the push settings' repository.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageDestinations<'a> {
    /// Sandbox images.
    pub sandbox: Option<&'a str>,
    /// Container and daemon images. Their runtime pulls them only through the registry they were
    /// pushed to, never natively from the cloud provider, so they can be stored where the cloud
    /// provider does not copy them to other regions.
    pub proxy_only: Option<&'a str>,
}

impl<'a> ImageDestinations<'a> {
    /// The repository a resource of `resource_type` is pushed to, `default` unless a destination
    /// above takes it.
    pub fn repository_for(&self, resource_type: &str, default: &'a str) -> &'a str {
        let destination = match resource_type {
            "sandbox" => self.sandbox,
            "container" | "daemon" => self.proxy_only,
            _ => None,
        };
        destination.unwrap_or(default)
    }
}

/// Push images, sending each resource's image to its destination in `destinations`.
#[alien_event(AlienEvent::PushingStack {
    stack: stack.id().to_string(),
    platform: platform.as_str().to_string(),
    destination: push_settings.destination_label.clone(),
})]
pub async fn push_stack_to_destinations(
    mut stack: Stack,
    platform: Platform,
    push_settings: &PushSettings,
    destinations: ImageDestinations<'_>,
) -> Result<Stack> {
    let push_started = Instant::now();
    info!(
        "Starting image push process to registry: {}",
        push_settings.repository
    );

    if platform == Platform::Aws {
        validate_aws_worker_artifacts(&stack)?;
    }
    let to_push = collect_push_targets(&stack)?;

    let resource_count = to_push
        .iter()
        .map(|target| target.resource_ids.len())
        .sum::<usize>();

    info!(
        "Pushing {} artifact(s) for {} resource(s) to registry",
        to_push.len(),
        resource_count
    );

    if to_push.is_empty() {
        info!("Image push process completed. No local images to push.");
        return Ok(stack);
    }

    // Push all resources in parallel with fail-fast behavior
    let current_bus = alien_core::EventBus::current();
    let cancel_token = tokio_util::sync::CancellationToken::new();

    let push_tasks: Vec<_> = to_push
        .into_iter()
        .map(|target| {
            let resource_name = target.resource_name().to_string();
            let resource_names = target.resource_names.clone();
            let platform = platform.clone();
            let repository = destinations
                .repository_for(target.resource_type, &push_settings.repository)
                .to_string();
            let push_opts = push_settings.options.clone();
            let bus = current_bus.clone();
            let cancel_token = cancel_token.clone();

            tokio::spawn(async move {
                let resource_name_for_warning = resource_name.clone();

                let push_work = async move {
                    let target_resource_count = target.resource_ids.len();

                    if resource_names.len() > 1 {
                        info!(
                            "Starting parallel push for shared {} artifact '{}': {:?}",
                            target.resource_type, resource_name, resource_names
                        );
                    } else {
                        info!(
                            "Starting parallel push for {} '{}'",
                            target.resource_type, resource_name
                        );
                    }

                    if cancel_token.is_cancelled() {
                        return Err(AlienError::new(ErrorData::BuildCanceled {
                            resource_name: resource_name.clone(),
                        }));
                    }

                    let artifact_push_started = Instant::now();
                    let agent_image = gcp_sandbox_image::sandbox_agent_image();
                    let tag = target.unique_tag();
                    let result = tokio::select! {
                        result = push_target(
                            &target,
                            &platform,
                            &repository,
                            &tag,
                            &push_opts,
                            &agent_image,
                        ) => result,
                        _ = cancel_token.cancelled() => {
                            info!("Push for {} '{}' was cancelled", target.resource_type, resource_name);
                            Err(AlienError::new(ErrorData::BuildCanceled {
                                resource_name: resource_name.clone(),
                            }))
                        }
                    };

                    match &result {
                        Ok(image_uri) => info!(
                            resource = resource_name.as_str(),
                            push_secs = format!("{:.2}", artifact_push_started.elapsed().as_secs_f64()).as_str(),
                            "Successfully pushed {} '{}' in {:.2}s to: {}",
                            target.resource_type,
                            resource_name,
                            artifact_push_started.elapsed().as_secs_f64(),
                            image_uri
                        ),
                        Err(e) => info!("Failed to push {} '{}': {}", target.resource_type, resource_name, e),
                    }

                    result.map(|image_uri| {
                        (
                            target_resource_count,
                            target.push_result_updates(image_uri),
                        )
                    })
                };

                match bus {
                    Some(bus) => bus.run(|| push_work).await,
                    None => {
                        tracing::warn!("No event bus context available for parallel push of '{}'", resource_name_for_warning);
                        push_work.await
                    }
                }
            })
        })
        .collect();

    // Wait for first failure or all completions (fail-fast)
    let mut push_results: Vec<(String, String)> = Vec::new();
    let mut completed_tasks = 0;
    let mut remaining_tasks = push_tasks;
    let mut first_error: Option<AlienError<ErrorData>> = None;

    while !remaining_tasks.is_empty() {
        let (result, _index, rest) = futures::future::select_all(remaining_tasks).await;
        remaining_tasks = rest;

        match result {
            Ok(push_result) => match push_result {
                Ok((target_resource_count, updates)) => {
                    push_results.extend(updates);
                    completed_tasks += 1;
                    info!(
                        "Applied pushed image to {} resource(s)",
                        target_resource_count
                    );
                }
                Err(e) => {
                    if first_error.is_none() {
                        first_error = Some(e);
                        cancel_token.cancel();
                        for task in remaining_tasks {
                            task.abort();
                        }
                        break;
                    }
                }
            },
            Err(join_error) => {
                if join_error.is_cancelled() {
                    info!("Push task was cancelled");
                } else {
                    tracing::warn!("Push task failed: {}", join_error);
                    if first_error.is_none() {
                        first_error = Some(AlienError::new(ErrorData::ImagePushFailed {
                            image: "unknown".to_string(),
                            reason: format!("Push task failed: {}", join_error),
                        }));
                        cancel_token.cancel();
                    }
                }
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }

    info!(
        "Completed parallel pushing of {} artifact(s)",
        completed_tasks
    );

    apply_pushed_images(&mut stack, push_results);

    info!(
        "Image push process completed in {:.2}s. Stack updated with {} resource image URL(s).",
        push_started.elapsed().as_secs_f64(),
        resource_count
    );

    Ok(stack)
}

/// Puts the images `released` names in another registry, under the tags or digests it names them
/// by, so the release also runs from there. `built` is the stack they were pushed from, with its
/// local images.
#[alien_event(AlienEvent::PushingStack {
    stack: built.id().to_string(),
    platform: platform.as_str().to_string(),
    destination: push_settings.destination_label.clone(),
})]
pub async fn push_released_images(
    built: &Stack,
    released: &Stack,
    platform: Platform,
    push_settings: &PushSettings,
    destinations: ImageDestinations<'_>,
) -> Result<()> {
    let options = &push_settings.options;
    let agent_image = gcp_sandbox_image::sandbox_agent_image();
    let targets = collect_push_targets(built)?;
    let pushes = targets.iter().map(|target| async {
        let released_image = released
            .resources()
            .find(|(id, _)| target.resource_ids.contains(id))
            .and_then(|(_, entry)| code_image(&entry.config))
            .unwrap_or_default();
        let repository = destinations.repository_for(target.resource_type, &push_settings.repository);
        let reference = image_tag_or_digest(released_image).ok_or_else(|| {
            AlienError::new(ErrorData::InvalidResourceConfig {
                resource_id: target.resource_name().to_string(),
                reason: format!("The released image '{released_image}' has no tag or digest"),
            })
        })?;
        let image = format!("{repository}{reference}");
        // A lookup the registry refuses means pushing again, which is correct, just slower.
        if matches!(registry::manifest_digest(&image, options).await, Ok(Some(_))) {
            return Ok(());
        }
        if let Some(tag) = reference.strip_prefix(':') {
            push_target(target, &platform, repository, tag, options, &agent_image).await?;
            return Ok(());
        }
        let tag = target.unique_tag();
        push_target(target, &platform, repository, &tag, options, &agent_image).await?;
        match registry::manifest_digest(&image, options).await? {
            Some(_) => Ok(()),
            None => Err(AlienError::new(ErrorData::ImagePushFailed {
                image,
                reason: "The pushed image has another digest than the released one".to_string(),
            })),
        }
    });
    futures::future::try_join_all(pushes).await?;
    Ok(())
}

/// The `:tag` or `@digest` an image reference ends with. A `:` before the last `/` is a registry
/// port, not a tag.
fn image_tag_or_digest(image: &str) -> Option<&str> {
    let name = image.rfind('/').map_or(0, |slash| slash + 1);
    image[name..]
        .find([':', '@'])
        .map(|separator| &image[name + separator..])
}

/// Push all OCI tarballs for a resource to the registry
#[alien_event(AlienEvent::PushingResource {
    resource_name: display_resource_name.to_string(),
    resource_type: resource_type.to_string(),
})]
async fn push_resource_images(
    display_resource_name: &str,
    resource_name: &str,
    resource_type: &str,
    images_dir: &Path,
    platform: &Platform,
    repository: &str,
    tag: &str,
    push_options: &dockdash::PushOptions,
) -> Result<String> {
    let push_resource_started = Instant::now();
    info!(
        "Pushing images for resource '{}' from {}",
        display_resource_name,
        images_dir.display()
    );

    let image_uri = format!("{repository}:{tag}");

    // Find all OCI tarball files in the directory
    let mut oci_files = Vec::new();
    let mut entries = fs::read_dir(images_dir).await.into_alien_error().context(
        ErrorData::FileOperationFailed {
            operation: "read directory".to_string(),
            file_path: images_dir.display().to_string(),
            reason: "Failed to list OCI tarballs".to_string(),
        },
    )?;

    while let Some(entry) =
        entries
            .next_entry()
            .await
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory entry".to_string(),
                file_path: images_dir.display().to_string(),
                reason: "Failed to read directory entry".to_string(),
            })?
    {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("tar")
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .map(|s| s.contains(".oci."))
                .unwrap_or(false)
        {
            oci_files.push(path);
        }
    }

    if oci_files.is_empty() {
        return Err(AlienError::new(ErrorData::InvalidResourceConfig {
            resource_id: resource_name.to_string(),
            reason: format!("No OCI tarball files found in {}", images_dir.display()),
        }));
    }

    info!(
        "Found {} OCI tarball(s) to push for resource '{}'",
        oci_files.len(),
        resource_name
    );

    // Create push options with progress callback
    let mut push_opts_with_progress = push_options.clone();

    // Add progress callback that emits alien events
    struct AlienPushProgressCallback {
        resource_name: String,
    }

    #[async_trait::async_trait]
    impl dockdash::PushProgressCallback for AlienPushProgressCallback {
        async fn on_progress(&self, progress: dockdash::PushProgressInfo) {
            // Emit PushingImage event with progress
            let _ = AlienEvent::PushingImage {
                image: self.resource_name.clone(),
                progress: Some(alien_core::PushProgress {
                    operation: progress.operation,
                    layers_uploaded: progress.layers_uploaded,
                    total_layers: progress.total_layers,
                    bytes_uploaded: progress.bytes_uploaded,
                    total_bytes: progress.total_bytes,
                }),
            }
            .emit()
            .await;
        }
    }

    push_opts_with_progress.progress_callback = Some(Box::new(AlienPushProgressCallback {
        resource_name: resource_name.to_string(),
    }));

    // Lambda Workers and MicroVM sandboxes require one ARM64 image. Local
    // Workers/Daemons execute host binaries, so they get every built target (Linux and
    // macOS) in one index; other container runtimes consume Linux multi-architecture indexes.
    let selected_tarballs = if *platform == Platform::Aws
        && matches!(resource_type, "worker" | "sandbox")
    {
        let target = BinaryTarget::LinuxArm64;
        let archive = oci_files
            .iter()
            .find(|path| oci_tarball_target(path) == Some(target))
            .ok_or_else(|| {
                AlienError::new(ErrorData::InvalidResourceConfig {
                    resource_id: resource_name.to_string(),
                    reason: format!(
                        "AWS {resource_type} resources require a Linux ARM64 OCI archive"
                    ),
                })
            })?;
        if resource_type == "worker" {
            lambda_image::validate(archive, resource_name)?;
        } else {
            lambda_image::validate_sandbox(archive, resource_name)?;
        }
        vec![(target, archive.clone())]
    } else if *platform == Platform::Local && matches!(resource_type, "worker" | "daemon") {
        // One release serves every host it was built for: push each target and let the
        // operator pick its own platform from the index.
        let archives = select_all_target_tarballs(&oci_files);
        if archives.is_empty() {
            return Err(AlienError::new(ErrorData::InvalidResourceConfig {
                resource_id: resource_name.to_string(),
                reason: format!(
                    "No OCI archive was built for local {resource_type} resource '{resource_name}'"
                ),
            }));
        }
        archives
    } else {
        select_linux_tarballs(&oci_files)
    };

    // No linux image (unusual) — push whatever tarballs are present.
    if selected_tarballs.is_empty() {
        for oci_file in &oci_files {
            let image = DockDashImage::from_tarball(oci_file).map_dockdash_err()?;
            push_image_with_retry(&image, &image_uri, &push_opts_with_progress).await?;
        }
        info!(
            "Pushed resource '{}' in {:.2}s",
            display_resource_name,
            push_resource_started.elapsed().as_secs_f64()
        );

        return Ok(image_uri);
    }

    // Single arch: push the image straight to the tag — no index needed.
    if let [(_, only)] = selected_tarballs.as_slice() {
        info!("Pushing {} to {}", only.display(), image_uri);
        let image = DockDashImage::from_tarball(only).map_dockdash_err()?;
        push_image_with_retry(&image, &image_uri, &push_opts_with_progress).await?;
        info!(
            "Pushed resource '{}' in {:.2}s",
            display_resource_name,
            push_resource_started.elapsed().as_secs_f64()
        );

        return Ok(image_uri);
    }

    // Multi-arch: push each image to a per-arch child tag, then publish a manifest list
    // (OCI image index) at the shared tag — otherwise the last single-arch push wins the tag.
    let oci_client = OciClient::new(OciClientConfig {
        protocol: push_options.protocol.clone(),
        ..Default::default()
    });
    let mut entries = Vec::new();
    for (target, oci_file) in &selected_tarballs {
        let child_uri = format!("{}-{}", image_uri, target.runtime_platform_id());
        info!("Pushing {} as {}", oci_file.display(), child_uri);
        let image = DockDashImage::from_tarball(oci_file).map_dockdash_err()?;
        push_image_with_retry(&image, &child_uri, &push_opts_with_progress).await?;

        // The index entry's digest+size must reflect the manifest the registry stored
        // (dockdash pushes a converted manifest), so read it back rather than hashing the tarball.
        let child_ref = Reference::try_from(child_uri.as_str())
            .into_alien_error()
            .context(ErrorData::InvalidResourceConfig {
                resource_id: resource_name.to_string(),
                reason: format!("Invalid image reference '{child_uri}'"),
            })?;
        let (manifest_bytes, digest) = oci_client
            .pull_manifest_raw(
                &child_ref,
                &push_options.auth,
                &[OCI_IMAGE_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE],
            )
            .await
            .into_alien_error()
            .context(ErrorData::ImagePushFailed {
                image: child_uri.clone(),
                reason: "Failed to read back the pushed manifest".to_string(),
            })?;
        let media_type = manifest_media_type(&manifest_bytes)
            .unwrap_or_else(|| OCI_IMAGE_MEDIA_TYPE.to_string());
        entries.push(image_index_entry(
            *target,
            digest,
            manifest_bytes.len() as i64,
            media_type,
        ));
    }

    let index = assemble_image_index(entries);
    let index_ref = Reference::try_from(image_uri.as_str())
        .into_alien_error()
        .context(ErrorData::InvalidResourceConfig {
            resource_id: resource_name.to_string(),
            reason: format!("Invalid image reference '{image_uri}'"),
        })?;
    let pushed_index = oci_client
        .push_manifest_list(&index_ref, &push_options.auth, index)
        .await;
    if let Err(error) = &pushed_index {
        if is_legacy_repository_refusal(error) {
            return Err(AlienError::new(ErrorData::ImagePushRepositoryRenamed {
                image: image_uri.clone(),
            }));
        }
    }
    pushed_index
        .into_alien_error()
        .context(ErrorData::ImagePushFailed {
            image: image_uri.clone(),
            reason: "Failed to push the multi-arch manifest list".to_string(),
        })?;
    info!(
        "Pushed multi-arch image {} ({} arches)",
        image_uri,
        selected_tarballs.len()
    );

    info!(
        "Pushed resource '{}' in {:.2}s",
        display_resource_name,
        push_resource_started.elapsed().as_secs_f64()
    );

    Ok(image_uri)
}

/// Pushes one target's images under `tag` and returns the reference its resources run. A sandbox
/// runs with `agent_image` layered onto the pushed base, on every cloud.
async fn push_target(
    target: &ResourcePushTarget,
    platform: &Platform,
    repository: &str,
    tag: &str,
    push_options: &dockdash::PushOptions,
    agent_image: &str,
) -> Result<String> {
    let image_uri = push_resource_images(
        &target.display_resource_name(),
        target.resource_name(),
        target.resource_type,
        &target.local_image_dir,
        platform,
        repository,
        tag,
        push_options,
    )
    .await?;
    if target.resource_type != "sandbox" {
        // Kubernetes runs workloads by digest: a tag can be repointed after the release is cut,
        // and a site mirror keeps digests, not tags. The release records the digest it pushed.
        if *platform == Platform::Kubernetes
            && matches!(target.resource_type, "container" | "daemon")
        {
            return pin_to_digest(target.resource_name(), &image_uri, push_options).await;
        }
        return Ok(image_uri);
    }
    let layered = match platform {
        Platform::Azure => SandboxAgentLayering::AZURE,
        Platform::Gcp => SandboxAgentLayering::GCP,
        Platform::Aws => SandboxAgentLayering::AWS,
        Platform::Kubernetes => SandboxAgentLayering::KUBERNETES,
        _ => return Ok(image_uri),
    };
    let agent_uri = push_sandbox_agent_image(
        target.resource_name(),
        &target.local_image_dir,
        &image_uri,
        agent_image,
        push_options,
        layered,
    )
    .await?;
    if matches!(platform, Platform::Aws | Platform::Gcp) {
        // Tags are unique per push, not per image. The deployment's bundle names the image in its
        // `FROM` and its key is the bundle's digest, so an unchanged sandbox must keep one
        // reference across releases or every release would rebuild it. On GCP the digest is what
        // the deployment copies into its own project and what a signed install accepts.
        pin_to_digest(target.resource_name(), &agent_uri, push_options).await
    } else {
        Ok(agent_uri)
    }
}

/// How the agent is layered onto a sandbox base for one cloud.
#[derive(Clone, Copy)]
struct SandboxAgentLayering {
    target: BinaryTarget,
    contract: alien_core::sandbox_image::SandboxImage,
    /// Whether the image itself turns on supervised startup of the base command. On AWS the
    /// controller turns it on at build time instead, together with the capability grant it needs.
    image_command_env: bool,
    /// Whether the image names the header the agent reads a preview caller's bearer from. Only
    /// GCP does: its edge consumes `Authorization`, and every other cloud's callers still send
    /// theirs there, so naming another header would make the agent drop it.
    caller_authorization_header: bool,
}

impl SandboxAgentLayering {
    fn for_build(self) -> gcp_sandbox_image::AgentLayering {
        gcp_sandbox_image::AgentLayering {
            arch: self.target.to_dockdash_arch(),
            contract: self.contract,
            image_command_env: self.image_command_env,
            caller_authorization_header: self.caller_authorization_header,
        }
    }

    const AZURE: Self = Self {
        target: BinaryTarget::LinuxX64,
        contract: alien_core::sandbox_image::AZURE_SANDBOX,
        image_command_env: true,
        caller_authorization_header: false,
    };
    const GCP: Self = Self {
        target: BinaryTarget::LinuxX64,
        contract: alien_core::sandbox_image::GCP_AGENT_PLATFORM,
        image_command_env: true,
        caller_authorization_header: true,
    };
    /// The image ends as the base's own user. Supervised startup of the base command
    /// (`ALIEN_SANDBOX_IMAGE_COMMAND`) is deliberately not baked in: the pod sets it, together
    /// with the root user and the bounded capability set, only for a declaration whose image
    /// user is root, so the one image serves both modes. Amd64 only: the Operator refuses an
    /// arm64 node selector for a sandbox.
    const KUBERNETES: Self = Self {
        target: BinaryTarget::LinuxX64,
        contract: alien_core::sandbox_image::KUBERNETES_SANDBOX,
        image_command_env: false,
        caller_authorization_header: false,
    };
    const AWS: Self = Self {
        target: BinaryTarget::LinuxArm64,
        contract: alien_core::sandbox_image::AWS_MICROVM,
        image_command_env: false,
        caller_authorization_header: false,
    };
}

/// `image_uri` as `repository@digest`, resolved from the registry it was pushed to.
async fn pin_to_digest(
    resource_name: &str,
    image_uri: &str,
    push_options: &dockdash::PushOptions,
) -> Result<String> {
    let reference = Reference::try_from(image_uri).into_alien_error().context(
        ErrorData::InvalidResourceConfig {
            resource_id: resource_name.to_string(),
            reason: format!("Invalid image reference '{image_uri}'"),
        },
    )?;
    let client = OciClient::new(OciClientConfig {
        protocol: push_options.protocol.clone(),
        ..Default::default()
    });
    let (_, digest) = client
        .pull_manifest_raw(
            &reference,
            &push_options.auth,
            &[
                OCI_IMAGE_MEDIA_TYPE,
                IMAGE_MANIFEST_MEDIA_TYPE,
                OCI_IMAGE_INDEX_MEDIA_TYPE,
                IMAGE_MANIFEST_LIST_MEDIA_TYPE,
            ],
        )
        .await
        .into_alien_error()
        .context(ErrorData::ImagePushFailed {
            image: image_uri.to_string(),
            reason: "Failed to resolve the pushed manifest digest".to_string(),
        })?;
    let repository = image_uri
        .rsplit_once(':')
        .map(|(repository, _)| repository)
        .unwrap_or(image_uri);
    Ok(format!("{repository}@{digest}"))
}

/// Layers the sandbox agent onto the base just pushed to `base_uri`, pushes the result
/// beside it, and returns that reference: the backend runs the image as pushed.
async fn push_sandbox_agent_image(
    resource_name: &str,
    images_dir: &Path,
    base_uri: &str,
    agent_image: &str,
    push_options: &dockdash::PushOptions,
    layering: SandboxAgentLayering,
) -> Result<String> {
    let tarball = images_dir.join(format!("{}.oci.tar", layering.target.runtime_platform_id()));
    if !tarball.is_file() {
        return Err(AlienError::new(ErrorData::InvalidResourceConfig {
            resource_id: resource_name.to_string(),
            reason: format!(
                "Agent-packaged sandboxes require a {} OCI archive",
                layering.target.runtime_platform_id()
            ),
        }));
    }
    let base = DockDashImage::from_tarball(&tarball).map_dockdash_err()?;
    // The agent comes from a public HTTPS registry even when the base goes to a plain-HTTP one.
    let protocol = match &push_options.protocol {
        dockdash::ClientProtocol::Http => {
            let base_ref = Reference::try_from(base_uri).into_alien_error().context(
                ErrorData::InvalidResourceConfig {
                    resource_id: resource_name.to_string(),
                    reason: format!("Invalid image reference '{base_uri}'"),
                },
            )?;
            dockdash::ClientProtocol::HttpsExcept(vec![base_ref.registry().to_string()])
        }
        protocol => protocol.clone(),
    };
    #[cfg(feature = "test-sandbox-agent-image")]
    let protocol = gcp_sandbox_image::with_test_agent_registry(protocol, agent_image);
    let image = gcp_sandbox_image::build_sandbox_agent_image(
        resource_name,
        base,
        base_uri,
        agent_image,
        protocol,
        push_options.auth.clone(),
        // The default cache, which every other dockdash build here uses by not naming one.
        dockdash::BlobCache::new().map_dockdash_err()?,
        layering.for_build(),
    )
    .await?
    .image;
    let image_uri = format!("{base_uri}-agent");
    push_image_with_retry(&image, &image_uri, push_options).await?;
    Ok(image_uri)
}

/// Pair each linux OCI tarball with its target, sorted for deterministic ordering.
/// darwin/windows tarballs are excluded — they are host binaries, not container images.
fn select_linux_tarballs(oci_files: &[PathBuf]) -> Vec<(BinaryTarget, PathBuf)> {
    let mut out: Vec<(BinaryTarget, PathBuf)> = oci_files
        .iter()
        .filter_map(|path| oci_tarball_target(path).map(|target| (target, path.clone())))
        .filter(|(target, _)| target.oci_os() == "linux")
        .collect();
    out.sort_by_key(|(target, _)| target.runtime_platform_id());
    out
}

/// Every built target's tarball (any OS), sorted for deterministic ordering. A Local
/// Worker or Daemon runs a host binary, so each host the release was built for gets
/// its own entry in the pushed index.
fn select_all_target_tarballs(oci_files: &[PathBuf]) -> Vec<(BinaryTarget, PathBuf)> {
    let mut out: Vec<(BinaryTarget, PathBuf)> = oci_files
        .iter()
        .filter_map(|path| oci_tarball_target(path).map(|target| (target, path.clone())))
        .collect();
    out.sort_by_key(|(target, _)| target.runtime_platform_id());
    out
}

/// `<runtime_platform_id>.oci.tar` → its `BinaryTarget`.
fn oci_tarball_target(path: &Path) -> Option<BinaryTarget> {
    let name = path.file_name()?.to_str()?;
    BinaryTarget::from_runtime_platform_id(name.strip_suffix(".oci.tar")?)
}

/// One OCI image index entry for a built target.
fn image_index_entry(
    target: BinaryTarget,
    digest: String,
    size: i64,
    media_type: String,
) -> ImageIndexEntry {
    ImageIndexEntry {
        media_type,
        digest,
        size,
        platform: Some(OciPlatform {
            architecture: target.oci_arch().to_string(),
            os: target.oci_os().to_string(),
            os_version: None,
            os_features: None,
            variant: None,
            features: None,
        }),
        annotations: None,
    }
}

/// Wrap per-arch manifest entries in an OCI image index (manifest list).
fn assemble_image_index(manifests: Vec<ImageIndexEntry>) -> OciImageIndex {
    OciImageIndex {
        schema_version: 2,
        media_type: Some(OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
        manifests,
        artifact_type: None,
        annotations: None,
    }
}

/// Read the `mediaType` field from a raw manifest, if present.
fn manifest_media_type(bytes: &[u8]) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()?
        .get("mediaType")?
        .as_str()
        .map(|s| s.to_string())
}

fn unique_image_tag(resource_name: &str) -> String {
    format!("{resource_name}-{}", generate_unique_tag())
}

fn generate_unique_tag() -> String {
    rand::rng()
        .sample_iter(&Alphanumeric)
        .take(8)
        .map(char::from)
        .collect::<String>()
        .to_lowercase()
}

fn temp_artifact_dir(build_output_dir: &Path, resource_name: &str) -> PathBuf {
    build_output_dir.join(format!(".{}-tmp-{}", resource_name, generate_unique_tag()))
}

async fn finalize_artifact_dir(
    temp_dir: &Path,
    final_dir: &Path,
    artifact_kind: &str,
) -> Result<String> {
    match fs::rename(temp_dir, final_dir).await {
        Ok(()) => Ok(final_dir.to_string_lossy().into_owned()),
        Err(_rename_error) if final_dir.exists() => {
            let _ = fs::remove_dir_all(temp_dir).await;
            info!(
                "Reusing existing {} artifacts at {}",
                artifact_kind,
                final_dir.display()
            );
            Ok(final_dir.to_string_lossy().into_owned())
        }
        Err(rename_error) => {
            Err(rename_error)
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "rename directory".to_string(),
                    file_path: temp_dir.display().to_string(),
                    reason: format!(
                        "Failed to rename {} directory to {}",
                        artifact_kind,
                        final_dir.display()
                    ),
                })
        }
    }
}

/// Build a resource (worker, container, or dependency) for one or more OS/architecture targets
///
/// Always saves OCI tarballs to a consistent directory structure:
/// `build_output_dir/resource_name/{target}.oci.tar`
#[alien_event(AlienEvent::BuildingResource {
    resource_name: resource_name.to_string(),
    resource_type: workload.as_str().to_string(),
    related_resources: related_resources.to_vec(),
})]
async fn build_resource(
    src: &str,
    toolchain_config: &alien_core::ToolchainConfig,
    resource_name: &str,
    stack_id: &str,
    settings: &BuildSettings,
    build_output_dir: &Path,
    workload: toolchain::WorkloadKind,
    related_resources: &[String],
    image_user: Option<&'static str>,
) -> Result<String> {
    let resource_started = Instant::now();
    // Get target list from settings (uses platform defaults if not specified)
    let targets = settings.get_targets();

    info!(
        "Building resource '{}' for {} target(s): {:?}",
        resource_name,
        targets.len(),
        targets
    );

    // Validate the source directory before the artifact-cache hash walks it,
    // so a missing or invalid project fails with a clear config error instead
    // of an I/O error from the hasher.
    if !Path::new(src).is_dir() {
        return Err(AlienError::new(ErrorData::InvalidResourceConfig {
            resource_id: resource_name.to_string(),
            reason: format!("Source directory '{}' not found", src),
        }));
    }
    toolchain::create_toolchain(toolchain_config).validate_source(Path::new(src), resource_name)?;

    let cache_key_started = Instant::now();
    let artifact_cache_key = with_image_user(
        compute_source_artifact_cache_key(src, toolchain_config, settings, &targets, workload)
            .await?,
        image_user,
    );
    let cache_key_secs = cache_key_started.elapsed().as_secs_f64();

    let platform_name = settings.platform.runtime_platform().as_str();
    let lookup_started = Instant::now();
    let cached_dir = if settings.rebuild {
        None
    } else {
        find_cached_artifact_dir(
            build_output_dir,
            resource_name,
            &targets,
            &artifact_cache_key,
        )
        .await?
    };
    let lookup_secs = lookup_started.elapsed().as_secs_f64();

    if let Some(cached_dir) = cached_dir {
        info!(
            resource = resource_name,
            platform = platform_name,
            artifact_cache = "HIT",
            cache_key = &artifact_cache_key[..12],
            key_secs = format!("{cache_key_secs:.2}").as_str(),
            lookup_secs = format!("{lookup_secs:.2}").as_str(),
            "Artifact cache HIT for resource '{}' on platform '{}': reusing {} (skipping {} target build(s))",
            resource_name,
            platform_name,
            cached_dir.display(),
            targets.len()
        );
        return Ok(cached_dir.to_string_lossy().into_owned());
    }

    info!(
        resource = resource_name,
        platform = platform_name,
        artifact_cache = "MISS",
        cache_key = &artifact_cache_key[..12],
        key_secs = format!("{cache_key_secs:.2}").as_str(),
        lookup_secs = format!("{lookup_secs:.2}").as_str(),
        "Artifact cache MISS for resource '{}' on platform '{}': building {} target(s): {:?}",
        resource_name,
        platform_name,
        targets.len(),
        targets
    );

    // Build into a unique staging directory so concurrent builds do not race on
    // the same path before the hashed output is finalized.
    let resource_dir = temp_artifact_dir(build_output_dir, resource_name);
    fs::create_dir_all(&resource_dir)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "create directory".to_string(),
            file_path: resource_dir.display().to_string(),
            reason: "Failed to create function directory for build".to_string(),
        })?;

    // Build for each target in parallel
    // Spawn tasks for each target to build concurrently
    let build_tasks: Vec<_> = targets
        .iter()
        .map(|target| {
            let src = src.to_string();
            let toolchain_config = toolchain_config.clone();
            let resource_name = resource_name.to_string();
            let stack_id = stack_id.to_string();
            let settings = settings.clone();
            let target = *target;
            let resource_dir = resource_dir.clone();

            tokio::spawn(async move {
                info!("Building for target: {:?}", target);
                let target_started = Instant::now();

                // Create target-specific output path
                // Always use target ID in filename for consistency
                let target_filename = format!("{}.oci.tar", target.runtime_platform_id());
                let target_output_path = resource_dir.join(&target_filename);

                // Build with toolchain for this specific target
                let result = build_target_to_file(
                    &src,
                    &toolchain_config,
                    &resource_name,
                    &stack_id,
                    &settings,
                    &target,
                    &target_output_path,
                    workload,
                    image_user,
                )
                .await?;

                info!(
                    resource = resource_name.as_str(),
                    platform = settings.platform.runtime_platform().as_str(),
                    target = target.runtime_platform_id(),
                    target_secs = format!("{:.2}", target_started.elapsed().as_secs_f64()).as_str(),
                    "Successfully built target {} for resource '{}' in {:.2}s at: {}",
                    target.runtime_platform_id(),
                    resource_name,
                    target_started.elapsed().as_secs_f64(),
                    target_output_path.display()
                );

                Ok((target, result))
            })
        })
        .collect();

    // Wait for all builds to complete and collect results
    let mut build_results = Vec::new();
    for task in build_tasks {
        let result = task.await.map_err(|e| {
            AlienError::new(ErrorData::ImageBuildFailed {
                resource_name: resource_name.to_string(),
                reason: format!("Build task panicked or was cancelled: {}", e),
                build_output: None,
            })
        })??;
        build_results.push(result);
    }

    // Compute content hash of all built tarballs
    // This ensures the executor detects code changes between builds
    let content_hash = artifact_hash(
        compute_function_content_hash(&resource_dir).await?,
        layered_sandbox_agent(settings, workload).as_deref(),
    );
    let short_hash = &content_hash[..8];

    // Rename directory to include content hash
    let hashed_dir_name = format!("{}-{}", resource_name, short_hash);
    let final_output_dir = build_output_dir.join(&hashed_dir_name);

    let finalized_dir = finalize_artifact_dir(&resource_dir, &final_output_dir, "build").await?;
    // The key was taken before the build read the tree. If the tree changed since, the artifact
    // is not the build of either version, so it stays out of the cache.
    // A re-key that fails (a file removed since the build) leaves the artifact uncached too.
    match compute_source_artifact_cache_key(src, toolchain_config, settings, &targets, workload)
        .await
        .map(|key| with_image_user(key, image_user))
    {
        Ok(key_after_build) if key_after_build == artifact_cache_key => {
            write_artifact_cache_metadata(&PathBuf::from(&finalized_dir), &artifact_cache_key)
                .await?;
        }
        Ok(_) => warn!(
            resource = resource_name,
            "Source changed during the build; the artifact is not cached"
        ),
        Err(error) => warn!(
            resource = resource_name,
            error = %error,
            "Could not re-key the source after the build; the artifact is not cached"
        ),
    }

    // Return the directory path containing all OCI tarballs (with content hash)
    info!(
        "Completed build for resource '{}' in {:.2}s. Images directory: {} (hash: {})",
        resource_name,
        resource_started.elapsed().as_secs_f64(),
        final_output_dir.display(),
        short_hash
    );
    Ok(finalized_dir)
}

/// Inspect an OCI reference before planning and route it through normal image publication.
/// Released AWS bundles keep their existing package contract; new bases are OCI images.
async fn prepare_prebuilt_sandbox(
    mut sandbox: Sandbox,
    settings: &BuildSettings,
    output_dir: &Path,
    aws_connector: bool,
) -> Result<Sandbox> {
    let SandboxCode::Image { image, .. } = &sandbox.code else {
        return Ok(sandbox);
    };
    let platform = settings.platform.runtime_platform();
    if platform == Platform::Aws && image.starts_with("s3://") {
        return Ok(sandbox);
    }
    if platform == Platform::Azure
        && !Path::new(image).is_dir()
        && matches!(
            sandbox
                .azure_image()
                .context(ErrorData::BuildConfigInvalid {
                    message: format!("Cannot inspect sandbox '{}' image", sandbox.id),
                })?,
            alien_core::AzureSandboxImage::Catalog(_)
        )
    {
        return Ok(sandbox);
    }
    let settings = sandbox_base_settings(settings);
    let directory = if Path::new(image).is_dir() {
        image.clone()
    } else {
        pull_and_export_image(
            image,
            &sandbox.id,
            toolchain::WorkloadKind::SandboxBase,
            &settings,
            output_dir,
        )
        .await?
    };
    let targets = settings.get_targets();
    sandbox_identity::validate_declared_uid(&sandbox, Path::new(&directory)).await?;
    sandbox.image_user = sandbox_identity::built_image_user(
        &sandbox,
        Path::new(&directory),
        &targets,
        platform,
        aws_connector,
    )
    .await?;
    refuse_image_over_microvm_disk(&sandbox, Path::new(&directory), &targets, platform).await?;
    // A local sandbox keeps its build directory: the local sandbox manager loads the archive
    // into the daemon the way it does for a local Container, and creates sessions from the id
    // the daemon reports, so no id has to be predicted here.
    // Absolute, so a relative output directory (`out`) is not read as a registry name later.
    let image = if platform == Platform::Local {
        std::path::absolute(&directory)
            .map_err(|error| {
                AlienError::new(ErrorData::BuildConfigInvalid {
                    message: format!(
                        "Cannot resolve sandbox '{}' image directory '{directory}': {error}",
                        sandbox.id
                    ),
                })
            })?
            .to_string_lossy()
            .into_owned()
    } else {
        directory
    };
    sandbox.code = SandboxCode::Image {
        image,
        bundled_from: None,
    };
    Ok(sandbox)
}

/// The settings a sandbox base is built with. The base boots on the cloud's sandbox runtime (an
/// arm64 MicroVM on AWS, an amd64 disk image on Azure and GCP), not on the compute the stack's
/// other targets were chosen for.
fn sandbox_base_settings(settings: &BuildSettings) -> BuildSettings {
    let mut sandbox_settings = settings.clone();
    if matches!(
        settings.platform.runtime_platform(),
        Platform::Aws | Platform::Azure | Platform::Gcp
    ) {
        sandbox_settings.targets = Some(BinaryTarget::defaults_for_platform(
            settings.platform.runtime_platform(),
        ));
    }
    // Kubernetes layers the agent onto the amd64 image, the one the layering reads. Its default
    // target is not amd64, so it is named: an arm64 base would not take the amd64 agent.
    if settings.platform.runtime_platform() == Platform::Kubernetes {
        sandbox_settings.targets = Some(vec![BinaryTarget::LinuxX64]);
    }
    sandbox_settings
}

/// The agent and backend contract `alien release` layers onto an Azure or GCP base. Both enter the artifact
/// cache key and the artifact's directory name, which the release push cache keys on, so a new
/// agent reaches a sandbox whose source did not change.
fn layered_sandbox_agent(
    settings: &BuildSettings,
    workload: toolchain::WorkloadKind,
) -> Option<String> {
    (workload == toolchain::WorkloadKind::SandboxBase)
        .then(|| sandbox_agent_layered_on(settings.platform.runtime_platform()))
        .flatten()
}

/// Cache identity of the layered agent and backend contract. Azure and GCP use the same
/// binary with different authorization/port settings, so they must never share a pushed artifact.
fn sandbox_agent_layered_on(platform: Platform) -> Option<String> {
    matches!(
        platform,
        Platform::Gcp | Platform::Azure | Platform::Aws | Platform::Kubernetes
    )
    .then(|| format!("{platform}:{}", gcp_sandbox_image::sandbox_agent_image()))
}

/// The hash of a sandbox image built for `platform` from inputs that hash to `content_hash`. On
/// Azure and GCP it also covers the agent and backend contract, so the same inputs under a new
/// agent hash differently.
pub fn sandbox_image_hash(content_hash: String, platform: Platform) -> String {
    artifact_hash(content_hash, sandbox_agent_layered_on(platform).as_deref())
}

/// The hash an artifact directory is named by: its tarballs' content hash, and the layered agent
/// and backend contract for Azure/GCP (see [`layered_sandbox_agent`]).
fn artifact_hash(content_hash: String, layered_agent: Option<&str>) -> String {
    match layered_agent {
        Some(agent) => format!("{:x}", Sha256::digest(format!("{content_hash}\0{agent}"))),
        None => content_hash,
    }
}

async fn compute_source_artifact_cache_key(
    src: &str,
    toolchain_config: &alien_core::ToolchainConfig,
    settings: &BuildSettings,
    targets: &[BinaryTarget],
    workload: toolchain::WorkloadKind,
) -> Result<String> {
    let mut hasher = Sha256::new();
    hasher.update(b"alien-build-artifact-cache-v3");
    if source_layer_compression(settings, workload) == dockdash::LayerCompression::Gzip {
        hasher.update(b"\0layer-compression:gzip-v1\0");
    }
    hasher.update(src.as_bytes());
    let mut config = serde_json::to_value(toolchain_config)
        .into_alien_error()
        .context(ErrorData::JsonSerializationError {
            message: "Failed to serialize toolchain config for build cache key".to_string(),
        })?;
    config.sort_all_objects();
    hasher.update(serde_json::to_vec(&config).into_alien_error().context(
        ErrorData::JsonSerializationError {
            message: "Failed to serialize toolchain config for build cache key".to_string(),
        },
    )?);
    if matches!(
        toolchain_config,
        ToolchainConfig::Docker { .. } | ToolchainConfig::Python { .. }
    ) {
        // Invalidate archives exported before timestamp normalization, and
        // account for Buildx's inherited source timestamp when it is supplied.
        hasher.update(b"\0reproducible-oci-export-v1\0");
        if let Some(epoch) = std::env::var_os("SOURCE_DATE_EPOCH") {
            hasher.update(epoch.as_encoded_bytes());
        }
    }
    // Source artifact bytes are platform-independent for equivalent target sets.
    // The actual differences are target triples, debug/release mode, workload
    // kind (which decides the image shape: runtime for Workers, direct
    // entrypoint for Containers/Daemons), base image, and whether the built
    // binary runs as a host process. This lets e.g. GCP and Azure reuse the
    // same linux-x64 artifacts.
    let host_process = workload != toolchain::WorkloadKind::Container
        && settings.platform.runtime_platform() == Platform::Local;
    hasher.update(host_process.to_string().as_bytes());
    hasher.update(settings.debug_mode.to_string().as_bytes());
    hasher.update(workload.as_str().as_bytes());
    for base_image in
        effective_source_base_images(toolchain_config, settings, workload, host_process)
    {
        hasher.update(b"\0base-image\0");
        hasher.update(base_image.as_bytes());
    }
    for target in targets {
        hasher.update(target.runtime_platform_id().as_bytes());
    }

    hash_build_input_source(src, toolchain_config, targets, &mut hasher).await?;

    Ok(format!("{:x}", hasher.finalize()))
}

async fn hash_build_input_source(
    src: &str,
    toolchain_config: &alien_core::ToolchainConfig,
    targets: &[BinaryTarget],
    hasher: &mut Sha256,
) -> Result<()> {
    match toolchain_config {
        ToolchainConfig::Rust { .. } => hash_rust_build_input_graph(Path::new(src), hasher).await,
        ToolchainConfig::TypeScript { .. } => {
            hash_source_directory(Path::new(src), hasher).await?;
            hash_typescript_dependency_inputs(Path::new(src), targets, hasher).await
        }
        ToolchainConfig::Python { .. } => {
            hash_source_directory(Path::new(src), hasher).await?;
            hasher.update(toolchain::python::build_recipe_cache_key());
            if let Some(wheel) = toolchain::python::sdk_wheel_path()? {
                let bytes = fs::read(&wheel).await.into_alien_error().context(
                    ErrorData::FileOperationFailed {
                        operation: "read file".to_string(),
                        file_path: wheel.display().to_string(),
                        reason: "Failed to read Python SDK wheel for build cache key".to_string(),
                    },
                )?;
                hasher.update(b"python-sdk-wheel");
                hasher.update(bytes);
            }
            Ok(())
        }
        ToolchainConfig::Docker { dockerfile, .. } => {
            hash_source_directory(Path::new(src), hasher).await?;
            // The Dockerfile can sit outside `src` or under a skipped directory, where the
            // directory walk does not see it. A missing one is left to the build to report.
            let dockerfile = Path::new(src).join(dockerfile.as_deref().unwrap_or("Dockerfile"));
            match fs::read(&dockerfile).await {
                Ok(bytes) => {
                    hasher.update(b"dockerfile");
                    hasher.update(bytes);
                    Ok(())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => {
                    Err(error)
                        .into_alien_error()
                        .context(ErrorData::FileOperationFailed {
                            operation: "read file".to_string(),
                            file_path: dockerfile.display().to_string(),
                            reason: "Failed to read the Dockerfile for build cache key".to_string(),
                        })
                }
            }
        }
    }
}

/// Hash the build inputs a TypeScript app pulls in from OUTSIDE its source
/// directory, which `hash_source_directory` cannot see (`node_modules` is
/// excluded from the source walk):
///
/// - the `dist/` content of every `@alienplatform/*` package the app has
///   installed, resolved through its symlink to the real location — a
///   `workspace:`/`file:` dependency changes content without changing any
///   version number, and the compiled binary bundles that content;
/// - the workspace dev addon files for the requested targets — the compiled
///   binary embeds the addon, so a rebuilt addon must invalidate the cached
///   artifact.
///
/// Registry-installed dependencies are content-addressed by the lockfile,
/// which lives in the source directory and is already hashed.
async fn hash_typescript_dependency_inputs(
    src_dir: &Path,
    targets: &[BinaryTarget],
    hasher: &mut Sha256,
) -> Result<()> {
    for package_dir in discover_local_typescript_dependencies(src_dir).await? {
        hasher.update(b"local-typescript-package");
        hasher.update(package_dir.to_string_lossy().as_bytes());
        hash_source_directory(&package_dir, hasher).await?;
    }

    let scope_dir = src_dir.join("node_modules").join("@alienplatform");
    let Ok(entries) = std::fs::read_dir(&scope_dir) else {
        // No workspace packages installed — nothing extra to hash.
        return Ok(());
    };

    let mut packages: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    packages.sort();

    let mut bindings_realpath: Option<PathBuf> = None;
    for package_dir in packages {
        let Ok(realpath) = package_dir.canonicalize() else {
            continue;
        };
        if package_dir.file_name().is_some_and(|n| n == "bindings") {
            bindings_realpath = Some(realpath.clone());
        }
        hasher.update(b"alienplatform-package");
        hasher.update(package_dir.to_string_lossy().as_bytes());
        let dist = realpath.join("dist");
        if dist.is_dir() {
            hash_source_directory(&dist, hasher).await?;
        }

        if package_dir.file_name().is_some_and(|n| n == "sdk") {
            let transitive_bindings = realpath
                .join("node_modules")
                .join("@alienplatform")
                .join("bindings");
            if let Ok(transitive_realpath) = transitive_bindings.canonicalize() {
                hasher.update(b"alienplatform-transitive-bindings");
                hasher.update(transitive_bindings.to_string_lossy().as_bytes());
                let transitive_dist = transitive_realpath.join("dist");
                if transitive_dist.is_dir() {
                    hash_source_directory(&transitive_dist, hasher).await?;
                }
                bindings_realpath = Some(transitive_realpath);
            }
        }
    }

    // Workspace dev addons for the requested targets, anchored on the real
    // bindings package location (mirrors the staging lookup's anchor).
    if let Some(bindings) = bindings_realpath {
        for addon in toolchain::native_addon::workspace_addon_inputs(&bindings, targets) {
            hasher.update(b"native-addon");
            hasher.update(addon.to_string_lossy().as_bytes());
            let bytes = fs::read(&addon).await.into_alien_error().context(
                ErrorData::FileOperationFailed {
                    operation: "read file".to_string(),
                    file_path: addon.display().to_string(),
                    reason: "Failed to read native addon for build cache key".to_string(),
                },
            )?;
            hasher.update(&bytes);
        }
    }

    Ok(())
}

async fn discover_local_typescript_dependencies(src_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut discovered = HashSet::new();
    let mut pending = vec![src_dir.to_path_buf()];

    while let Some(package_dir) = pending.pop() {
        let manifest_path = package_dir.join("package.json");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest_bytes = fs::read(&manifest_path).await.into_alien_error().context(
            ErrorData::FileOperationFailed {
                operation: "read file".to_string(),
                file_path: manifest_path.display().to_string(),
                reason: "Failed to read package.json for build cache key".to_string(),
            },
        )?;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)
            .into_alien_error()
            .context(ErrorData::JsonSerializationError {
                message: format!(
                    "Failed to parse {} for build cache key",
                    manifest_path.display()
                ),
            })?;

        for dependency_group in [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ] {
            let Some(dependencies) = manifest
                .get(dependency_group)
                .and_then(serde_json::Value::as_object)
            else {
                continue;
            };

            for (name, spec) in dependencies {
                let Some(spec) = spec.as_str() else {
                    continue;
                };
                let dependency_path = if let Some(relative_path) = spec
                    .strip_prefix("link:")
                    .or_else(|| spec.strip_prefix("file:"))
                {
                    package_dir.join(relative_path)
                } else if spec.starts_with("workspace:") {
                    package_dir.join("node_modules").join(name)
                } else {
                    continue;
                };

                let Ok(real_path) = dependency_path.canonicalize() else {
                    // Dependency installation reports the actionable error later.
                    // A missing optional or peer workspace package should not make
                    // cache-key generation fail by itself.
                    continue;
                };
                if discovered.insert(real_path.clone()) {
                    pending.push(real_path);
                }
            }
        }
    }

    let mut packages: Vec<_> = discovered.into_iter().collect();
    packages.sort();
    Ok(packages)
}

async fn hash_rust_build_input_graph(src_dir: &Path, hasher: &mut Sha256) -> Result<()> {
    let metadata = read_cargo_metadata(src_dir).await?;
    hasher.update(b"rust-cargo-metadata-v1");

    let lockfile = metadata.workspace_root.join("Cargo.lock");
    if lockfile.is_file() {
        hasher.update(b"cargo-lock");
        let lockfile_bytes = fs::read(&lockfile).await.into_alien_error().context(
            ErrorData::FileOperationFailed {
                operation: "read file".to_string(),
                file_path: lockfile.display().to_string(),
                reason: "Failed to read Cargo.lock for build cache key".to_string(),
            },
        )?;
        hasher.update(lockfile_bytes);
    }

    // Workspace-level toolchain configuration changes the produced binary even
    // when no package source changes: rust-toolchain pins the compiler,
    // .cargo/config.toml can change rustflags, linker, or profile settings.
    // These live at the workspace root, outside the per-package directories
    // hashed below, so hash them explicitly. Absent files contribute nothing,
    // which keeps existing cache keys stable for projects without them.
    for toolchain_file in [
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        ".cargo/config",
    ] {
        let path = metadata.workspace_root.join(toolchain_file);
        if path.is_file() {
            let contents = fs::read(&path).await.into_alien_error().context(
                ErrorData::FileOperationFailed {
                    operation: "read file".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to read toolchain config file for build cache key".to_string(),
                },
            )?;
            hasher.update(b"toolchain-config-file");
            hasher.update(toolchain_file.as_bytes());
            hasher.update(contents);
        }
    }

    let local_package_ids = local_cargo_package_ids(&metadata);
    let mut local_packages: Vec<_> = metadata
        .packages
        .iter()
        .filter(|package| local_package_ids.contains(&package.id))
        .collect();
    local_packages.sort_by(|left, right| left.id.cmp(&right.id));

    for package in local_packages {
        hasher.update(b"local-package");
        hasher.update(package.id.as_bytes());
        hasher.update(package.manifest_path.to_string_lossy().as_bytes());
        let package_dir = package.manifest_path.parent().ok_or_else(|| {
            AlienError::new(ErrorData::BuildConfigInvalid {
                message: format!(
                    "Cargo metadata package '{}' has manifest path without parent: {}",
                    package.id,
                    package.manifest_path.display()
                ),
            })
        })?;
        hash_source_directory(package_dir, hasher).await?;
    }

    Ok(())
}

async fn read_cargo_metadata(src_dir: &Path) -> Result<CargoMetadata> {
    let manifest_path = src_dir.join("Cargo.toml");
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(&manifest_path)
        .output()
        .await
        .into_alien_error()
        .context(ErrorData::ImageBuildFailed {
            resource_name: src_dir.display().to_string(),
            reason: "Failed to execute cargo metadata for build cache key".to_string(),
            build_output: None,
        })?;

    if !output.status.success() {
        let mut build_output = String::new();
        build_output.push_str(&String::from_utf8_lossy(&output.stdout));
        build_output.push_str(&String::from_utf8_lossy(&output.stderr));
        return Err(AlienError::new(ErrorData::ImageBuildFailed {
            resource_name: src_dir.display().to_string(),
            reason: "cargo metadata failed while computing build cache key".to_string(),
            build_output: Some(build_output),
        }));
    }

    serde_json::from_slice(&output.stdout)
        .into_alien_error()
        .context(ErrorData::JsonSerializationError {
            message: "Failed to parse cargo metadata JSON for build cache key".to_string(),
        })
}

fn local_cargo_package_ids(metadata: &CargoMetadata) -> HashSet<String> {
    let packages_by_id: HashMap<_, _> = metadata
        .packages
        .iter()
        .map(|package| (package.id.as_str(), package))
        .collect();

    let Some(resolve) = &metadata.resolve else {
        return metadata
            .packages
            .iter()
            .filter(|package| package.source.is_none())
            .map(|package| package.id.clone())
            .collect();
    };
    let Some(root) = &resolve.root else {
        return metadata
            .packages
            .iter()
            .filter(|package| package.source.is_none())
            .map(|package| package.id.clone())
            .collect();
    };

    let nodes_by_id: HashMap<_, _> = resolve
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut visited = HashSet::new();
    let mut stack = vec![root.as_str()];

    while let Some(id) = stack.pop() {
        if !visited.insert(id.to_string()) {
            continue;
        }

        let Some(node) = nodes_by_id.get(id) else {
            continue;
        };

        for dependency in &node.dependencies {
            stack.push(dependency);
        }
    }

    visited
        .into_iter()
        .filter(|id| {
            packages_by_id
                .get(id.as_str())
                .map(|package| package.source.is_none())
                .unwrap_or(false)
        })
        .collect()
}

async fn hash_source_directory(src_dir: &Path, hasher: &mut Sha256) -> Result<()> {
    let mut files = Vec::new();
    collect_source_files(src_dir, src_dir, &mut files)?;
    files.sort();

    for relative_path in files {
        let full_path = src_dir.join(&relative_path);
        let contents = fs::read(&full_path).await.into_alien_error().context(
            ErrorData::FileOperationFailed {
                operation: "read file".to_string(),
                file_path: full_path.display().to_string(),
                reason: "Failed to read source file for build cache key".to_string(),
            },
        )?;
        hasher.update(relative_path.to_string_lossy().as_bytes());
        hasher.update(&contents);
    }

    Ok(())
}

fn collect_source_files(base_dir: &Path, dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        std::fs::read_dir(dir)
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory".to_string(),
                file_path: dir.display().to_string(),
                reason: "Failed to read source directory for build cache key".to_string(),
            })?;

    for entry in entries {
        let entry = entry
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory entry".to_string(),
                file_path: dir.display().to_string(),
                reason: "Failed to iterate source directory for build cache key".to_string(),
            })?;
        let path = entry.path();
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();

        if is_ignored_source_cache_path(file_name.as_ref()) {
            continue;
        }

        let file_type =
            entry
                .file_type()
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "read metadata".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to read source file type for build cache key".to_string(),
                })?;

        if file_type.is_dir() {
            collect_source_files(base_dir, &path, files)?;
        } else if file_type.is_file() {
            let relative_path = path.strip_prefix(base_dir).into_alien_error().context(
                ErrorData::FileOperationFailed {
                    operation: "strip prefix".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to compute relative source path for build cache key"
                        .to_string(),
                },
            )?;
            files.push(relative_path.to_path_buf());
        }
    }

    Ok(())
}

fn is_ignored_source_cache_path(file_name: &str) -> bool {
    matches!(
        file_name,
        ".git" | ".alien" | ".alien-build" | "target" | "node_modules" | "alien-bindings.node" // staged addon: derived artifact, hashed via its source
    ) || file_name.ends_with(".bun-build")
}

async fn find_cached_artifact_dir(
    build_output_dir: &Path,
    resource_name: &str,
    targets: &[BinaryTarget],
    artifact_cache_key: &str,
) -> Result<Option<PathBuf>> {
    if let Some(path) =
        find_cached_artifact_dir_in(build_output_dir, resource_name, targets, artifact_cache_key)
            .await?
    {
        return Ok(Some(path));
    }

    let Some(parent_dir) = build_output_dir.parent() else {
        return Ok(None);
    };

    let mut platform_entries = fs::read_dir(parent_dir).await.into_alien_error().context(
        ErrorData::FileOperationFailed {
            operation: "read directory".to_string(),
            file_path: parent_dir.display().to_string(),
            reason: "Failed to read sibling build directories for artifact cache".to_string(),
        },
    )?;

    while let Some(entry) = platform_entries
        .next_entry()
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "read directory entry".to_string(),
            file_path: parent_dir.display().to_string(),
            reason: "Failed to iterate sibling build directories for artifact cache".to_string(),
        })?
    {
        let path = entry.path();
        if path == build_output_dir {
            continue;
        }

        let file_type =
            entry
                .file_type()
                .await
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "read metadata".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to read sibling artifact cache directory metadata".to_string(),
                })?;
        if !file_type.is_dir() {
            continue;
        }

        if let Some(cached) =
            find_cached_artifact_dir_in(&path, resource_name, targets, artifact_cache_key).await?
        {
            return Ok(Some(cached));
        }
    }

    Ok(None)
}

async fn find_cached_artifact_dir_in(
    build_output_dir: &Path,
    resource_name: &str,
    targets: &[BinaryTarget],
    artifact_cache_key: &str,
) -> Result<Option<PathBuf>> {
    let mut entries = fs::read_dir(build_output_dir)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "read directory".to_string(),
            file_path: build_output_dir.display().to_string(),
            reason: "Failed to read build output directory for artifact cache".to_string(),
        })?;

    let prefix = format!("{resource_name}-");
    while let Some(entry) =
        entries
            .next_entry()
            .await
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory entry".to_string(),
                file_path: build_output_dir.display().to_string(),
                reason: "Failed to iterate build output directory for artifact cache".to_string(),
            })?
    {
        let path = entry.path();
        let file_type =
            entry
                .file_type()
                .await
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "read metadata".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to read artifact cache entry metadata".to_string(),
                })?;
        if !file_type.is_dir() {
            continue;
        }

        let Some(dir_name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !dir_name.starts_with(&prefix) {
            continue;
        }

        let has_all_targets = targets.iter().all(|target| {
            path.join(format!("{}.oci.tar", target.runtime_platform_id()))
                .is_file()
        });
        if !has_all_targets {
            continue;
        }

        let Ok(metadata_content) =
            fs::read_to_string(path.join(ARTIFACT_CACHE_METADATA_FILE)).await
        else {
            continue;
        };
        let Ok(metadata) = serde_json::from_str::<ArtifactCacheMetadata>(&metadata_content) else {
            continue;
        };
        if metadata.cache_key == artifact_cache_key {
            return Ok(Some(path));
        }
    }

    Ok(None)
}

async fn write_artifact_cache_metadata(
    artifact_dir: &Path,
    artifact_cache_key: &str,
) -> Result<()> {
    let metadata = ArtifactCacheMetadata {
        cache_key: artifact_cache_key.to_string(),
    };
    let content = serde_json::to_string_pretty(&metadata)
        .into_alien_error()
        .context(ErrorData::JsonSerializationError {
            message: "Failed to serialize build artifact cache metadata".to_string(),
        })?;

    fs::write(artifact_dir.join(ARTIFACT_CACHE_METADATA_FILE), content)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "write".to_string(),
            file_path: artifact_dir
                .join(ARTIFACT_CACHE_METADATA_FILE)
                .display()
                .to_string(),
            reason: "Failed to write build artifact cache metadata".to_string(),
        })?;

    Ok(())
}

fn paths_resolve_to_same_file(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }

    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

async fn materialize_complete_oci_tarball(tarball_path: &Path, output_path: &Path) -> Result<bool> {
    if paths_resolve_to_same_file(tarball_path, output_path) {
        return Ok(false);
    }

    fs::copy(tarball_path, output_path)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "copy file".to_string(),
            file_path: tarball_path.display().to_string(),
            reason: format!("Failed to copy OCI tarball to {}", output_path.display()),
        })?;

    Ok(true)
}

fn source_layer_compression(
    settings: &BuildSettings,
    workload: toolchain::WorkloadKind,
) -> dockdash::LayerCompression {
    if settings.platform.runtime_platform() == Platform::Aws
        && workload == toolchain::WorkloadKind::Worker
    {
        dockdash::LayerCompression::Gzip
    } else {
        dockdash::LayerCompression::Zstd
    }
}

/// The unprivileged user and group source-built images run as on Kubernetes when their workload
/// sets the restricted profile, where the kubelet refuses an image that runs as root.
pub const KUBERNETES_IMAGE_USER: &str = "65532:65532";

/// The `USER` a source-built image gets: [`KUBERNETES_IMAGE_USER`] for a Kubernetes target whose
/// workload sets the restricted profile, nothing for any other target and for a workload without
/// a security setting or with the opt-out (it keeps the image's own user).
fn kubernetes_image_user(
    settings: &BuildSettings,
    security: Option<&alien_core::ContainerSecurity>,
) -> Option<&'static str> {
    // A positive numeric `runAsUser` overrides the image's user at pod start, so the image
    // needs no rewrite and a Dockerfile `USER name` is not a problem.
    let explicit_uid = security
        .and_then(|security| security.run_as_user)
        .is_some_and(|uid| uid > 0);
    (settings.platform.runtime_platform() == Platform::Kubernetes
        && alien_core::ContainerSecurity::is_restricted(security)
        && !explicit_uid)
        .then_some(KUBERNETES_IMAGE_USER)
}

/// An artifact built with a `USER` is a different artifact from the same source without one.
fn with_image_user(key: String, image_user: Option<&str>) -> String {
    match image_user {
        Some(user) => format!(
            "{:x}",
            Sha256::digest(format!("{key}\0image-user\0{user}").as_bytes())
        ),
        None => key,
    }
}

/// Build a specific OS/architecture target to an OCI tarball file
#[allow(clippy::too_many_arguments)]
async fn build_target_to_file(
    src: &str,
    toolchain_config: &alien_core::ToolchainConfig,
    resource_name: &str,
    stack_id: &str,
    settings: &BuildSettings,
    target: &BinaryTarget,
    output_path: &Path,
    workload: toolchain::WorkloadKind,
    image_user: Option<&'static str>,
) -> Result<String> {
    info!(
        "Starting toolchain build for resource: {} (target: {})",
        resource_name,
        target.runtime_platform_id()
    );

    let cache_store = toolchain::cache_utils::store_from_url(settings.cache_url.as_deref())?;

    // The build directory is the parent of output_path (e.g., .alien/build/local/function-name/)
    // This is where intermediate artifacts (bootstrap files, compiled binaries) should go.
    // Using this directory keeps the user's source directory clean.
    let build_dir = output_path.parent().unwrap_or(output_path).to_path_buf();

    // Create toolchain context
    let toolchain_context = toolchain::ToolchainContext {
        src_dir: PathBuf::from(src),
        build_dir,
        cache_store,
        cache_prefix: format!(
            "{}-{}-{}",
            stack_id,
            resource_name,
            target.runtime_platform_id()
        ),
        build_target: *target,
        runtime_platform_name: settings.platform.runtime_platform().as_str().to_string(),
        debug_mode: settings.debug_mode,
        pull_base_images: settings.pull_base_images,
        workload,
    };

    // Create and run toolchain
    let toolchain = toolchain::create_toolchain(toolchain_config);
    let toolchain_output = toolchain.build(&toolchain_context).await?;

    // Build image with dockdash
    let image_tag = generate_unique_tag();
    let image_name_for_build = format!(
        "{}:{}{}",
        resource_name,
        target.runtime_platform_id(),
        image_tag
    );

    // Build image based on strategy
    match &toolchain_output.build_strategy {
        toolchain::ImageBuildStrategy::CompleteOCITarball { tarball_path } => {
            // Toolchain produced a complete OCI tarball (e.g., Docker toolchain)
            // Use it as-is without re-packaging
            if materialize_complete_oci_tarball(tarball_path, output_path).await? {
                info!("Copied complete OCI tarball to {}", output_path.display());
            }
            // A Dockerfile that leaves the image running as root cannot start under the
            // restricted pod profile; give it the unprivileged user unless it set its own.
            if let Some(user) = image_user {
                let archive = output_path.to_path_buf();
                let rewritten = tokio::task::spawn_blocking(move || {
                    toolchain::docker::set_archive_user_if_root(&archive, user)
                })
                .await
                .into_alien_error()
                .context(ErrorData::ImageBuildFailed {
                    resource_name: resource_name.to_string(),
                    reason: "Setting the image user task failed".to_string(),
                    build_output: None,
                })??;
                if rewritten {
                    info!("Set the image user to {user} (the Dockerfile ran as root)");
                }
            }
        }

        toolchain::ImageBuildStrategy::FromBaseImage {
            base_images,
            files_to_package,
        } => {
            // Cloud platform flow - build from base image
            // The override is specifically the Worker runtime base. Direct
            // Container/Daemon images must remain on their plain bases even
            // when a mixed stack builds Workers from a feature-versioned
            // alien-base image.
            let mut base_images_to_try = base_images_for_workload(
                base_images,
                settings.override_base_image.as_deref(),
                workload,
                toolchain_config,
            );
            base_images_to_try = base_images_to_try
                .iter()
                .map(|image| {
                    pinned_base_images::resolve(image, settings.require_pinned_base_images)
                })
                .collect::<Result<_>>()?;

            if base_images_to_try.is_empty() {
                return Err(AlienError::new(ErrorData::BuildConfigInvalid {
                    message: "No base images available to build from".to_string(),
                }));
            }

            let mut last_error_msg: Option<String> = None;
            let mut built_image_result: Option<(DockDashImage, _)> = None;

            for (index, base_image) in base_images_to_try.iter().enumerate() {
                info!(
                    "Attempting to build with base image ({}/{}): {}",
                    index + 1,
                    base_images_to_try.len(),
                    base_image
                );

                let mut build_result = Err(dockdash::Error::Generic {
                    message: "base image build was not attempted".to_string(),
                    source: None,
                });

                for attempt in 1..=BASE_IMAGE_BUILD_MAX_ATTEMPTS {
                    // Rebuild the lightweight application layer for each retry because
                    // dockdash layers are consumed by the image builder.
                    let mut app_layer_builder = DockDashLayer::builder()
                        .map_dockdash_err()?
                        .compression(source_layer_compression(settings, workload));

                    for file_spec in files_to_package {
                        let absolute_container_path = if file_spec.container_path.starts_with("/") {
                            file_spec.container_path.clone()
                        } else if file_spec.container_path.starts_with("./") {
                            format!("/app/{}", &file_spec.container_path[2..])
                        } else {
                            format!("/app/{}", file_spec.container_path)
                        };

                        if file_spec.host_path.is_dir() {
                            app_layer_builder = app_layer_builder
                                .directory(&file_spec.host_path, &absolute_container_path)
                                .map_dockdash_err()?;
                        } else if file_spec.host_path.is_file() {
                            app_layer_builder = app_layer_builder
                                .file(
                                    &file_spec.host_path,
                                    &absolute_container_path,
                                    file_spec.mode,
                                )
                                .map_dockdash_err()?;
                        }
                    }

                    let app_layer = app_layer_builder.build().await.map_dockdash_err()?;

                    let mut image_builder = DockDashImage::builder()
                        .from(base_image)
                        .platform(target.oci_os(), &target.to_dockdash_arch())
                        .pull_policy(PullPolicy::Always)
                        .layer(app_layer);
                    if let Some(user) = image_user {
                        image_builder = image_builder.user(user);
                    }

                    // Built-in Worker and direct bases are public. Do not let
                    // unrelated DOCKER_USERNAME/PASSWORD values get sent to
                    // GHCR, cgr.dev, or Docker Hub. A feature-versioned Worker
                    // override may be private, so it keeps dockdash's explicit
                    // environment-auth path.
                    if workload != toolchain::WorkloadKind::Worker
                        || settings.override_base_image.is_none()
                    {
                        image_builder = image_builder.auth(dockdash::RegistryAuth::Anonymous);
                    }

                    image_builder = apply_image_command(image_builder, &toolchain_output);

                    build_result = image_builder
                        .output_to(output_path.to_path_buf())
                        .output_name_and_tag(&image_name_for_build)
                        .build()
                        .await;

                    match &build_result {
                        Ok(_) => break,
                        Err(error)
                            if attempt < BASE_IMAGE_BUILD_MAX_ATTEMPTS
                                && is_retryable_dockdash_image_pull_error(error) =>
                        {
                            let delay = base_image_build_retry_delay(attempt);
                            warn!(
                                base_image,
                                attempt,
                                max_attempts = BASE_IMAGE_BUILD_MAX_ATTEMPTS,
                                delay_secs = delay.as_secs(),
                                error = %error,
                                "Transient base image pull/build failure, retrying"
                            );
                            sleep(delay).await;
                        }
                        Err(_) => break,
                    }
                }

                match build_result {
                    Ok(result) => {
                        info!("Successfully built image with base image: {}", base_image);
                        built_image_result = Some(result);
                        break;
                    }
                    Err(e) => {
                        if e.is_manifest_not_found() {
                            tracing::warn!(
                                "Base image '{}' not found in registry, trying next fallback if available",
                                base_image
                            );
                            last_error_msg = Some(e.to_string());
                        } else {
                            warn!("Failed to build with base image '{}': {}.", base_image, e);
                            return Err(e).map_dockdash_err();
                        }
                    }
                }
            }

            // Check if we successfully built the image
            let (_built_image, _diagnostics) = match built_image_result {
                Some(result) => result,
                None => {
                    let error_message = if let Some(last_err) = last_error_msg {
                        format!(
                            "All base images failed. Tried: {:?}. Last error: {}",
                            base_images_to_try, last_err
                        )
                    } else {
                        format!("All base images failed. Tried: {:?}", base_images_to_try)
                    };

                    return Err(AlienError::new(ErrorData::ImageBuildFailed {
                        resource_name: resource_name.to_string(),
                        reason: error_message,
                        build_output: None,
                    }));
                }
            };
        }

        toolchain::ImageBuildStrategy::FromScratch { layers } => {
            // Local platform flow - build from scratch
            info!("Building from scratch for local platform");

            let mut all_layers = Vec::new();

            // Add toolchain-specified layers (runtime binary, app code, etc.)
            for layer_spec in layers {
                info!("Adding layer: {}", layer_spec.description);
                let mut layer_builder = DockDashLayer::builder()
                    .map_dockdash_err()?
                    .compression(source_layer_compression(settings, workload));

                for file_spec in &layer_spec.files {
                    let absolute_container_path = if file_spec.container_path.starts_with("/") {
                        file_spec.container_path.clone()
                    } else if file_spec.container_path.starts_with("./") {
                        format!("/app/{}", &file_spec.container_path[2..])
                    } else {
                        format!("/app/{}", file_spec.container_path)
                    };

                    if file_spec.host_path.is_dir() {
                        layer_builder = layer_builder
                            .directory(&file_spec.host_path, &absolute_container_path)
                            .map_dockdash_err()?;
                    } else if file_spec.host_path.is_file() {
                        layer_builder = layer_builder
                            .file(
                                &file_spec.host_path,
                                &absolute_container_path,
                                file_spec.mode,
                            )
                            .map_dockdash_err()?;
                    }
                }

                let layer = layer_builder.build().await.map_dockdash_err()?;
                all_layers.push(layer);
            }

            // Build from scratch (no base image - don't call .from() at all)
            let mut image_builder = DockDashImage::builder()
                .platform(target.oci_os(), &target.to_dockdash_arch())
                .working_dir("/app"); // Set working directory so ./app resolves correctly
            if let Some(user) = image_user {
                image_builder = image_builder.user(user);
            }
            image_builder = apply_image_command(image_builder, &toolchain_output);

            for layer in all_layers {
                image_builder = image_builder.layer(layer);
            }

            let (_built_image, _diagnostics) = image_builder
                .output_to(output_path.to_path_buf())
                .output_name_and_tag(&image_name_for_build)
                .build()
                .await
                .map_dockdash_err()?;

            info!("Successfully built image from scratch");
        }
    }

    if source_layer_compression(settings, workload) == dockdash::LayerCompression::Gzip
        && *target == BinaryTarget::LinuxArm64
    {
        lambda_image::validate(output_path, resource_name)?;
    }

    info!(
        "Successfully built OCI image for resource {} (target: {}) at {}",
        resource_name,
        target.runtime_platform_id(),
        output_path.display()
    );

    Ok(output_path.to_string_lossy().into_owned())
}

/// Return the ordered base-image inputs that affect a source artifact.
/// Host-process and Dockerfile builds do not use the source toolchain bases.
fn effective_source_base_images(
    toolchain_config: &alien_core::ToolchainConfig,
    settings: &BuildSettings,
    workload: toolchain::WorkloadKind,
    host_process: bool,
) -> Vec<String> {
    if let Some(agent) = layered_sandbox_agent(settings, workload) {
        return vec![agent];
    }
    if host_process
        || matches!(
            toolchain_config,
            alien_core::ToolchainConfig::Docker { .. } | alien_core::ToolchainConfig::Python { .. }
        )
    {
        return vec![];
    }

    let defaults = match (workload, toolchain_config) {
        (toolchain::WorkloadKind::Worker, alien_core::ToolchainConfig::TypeScript { .. }) => {
            toolchain::typescript_worker_base_images()
        }
        (toolchain::WorkloadKind::Worker, _) => toolchain::worker_base_images(),
        (toolchain::WorkloadKind::Container, _) | (toolchain::WorkloadKind::Daemon, _) => {
            toolchain::DIRECT_BASE_IMAGES
                .iter()
                .map(|image| (*image).to_string())
                .collect()
        }
        // A sandbox base image is only built from a Dockerfile, which returned above, and its
        // `FROM` is the developer's to choose. Alien picking one would decide what a session runs.
        (toolchain::WorkloadKind::SandboxBase, _) => Vec::new(),
    };

    base_images_for_workload(
        &defaults,
        settings.override_base_image.as_deref(),
        workload,
        toolchain_config,
    )
}

fn toolchain_name(toolchain: &ToolchainConfig) -> &'static str {
    match toolchain {
        ToolchainConfig::Rust { .. } => "rust",
        ToolchainConfig::TypeScript { .. } => "typescript",
        ToolchainConfig::Docker { .. } => "docker",
        ToolchainConfig::Python { .. } => "python",
    }
}

/// Whether a Worker built from source runs on this build's own runtime base, which
/// exchanges its cloud identity for telemetry credentials. A Dockerfile controls its
/// own image and a base override is not known to carry the exchange, so both are
/// left unmarked; deployers then keep giving those Workers `ALIEN_RUNTIME_SECRETS`.
fn worker_runtime_exchanges_identity(
    toolchain: &alien_core::ToolchainConfig,
    settings: &BuildSettings,
) -> bool {
    match toolchain {
        alien_core::ToolchainConfig::Docker { .. } => false,
        alien_core::ToolchainConfig::TypeScript { .. } => {
            std::env::var("ALIEN_OVERRIDE_TYPESCRIPT_WORKER_BASE")
                .map_or(true, |image| image.is_empty())
        }
        _ => settings.override_base_image.is_none(),
    }
}

/// Apply a feature-versioned generic runtime base only to non-TypeScript
/// Workers. TypeScript has its own language-base override, resolved by
/// `typescript_worker_base_images`, so a mixed-language stack never places
/// Rust applications on the TypeScript image or vice versa.
fn base_images_for_workload(
    base_images: &[String],
    override_base_image: Option<&str>,
    workload: toolchain::WorkloadKind,
    toolchain_config: &alien_core::ToolchainConfig,
) -> Vec<String> {
    if workload == toolchain::WorkloadKind::Worker
        && !matches!(
            toolchain_config,
            alien_core::ToolchainConfig::TypeScript { .. }
        )
    {
        if let Some(override_image) = override_base_image {
            return vec![override_image.to_string()];
        }
    }

    base_images.to_vec()
}

/// Decide the ENTRYPOINT/CMD pair an image gets from a [`ToolchainOutput`].
///
/// - `entrypoint: Some` — direct-entrypoint images (source-built
///   Containers/Daemons): the compiled binary overrides the plain base
///   image's entrypoint and clears inherited CMD. CMD is set only when
///   `runtime_command` is nonempty — direct images carry no runtime wrapper
///   and no `--` separator.
/// - `entrypoint: None` — keep the base image's entrypoint (e.g. alien-base's
///   `alien-worker-runtime`) and always set CMD from `runtime_command`.
///
/// The resulting image shapes are pinned by `tests/image_shape_tests.rs`.
fn image_entrypoint_and_cmd(
    output: &toolchain::ToolchainOutput,
) -> (Option<Vec<String>>, Option<Vec<String>>) {
    match &output.entrypoint {
        Some(entrypoint) => {
            let cmd = if output.runtime_command.is_empty() {
                None
            } else {
                Some(output.runtime_command.clone())
            };
            (Some(entrypoint.clone()), cmd)
        }
        None => (None, Some(output.runtime_command.clone())),
    }
}

/// Apply the [`image_entrypoint_and_cmd`] contract to a dockdash image
/// builder. Used by both the base-image and from-scratch build paths.
fn apply_image_command(
    mut builder: dockdash::ImageBuilder,
    output: &toolchain::ToolchainOutput,
) -> dockdash::ImageBuilder {
    let (entrypoint, cmd) = image_entrypoint_and_cmd(output);
    if let Some(entrypoint) = entrypoint {
        builder = builder.entrypoint(entrypoint);
    }
    if let Some(cmd) = cmd {
        builder = builder.cmd(cmd);
    }
    builder
}

fn base_image_build_retry_delay(attempt: usize) -> Duration {
    match attempt {
        1 => Duration::from_secs(2),
        2 => Duration::from_secs(5),
        _ => Duration::from_secs(10),
    }
}

/// Push an image with a bounded retry for transport and registry availability failures.
///
/// Repeating an OCI push is safe: blobs are content-addressed and dockdash checks for
/// blobs that the registry accepted before a connection was interrupted. We deliberately
/// do not retry authentication, validation, or local archive failures. Although Dockdash
/// is maintained by Alien, this retry stays at the build boundary: Dockdash provides a
/// single-attempt push and preserves the structured transport error, while this caller owns
/// the attempt budget, progress messages, and final redaction required by `alien build`.
async fn push_image_with_retry(
    image: &DockDashImage,
    image_uri: &str,
    options: &dockdash::PushOptions,
) -> Result<()> {
    for attempt in 1..=IMAGE_PUSH_MAX_ATTEMPTS {
        match image.push(image_uri, options).await {
            Ok(_) => return Ok(()),
            Err(error)
                if attempt < IMAGE_PUSH_MAX_ATTEMPTS
                    && is_retryable_dockdash_transport_error(&error) =>
            {
                let delay = base_image_build_retry_delay(attempt);
                warn!(
                    attempt,
                    max_attempts = IMAGE_PUSH_MAX_ATTEMPTS,
                    delay_secs = delay.as_secs(),
                    image = image_uri,
                    "Container registry connection was interrupted; retrying image push"
                );
                sleep(delay).await;
            }
            Err(error @ dockdash::Error::Generic { .. }) => {
                return Err(image_push_error(image_uri, &error));
            }
            Err(error) => return Err(error).map_dockdash_err(),
        }
    }

    unreachable!("image push retry loop always returns")
}

fn image_push_error(image_uri: &str, error: &dockdash::Error) -> AlienError<ErrorData> {
    if is_legacy_repository_refusal(error) {
        AlienError::new(ErrorData::ImagePushRepositoryRenamed {
            image: image_uri.to_string(),
        })
    } else if is_retryable_dockdash_transport_error(error) {
        let cause = if is_rate_limited(error) {
            "Registry was rate limiting requests"
        } else {
            "Registry connection was interrupted"
        };
        AlienError::new(ErrorData::ImagePushFailed {
            image: image_uri.to_string(),
            reason: format!("{cause} after {IMAGE_PUSH_MAX_ATTEMPTS} attempts"),
        })
    } else {
        // Registry errors can contain presigned upload URLs. Do not
        // attach or format the source error here: query credentials must never
        // reach terminal output, logs, or serialized Alien errors.
        AlienError::new(ErrorData::ImagePushRejected {
            image: image_uri.to_string(),
            reason: nonretryable_push_reason(error),
        })
    }
}

/// The registry answered 429, as a status or as a `TOOMANYREQUESTS` error envelope.
fn is_rate_limited(error: &dockdash::Error) -> bool {
    let mut current = Some(error as &(dyn StdError + 'static));
    while let Some(error) = current {
        if let Some(oci_error) = error.downcast_ref::<oci_client::errors::OciDistributionError>() {
            return match oci_error {
                oci_client::errors::OciDistributionError::RegistryError { envelope, .. } => {
                    envelope.errors.iter().any(|entry| {
                        entry.code == oci_client::errors::OciErrorCode::Toomanyrequests
                    })
                }
                oci_client::errors::OciDistributionError::ServerError { code, .. } => *code == 429,
                oci_client::errors::OciDistributionError::RequestError(request) => request
                    .status()
                    .is_some_and(|status| status.as_u16() == 429),
                _ => false,
            };
        }
        current = error.source();
    }
    false
}

/// Whether the registry refused the push with the manager's legacy-prefix `DENIED`, anywhere in
/// `error`'s chain. The refusal reaches the client as a parsed OCI envelope or, for an upload
/// request, as the raw body.
fn is_legacy_repository_refusal(error: &(dyn StdError + 'static)) -> bool {
    let is_refusal = |envelope: &oci_client::errors::OciEnvelope| {
        envelope.errors.iter().any(|entry| {
            entry.code == oci_client::errors::OciErrorCode::Denied
                && entry.message == LEGACY_REPOSITORY_PUSH_REFUSAL
        })
    };
    let mut current = Some(error);
    while let Some(error) = current {
        if let Some(oci_error) = error.downcast_ref::<oci_client::errors::OciDistributionError>() {
            return match oci_error {
                oci_client::errors::OciDistributionError::RegistryError { envelope, .. } => {
                    is_refusal(envelope)
                }
                oci_client::errors::OciDistributionError::ServerError { code, message, .. } => {
                    *code == 403
                        && serde_json::from_str::<oci_client::errors::OciEnvelope>(message)
                            .is_ok_and(|envelope| is_refusal(&envelope))
                }
                _ => false,
            };
        }
        current = error.source();
    }
    false
}

fn nonretryable_push_reason(error: &dockdash::Error) -> String {
    let dockdash::Error::Generic { message, source } = error else {
        return "The upload request was not accepted".to_string();
    };

    if message.starts_with("Invalid target image reference format") {
        return "The image reference is invalid".to_string();
    }

    let Some(source) = source.as_deref() else {
        return "The upload request was not accepted".to_string();
    };
    let mut current = Some(source as &(dyn StdError + 'static));
    while let Some(source) = current {
        if let Some(oci_error) = source.downcast_ref::<oci_client::errors::OciDistributionError>() {
            return match oci_error {
                oci_client::errors::OciDistributionError::UnauthorizedError { .. } => {
                    "Registry authentication failed".to_string()
                }
                oci_client::errors::OciDistributionError::ServerError { code, .. } => {
                    format!("Registry returned HTTP {code}")
                }
                _ => "The registry rejected the upload request".to_string(),
            };
        }
        current = source.source();
    }

    "The upload request was not accepted".to_string()
}

/// Throttling, a server error or a dropped connection from the registry, whichever dockdash
/// variant carries it. Under another variant only a registry or network cause in the chain
/// counts: a local I/O failure says nothing the registry can clear.
fn is_retryable_dockdash_image_pull_error(error: &dockdash::Error) -> bool {
    match error {
        dockdash::Error::ImagePull { source, .. } => {
            source
                .as_deref()
                .map(is_retryable_transport_source)
                .unwrap_or(false)
                || is_retryable_transport_text(&error.to_string())
        }
        _ => {
            let mut current = Some(error as &(dyn StdError + 'static));
            while let Some(cause) = current {
                if let Some(oci_error) =
                    cause.downcast_ref::<oci_client::errors::OciDistributionError>()
                {
                    return is_retryable_oci_error(oci_error);
                }
                if let Some(reqwest_error) = cause.downcast_ref::<reqwest::Error>() {
                    return is_retryable_reqwest_error(reqwest_error);
                }
                current = cause.source();
            }
            false
        }
    }
}

fn is_retryable_dockdash_transport_error(error: &dockdash::Error) -> bool {
    match error {
        // Dockdash wraps failures from authentication and OCI upload calls in
        // Generic while retaining the typed oci-client source. Its other
        // variants represent local archive, configuration, or task failures.
        dockdash::Error::Generic { source, .. } => source
            .as_deref()
            .map(is_retryable_transport_source)
            .unwrap_or(false),
        _ => false,
    }
}

fn is_retryable_transport_text(message: &str) -> bool {
    const RETRYABLE_MARKERS: &[&str] = &[
        "error sending request",
        "client error (sendrequest)",
        "connection error",
        "connection aborted",
        "connection reset",
        "connection refused",
        "connection closed",
        "timed out",
        "unexpected eof",
        "broken pipe",
        "temporary failure in name resolution",
        "dns error",
    ];

    let message = message.to_ascii_lowercase();
    RETRYABLE_MARKERS
        .iter()
        .any(|marker| message.contains(marker))
}

fn is_retryable_transport_source(source: &(dyn StdError + Send + Sync + 'static)) -> bool {
    let mut current = Some(source as &(dyn StdError + 'static));

    while let Some(error) = current {
        if let Some(oci_error) = error.downcast_ref::<oci_client::errors::OciDistributionError>() {
            return is_retryable_oci_error(oci_error);
        }

        if let Some(reqwest_error) = error.downcast_ref::<reqwest::Error>() {
            return is_retryable_reqwest_error(reqwest_error);
        }

        if let Some(io_error) = error.downcast_ref::<std::io::Error>() {
            return is_retryable_io_error(io_error);
        }

        current = error.source();
    }

    false
}

fn is_retryable_reqwest_error(error: &reqwest::Error) -> bool {
    error.is_timeout()
        || error.is_connect()
        || error.is_request()
        || error.is_body()
        || error
            .status()
            .map(|status| status.is_server_error() || status.as_u16() == 429)
            .unwrap_or(false)
}

fn is_retryable_io_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::WouldBlock
    )
}

fn is_retryable_oci_error(error: &oci_client::errors::OciDistributionError) -> bool {
    match error {
        oci_client::errors::OciDistributionError::ServerError { code, .. } => {
            *code >= 500 || *code == 429
        }
        // A 429 whose body is an error envelope arrives as a registry error, not a server error.
        oci_client::errors::OciDistributionError::RegistryError { envelope, .. } => envelope
            .errors
            .iter()
            .any(|entry| entry.code == oci_client::errors::OciErrorCode::Toomanyrequests),
        oci_client::errors::OciDistributionError::RequestError(error) => {
            is_retryable_reqwest_error(error)
        }
        oci_client::errors::OciDistributionError::IoError(error) => matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::Interrupted
                | std::io::ErrorKind::TimedOut
                | std::io::ErrorKind::UnexpectedEof
                | std::io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

/// A tag can switch architectures between pull and save in another process. File ownership
/// releases the lock on errors, cancellation or process exit; keep the file so waiters share it.
async fn lock_image_export(image_key: &str, resource_name: &str) -> Result<std::fs::File> {
    let error = || ErrorData::ImageBuildFailed {
        resource_name: resource_name.to_string(),
        reason: "Failed to acquire the Docker image export lock".to_string(),
        build_output: None,
    };
    let cache = dirs::cache_dir().ok_or_else(|| AlienError::new(error()))?;
    let lock_dir = cache.join("alien").join("image-export-locks");
    let lock_path = lock_dir.join(format!("{:x}.lock", Sha256::digest(image_key.as_bytes())));
    fs::create_dir_all(lock_dir)
        .await
        .into_alien_error()
        .context(error())?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .await
        .into_alien_error()
        .context(error())?
        .into_std()
        .await;
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            // Contention is an asynchronous wait, so cancellation cannot strand a blocking
            // worker and prevent the CLI's Tokio runtime from shutting down.
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                sleep(Duration::from_millis(50)).await;
            }
            Err(source) => return Err(source).into_alien_error().context(error()),
        }
    }
}

/// Name the container and image an exported archive was for; the archive code
/// only knows the generic `docker-build` resource.
fn pulled_image_error(
    error: AlienError<ErrorData>,
    container_name: &str,
    image: &str,
) -> AlienError<ErrorData> {
    let Some(ErrorData::ImageBuildFailed {
        reason,
        build_output,
        ..
    }) = error.error.clone()
    else {
        return error;
    };
    let mut named = AlienError::new(ErrorData::ImageBuildFailed {
        resource_name: container_name.to_string(),
        reason: format!("image '{image}': {reason}"),
        build_output,
    });
    named.source = error.source;
    named
}

/// Whether `docker save --platform` can be used. It was added in Docker Engine 28.0 (API
/// version 1.48). The CLI's own API version (the one it agreed with the daemon, so it honors
/// `DOCKER_API_VERSION` and a remote `DOCKER_HOST`) must be new enough, not just the daemon.
async fn docker_save_supports_platform() -> bool {
    let output = Command::new("docker")
        .args(["version", "--format", "{{.Client.APIVersion}}"])
        .output()
        .await;
    let Ok(output) = output else { return false };
    output.status.success()
        && api_version_supports_save_platform(&String::from_utf8_lossy(&output.stdout))
}

fn api_version_supports_save_platform(api_version: &str) -> bool {
    let mut parts = api_version.trim().split('.').map(|p| p.parse::<u32>());
    matches!((parts.next(), parts.next()), (Some(Ok(major)), Some(Ok(minor))) if (major, minor) >= (1, 48))
}

/// Resolve a registry image and export an OCI archive for each target architecture.
#[alien_event(AlienEvent::BuildingResource {
    resource_name: container_name.to_string(),
    resource_type: "container".to_string(),
    related_resources: vec![],
})]
async fn pull_and_export_image(
    image: &str,
    container_name: &str,
    workload: toolchain::WorkloadKind,
    settings: &BuildSettings,
    build_output_dir: &Path,
) -> Result<String> {
    info!(
        "Pulling and exporting image '{}' for container '{}'",
        image, container_name
    );

    let targets = settings.get_targets();

    info!(
        "Exporting image '{}' for {} target(s): {:?}",
        image,
        targets.len(),
        targets
    );

    let container_dir = temp_artifact_dir(build_output_dir, container_name);
    fs::create_dir_all(&container_dir)
        .await
        .into_alien_error()
        .context(ErrorData::FileOperationFailed {
            operation: "create directory".to_string(),
            file_path: container_dir.display().to_string(),
            reason: "Failed to create container directory for export".to_string(),
        })?;

    // Docker tags are shared across processes, including separate build/test runners.
    // Keep every pull/save pair under the same advisory lock for short/full-name aliases.
    let image_reference = Reference::try_from(image).into_alien_error().context(
        ErrorData::InvalidResourceConfig {
            resource_id: container_name.to_string(),
            reason: format!("Invalid image reference '{image}'"),
        },
    )?;
    let image_key = format!(
        "{}/{}",
        image_reference.registry(),
        image_reference.repository()
    );

    let save_supports_platform = docker_save_supports_platform().await;
    for target in targets {
        let image_guard = lock_image_export(&image_key, container_name).await?;
        let arch_str = match target.to_dockdash_arch() {
            dockdash::Arch::Amd64 => "amd64",
            dockdash::Arch::ARM64 => "arm64",
            _ => "amd64", // Fallback for other architectures
        };
        let platform_str = format!("linux/{}", arch_str);

        info!("Pulling image '{}' for platform {}", image, platform_str);

        // Local sandbox tags may exist only in this daemon. Pin their immutable ID under
        // the export lock so inspection and save do not depend on registry availability.
        let mut export_image = image.to_owned();
        if settings.platform.runtime_platform() == Platform::Local
            && workload == toolchain::WorkloadKind::SandboxBase
        {
            let inspected = Command::new("docker")
                .args([
                    "image",
                    "inspect",
                    "--format",
                    "{{.Id}} {{.Os}}/{{.Architecture}}",
                    image,
                ])
                .output()
                .await
                .into_alien_error()
                .context(ErrorData::ImageBuildFailed {
                    resource_name: container_name.to_string(),
                    reason: "Failed to inspect the local Docker image".into(),
                    build_output: None,
                })?;
            if inspected.status.success() {
                let metadata = String::from_utf8(inspected.stdout)
                    .into_alien_error()
                    .context(ErrorData::ImageBuildFailed {
                        resource_name: container_name.to_string(),
                        reason: "Docker returned invalid image metadata".into(),
                        build_output: None,
                    })?;
                let (id, cached_platform) = metadata.trim().split_once(' ').ok_or_else(|| {
                    AlienError::new(ErrorData::ImageBuildRejected {
                        resource_name: container_name.to_string(),
                        reason: "Docker image inspection omitted its ID or platform".into(),
                    })
                })?;
                if cached_platform == platform_str {
                    export_image = id.to_owned();
                } else if image.starts_with("sha256:") {
                    return Err(AlienError::new(ErrorData::ImageBuildRejected {
                        resource_name: container_name.to_string(),
                        reason: format!("Local image {image} targets {cached_platform}; build requires {platform_str}"),
                    }));
                }
            }
        }
        // Docker cannot pull an immutable daemon ID from a registry.
        if !(settings.platform.runtime_platform() == Platform::Local
            && export_image.starts_with("sha256:"))
        {
            // Pull the image with specific platform
            let pull_output = Command::new("docker")
                .args(&["pull", "--platform", &platform_str, image])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .into_alien_error()
                .context(ErrorData::ImageBuildFailed {
                    resource_name: container_name.to_string(),
                    reason: "Failed to execute docker pull".to_string(),
                    build_output: None,
                })?;

            if !pull_output.status.success() {
                return Err(image_build_error_with_output(
                    container_name,
                    format!("docker pull failed for image '{}'", image),
                    &pull_output,
                ));
            }

            info!("Successfully pulled image '{}' for {}", image, platform_str);
        }

        // Export to OCI tarball
        let target_filename = format!("{}.oci.tar", target.runtime_platform_id());
        let output_tarball = container_dir.join(&target_filename);

        info!("Exporting to OCI tarball: {}", output_tarball.display());

        // Export only the platform that was pulled. With the containerd image store a plain
        // `docker save` exports every platform in the image index and fails when the other
        // platforms' content was never pulled; `--platform` (Docker Engine 28+) limits it. The
        // classic image store holds one platform per tag, so a plain save is already exact.
        let mut save_args = vec!["save".to_string()];
        if save_supports_platform {
            save_args.push("--platform".into());
            save_args.push(platform_str.clone());
        }
        save_args.push("-o".into());
        save_args.push(output_tarball.to_string_lossy().into_owned());
        save_args.push(export_image.clone());
        let save_output = Command::new("docker")
            .args(&save_args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .await
            .into_alien_error()
            .context(ErrorData::ImageBuildFailed {
                resource_name: container_name.to_string(),
                reason: "Failed to execute docker save".to_string(),
                build_output: None,
            })?;

        if !save_output.status.success() {
            return Err(image_build_error_with_output(
                container_name,
                "docker save failed",
                &save_output,
            ));
        }

        drop(image_guard);

        // Flatten the saved archive to a single image manifest before the OCI reader sees it.
        let archive_path = output_tarball.clone();
        tokio::task::spawn_blocking(move || {
            crate::toolchain::docker::DockerToolchain::normalize_oci_archive(
                &archive_path,
                arch_str,
            )
        })
        .await
        .into_alien_error()
        .context(ErrorData::ImageBuildFailed {
            resource_name: container_name.to_string(),
            reason: "Image archive normalization task failed".to_string(),
            build_output: None,
        })?
        .map_err(|error| pulled_image_error(error, container_name, image))?;

        info!(
            "Successfully exported {} to {}",
            image,
            output_tarball.display()
        );
    }

    // Compute content hash
    let content_hash = artifact_hash(
        compute_function_content_hash(&container_dir).await?,
        layered_sandbox_agent(settings, workload).as_deref(),
    );
    let short_hash = &content_hash[..8];

    // Rename directory to include content hash
    let hashed_dir_name = format!("{}-{}", container_name, short_hash);
    let final_output_dir = build_output_dir.join(&hashed_dir_name);

    let finalized_dir = finalize_artifact_dir(&container_dir, &final_output_dir, "export").await?;

    info!(
        "Completed export for container '{}'. Images directory: {} (hash: {})",
        container_name,
        final_output_dir.display(),
        short_hash
    );

    Ok(finalized_dir)
}

/// Compute a content hash of all OCI tarballs in a directory.
///
/// This hash is used to detect code changes between builds. When the source code
/// changes, the OCI tarball contents change, producing a different hash. This hash
/// is then included in the output directory name, ensuring the executor detects
/// config changes and plans an UPDATE.
async fn compute_function_content_hash(dir: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut entries =
        fs::read_dir(dir)
            .await
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory".to_string(),
                file_path: dir.display().to_string(),
                reason: "Failed to read function build directory for hashing".to_string(),
            })?;

    // Collect all OCI tarball paths and sort for deterministic hashing
    let mut tarball_paths: Vec<PathBuf> = vec![];
    while let Some(entry) =
        entries
            .next_entry()
            .await
            .into_alien_error()
            .context(ErrorData::FileOperationFailed {
                operation: "read directory entry".to_string(),
                file_path: dir.display().to_string(),
                reason: "Failed to iterate build directory entries".to_string(),
            })?
    {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "tar") {
            tarball_paths.push(path);
        }
    }
    tarball_paths.sort();

    // Hash contents of all tarballs in deterministic order
    for path in tarball_paths {
        let contents =
            fs::read(&path)
                .await
                .into_alien_error()
                .context(ErrorData::FileOperationFailed {
                    operation: "read file".to_string(),
                    file_path: path.display().to_string(),
                    reason: "Failed to read OCI tarball for hashing".to_string(),
                })?;
        hasher.update(&contents);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// Fails an AWS build whose image cannot build on the disk of the MicroVM size the sandbox's
/// limits select. AWS reports that failure only as "An unknown error occurred", after pulling
/// and exporting the image, so the build says it first, with the sizes and the limits to raise.
/// The size is the largest uncompressed size across the built architectures; an image whose
/// size cannot be measured is not checked.
async fn refuse_image_over_microvm_disk(
    sandbox: &Sandbox,
    directory: &Path,
    targets: &[alien_core::BinaryTarget],
    platform: Platform,
) -> Result<()> {
    if platform != Platform::Aws {
        return Ok(());
    }
    let paths: Vec<_> = targets
        .iter()
        .map(|target| directory.join(format!("{}.oci.tar", target.runtime_platform_id())))
        .collect();
    let measured = tokio::task::spawn_blocking(move || {
        let mut largest = None;
        for path in paths {
            let size = image_size::uncompressed_size(&path)?;
            largest = Some(largest.map_or(size, |current: u64| current.max(size)));
        }
        largest
    })
    .await
    .ok()
    .flatten();
    let Some(bytes) = measured else {
        return Ok(());
    };
    sandbox.check_microvm_image_fits(bytes).map_err(|refusal| {
        AlienError::new(ErrorData::BuildConfigInvalid {
            message: refusal.message,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn materializing_same_artifact_preserves_its_contents() {
        let directory = tempfile::tempdir_in(".").unwrap();
        let absolute = std::fs::canonicalize(directory.path())
            .unwrap()
            .join("image.oci.tar");
        std::fs::write(&absolute, b"oci archive").unwrap();
        let relative = absolute
            .strip_prefix(std::env::current_dir().unwrap())
            .unwrap();

        assert_ne!(relative, absolute);
        assert!(!materialize_complete_oci_tarball(&absolute, relative)
            .await
            .unwrap());
        assert_eq!(std::fs::read(absolute).unwrap(), b"oci archive");
    }
    use dockdash::Image;
    use std::path::PathBuf;
    use std::process::Command;
    use tempfile::tempdir;

    fn toolchain_output(
        entrypoint: Option<Vec<String>>,
        runtime_command: Vec<String>,
    ) -> toolchain::ToolchainOutput {
        toolchain::ToolchainOutput {
            build_strategy: toolchain::ImageBuildStrategy::FromScratch { layers: vec![] },
            entrypoint,
            runtime_command,
        }
    }

    /// Pins the ENTRYPOINT/CMD contract shared by the base-image and
    /// from-scratch build paths (see also tests/image_shape_tests.rs).
    #[test]
    fn image_entrypoint_and_cmd_contract() {
        // Worker: base entrypoint kept, CMD is the separator + binary.
        let worker = toolchain_output(None, vec!["--".to_string(), "./bin".to_string()]);
        assert_eq!(
            image_entrypoint_and_cmd(&worker),
            (None, Some(vec!["--".to_string(), "./bin".to_string()]))
        );

        // Direct entrypoint (Container/Daemon): binary is the entrypoint, no CMD.
        let direct = toolchain_output(Some(vec!["/app/bin".to_string()]), vec![]);
        assert_eq!(
            image_entrypoint_and_cmd(&direct),
            (Some(vec!["/app/bin".to_string()]), None)
        );

        // Local from-scratch (host process): no entrypoint, CMD is the binary.
        let local = toolchain_output(None, vec!["./bin".to_string()]);
        assert_eq!(
            image_entrypoint_and_cmd(&local),
            (None, Some(vec!["./bin".to_string()]))
        );

        // Explicit entrypoint with a nonempty command keeps both.
        let both = toolchain_output(
            Some(vec!["/app/bin".to_string()]),
            vec!["serve".to_string()],
        );
        assert_eq!(
            image_entrypoint_and_cmd(&both),
            (
                Some(vec!["/app/bin".to_string()]),
                Some(vec!["serve".to_string()])
            )
        );
    }

    #[test]
    fn only_the_standard_runtime_base_is_recorded_as_exchanging_identity() {
        let settings = |override_base_image: Option<&str>| BuildSettings {
            override_base_image: override_base_image.map(str::to_string),
            platform: PlatformBuildSettings::Gcp {},
            output_directory: "out".to_string(),
            targets: None,
            cache_url: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let rust = alien_core::ToolchainConfig::Rust {
            binary_name: "worker".to_string(),
        };
        let docker = alien_core::ToolchainConfig::Docker {
            dockerfile: None,
            build_args: None,
            target: None,
        };
        assert!(worker_runtime_exchanges_identity(&rust, &settings(None)));
        assert!(!worker_runtime_exchanges_identity(
            &rust,
            &settings(Some("example.com/base:v1"))
        ));
        assert!(!worker_runtime_exchanges_identity(&docker, &settings(None)));
    }

    #[test]
    fn runtime_base_override_only_applies_to_workers() {
        let direct_bases = vec!["cgr.dev/chainguard/wolfi-base:latest".to_string()];
        let runtime_base = "registry.example.com/alien-base:feature";
        let rust = alien_core::ToolchainConfig::Rust {
            binary_name: "worker".to_string(),
        };
        let typescript = alien_core::ToolchainConfig::TypeScript { binary_name: None };

        assert_eq!(
            base_images_for_workload(&direct_bases, None, toolchain::WorkloadKind::Worker, &rust,),
            direct_bases,
            "without an override the declared default bases must be preserved"
        );
        assert_eq!(
            base_images_for_workload(
                &direct_bases,
                Some(runtime_base),
                toolchain::WorkloadKind::Worker,
                &rust,
            ),
            vec![runtime_base.to_string()]
        );
        assert_eq!(
            base_images_for_workload(
                &direct_bases,
                Some(runtime_base),
                toolchain::WorkloadKind::Worker,
                &typescript,
            ),
            direct_bases,
            "TypeScript Workers use their language-specific base override"
        );
        for workload in [
            toolchain::WorkloadKind::Container,
            toolchain::WorkloadKind::Daemon,
        ] {
            assert_eq!(
                base_images_for_workload(&direct_bases, Some(runtime_base), workload, &rust),
                direct_bases,
                "{} must not inherit the Worker runtime base",
                workload.as_str()
            );
        }
    }

    #[test]
    fn requested_host_binary_only_gates_container_skip() {
        use BinaryTarget::*;
        // None (defaults to host OS) and empty → containers still build.
        assert!(!requested_host_binary_only(None));
        assert!(!requested_host_binary_only(Some(&[])));
        // Explicit non-Linux-only → nothing for a container to build, skip it.
        assert!(requested_host_binary_only(Some(&[DarwinArm64])));
        assert!(requested_host_binary_only(Some(&[WindowsX64])));
        assert!(requested_host_binary_only(Some(&[DarwinArm64, WindowsX64])));
        // Any Linux target present → containers build for it.
        assert!(!requested_host_binary_only(Some(&[LinuxArm64])));
        assert!(!requested_host_binary_only(Some(&[LinuxX64])));
        assert!(!requested_host_binary_only(Some(&[
            DarwinArm64,
            LinuxArm64
        ])));
    }

    #[test]
    fn local_build_strips_daemon_only_compute_cluster() {
        let cluster = alien_core::ComputeCluster::new("host-runtime".to_string())
            .capacity_group(alien_core::CapacityGroup {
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
        let daemon = Daemon::new("host-loader".to_string())
            .cluster("host-runtime".to_string())
            .permissions("loader".to_string())
            .code(DaemonCode::Image {
                image: "registry.example.com/host-loader:latest".to_string(),
            })
            .build();
        let mut stack = Stack::new("host-loader-stack".to_string())
            .add(cluster, alien_core::ResourceLifecycle::Frozen)
            .add(daemon, alien_core::ResourceLifecycle::Live)
            .build();

        strip_local_daemon_only_compute_clusters(&mut stack, Platform::Local);

        assert!(!stack.resources.contains_key("host-runtime"));
        let daemon = stack
            .resources()
            .find(|(id, _)| *id == "host-loader")
            .and_then(|(_, entry)| entry.config.downcast_ref::<Daemon>())
            .expect("daemon should remain");
        assert_eq!(daemon.cluster, None);
    }

    #[tokio::test]
    async fn warning_handler_failure_does_not_reject_a_valid_build() {
        struct RejectWarnings(std::sync::atomic::AtomicUsize);

        #[async_trait::async_trait]
        impl alien_core::events::EventHandler for RejectWarnings {
            async fn on_event_change(
                &self,
                change: alien_core::events::EventChange,
            ) -> alien_core::Result<()> {
                if let alien_core::events::EventChange::Updated {
                    event: AlienEvent::RunningPreflights { warnings, .. },
                    ..
                } = change
                {
                    assert!(warnings
                        .iter()
                        .any(|warning| warning.contains("memory_mb 200")));
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    return Err(AlienError::new(alien_core::ErrorData::GenericError {
                        message: "warning display unavailable".to_string(),
                    }));
                }
                Ok(())
            }
        }

        let output = tempdir().unwrap();
        let worker = Worker::new("job".to_string())
            .permissions("execution".to_string())
            .memory_mb(200)
            .code(WorkerCode::Image {
                image: "registry.example.com/job:latest".to_string(),
            })
            .build();
        let mut stack = Stack::new("warning-delivery".to_string())
            .add(worker, alien_core::ResourceLifecycle::Live)
            .build();
        stack.permissions.profiles.insert(
            "execution".to_string(),
            alien_core::permissions::PermissionProfile::new(),
        );
        let settings = BuildSettings {
            output_directory: output.path().display().to_string(),
            platform: PlatformBuildSettings::Azure {},
            targets: None,
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let handler = Arc::new(RejectWarnings(std::sync::atomic::AtomicUsize::new(0)));
        let bus = alien_core::EventBus::with_handlers(vec![handler.clone()]);
        let built = bus.run(|| build_stack(stack, &settings)).await;
        assert_eq!(
            handler.0.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "{built:?}"
        );
        let built = built.expect("a warning display failure must not stop the build");
        assert!(built.resources.contains_key("job"));
    }

    #[tokio::test]
    async fn machines_build_rejects_workers_before_writing_artifacts() {
        let output = tempdir().unwrap();
        let worker = Worker::new("job".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "registry.example.com/job:latest".to_string(),
            })
            .build();
        let stack = Stack::new("machines-worker".to_string())
            .add(worker, alien_core::ResourceLifecycle::Live)
            .build();
        let settings = BuildSettings {
            output_directory: output.path().display().to_string(),
            platform: PlatformBuildSettings::Machines {},
            targets: Some(BinaryTarget::LINUX.to_vec()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let error = build_stack(stack, &settings)
            .await
            .expect_err("machines worker should fail build-time preflight");

        assert_eq!(error.code, "STACK_PROCESSOR_FAILED");
        let serialized = serde_json::to_string(&error).expect("error should serialize");
        assert!(serialized.contains("MACHINES_UNSUPPORTED_RESOURCE"));
        assert!(!output.path().join("build").join("machines").exists());
    }

    /// A Kubernetes build for a named cloud runs the preflights for that cloud's clusters: the
    /// docs' Live zone, with controllers for the clouds only, builds for eks and for any cluster,
    /// and a zone with only a GCP controller builds for any cluster but not for eks.
    #[tokio::test]
    async fn a_kubernetes_build_checks_custom_resources_for_its_base_platform() {
        let zone = |controllers: serde_json::Value| -> Stack {
            serde_json::from_value(serde_json::json!({
                "id": "zone-app",
                "resources": { "zone": {
                    "config": { "type": "acme/dns-zone", "id": "zone", "domain": "internal.acme.dev" },
                    "lifecycle": "live", "dependencies": []
                } },
                "permissions": { "profiles": {}, "management": "auto" },
                "extensions": [{
                    "name": "acme", "version": "1.0.0", "digest": "sha256:0",
                    "resourceTypes": { "acme/dns-zone": {
                        "lifecycles": ["frozen", "live"], "holdsData": false,
                        "setup": { "cloudformation": [], "terraform": [], "helm": ["kubernetes"], "importers": [] },
                        "controllerPlatforms": controllers, "permissionSets": [],
                        "link": { "permissionSets": [] },
                        "schemas": { "config": {}, "outputs": {} }
                    } }
                }]
            }))
            .unwrap()
        };
        let output = tempdir().unwrap();
        let settings = |base_platform| BuildSettings {
            output_directory: output.path().display().to_string(),
            platform: PlatformBuildSettings::Kubernetes { base_platform },
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        build_stack(
            zone(serde_json::json!(["aws", "gcp", "azure", "local"])),
            &settings(Some(Platform::Aws)),
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
        // A build with no base platform makes the chart every cluster installs, so the zone needs
        // to run on one of them: not on a cluster in no cloud, and not on eks in particular.
        for controllers in [
            serde_json::json!(["aws", "gcp", "azure", "local"]),
            serde_json::json!(["gcp"]),
        ] {
            build_stack(zone(controllers.clone()), &settings(None))
                .await
                .unwrap_or_else(|error| panic!("the chart serves {controllers}: {error:?}"));
        }
        let error = build_stack(
            zone(serde_json::json!(["gcp"])),
            &settings(Some(Platform::Aws)),
        )
        .await
        .expect_err("an eks build needs the AWS controller");
        let serialized = serde_json::to_string(&error).unwrap();
        assert!(
            serialized.contains(
                "no controller for platform 'aws', the cloud its Kubernetes cluster runs in"
            ),
            "{serialized}"
        );
    }

    #[tokio::test]
    async fn aws_build_accepts_nested_virtualization_x64_target() {
        let output = tempdir().unwrap();
        let cluster = alien_core::ComputeCluster::new("runtime".into())
            .capacity_group(alien_core::CapacityGroup {
                group_id: "pool".into(),
                instance_type: None,
                profile: None,
                min_size: 1,
                max_size: 1,
                scale_policy: None,
                nested_virtualization: Some(true),
                data_disk_gib_range: None,
            })
            .build();
        let stack = Stack::new("nested-virtualization".into())
            .add(cluster, alien_core::ResourceLifecycle::Frozen)
            .build();
        let settings = BuildSettings {
            output_directory: output.path().display().to_string(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let built = build_stack(stack, &settings)
            .await
            .expect("release target must build");
        assert!(built.resources.contains_key("runtime"));
    }

    #[tokio::test]
    async fn aws_build_rejects_worker_target_mismatch_before_writing_artifacts() {
        let output = tempdir().unwrap();
        let worker = Worker::new("job".to_string())
            .permissions("execution".to_string())
            .code(WorkerCode::Image {
                image: "registry.example.com/job:latest".to_string(),
            })
            .build();
        let stack = Stack::new("worker-target-mismatch".to_string())
            .add(worker, alien_core::ResourceLifecycle::Live)
            .build();
        let settings = BuildSettings {
            output_directory: output.path().display().to_string(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let error = build_stack(stack, &settings)
            .await
            .expect_err("AWS Worker should reject an x86-only build");

        assert!(error.to_string().contains("expected LinuxArm64"));
        assert!(!output.path().join("build").join("aws").exists());
    }

    #[test]
    fn source_cache_hash_ignores_build_artifacts() {
        let src = tempdir().unwrap();
        std::fs::create_dir_all(src.path().join(".alien-build")).unwrap();
        std::fs::create_dir_all(src.path().join("node_modules")).unwrap();
        std::fs::write(src.path().join("package.json"), "{}").unwrap();
        std::fs::write(
            src.path().join(".alien-build/__alien_bootstrap.ts"),
            "generated",
        )
        .unwrap();
        std::fs::write(
            src.path().join(".18ba89dff9ff58bf-00000000.bun-build"),
            "generated",
        )
        .unwrap();
        std::fs::write(src.path().join("node_modules/module.js"), "dependency").unwrap();

        let mut files = Vec::new();
        collect_source_files(src.path(), src.path(), &mut files).unwrap();
        files.sort();

        assert_eq!(files, vec![PathBuf::from("package.json")]);
    }

    fn docker_available() -> bool {
        Command::new("docker")
            .arg("info")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    /// True if a real OCI registry answers at `base/v2/` (200 or 401). Used to gate the
    /// multi-arch push test. Run one with: `docker run -d -p 5050:5000 registry:2`.
    async fn registry_available(base: &str) -> bool {
        match reqwest::get(format!("{base}/v2/")).await {
            Ok(resp) => resp.status().is_success() || resp.status().as_u16() == 401,
            Err(_) => false,
        }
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
            .permissions("container-execution".to_string())
            .build()
    }

    #[test]
    fn retryable_image_pull_detects_oci_server_errors() {
        let error = dockdash::Error::ImagePull {
            image_ref: "ghcr.io/example/base:tag".to_string(),
            message: "Failed to pull layer blob sha256:abc".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::ServerError {
                    code: 502,
                    url: "https://ghcr.io/v2/example/base/blobs/sha256:abc".to_string(),
                    message: "Bad Gateway".to_string(),
                },
            )),
        };

        assert!(is_retryable_dockdash_image_pull_error(&error));
    }

    #[test]
    fn retryable_image_pull_detects_opaque_transport_errors() {
        let error = dockdash::Error::ImagePull {
            image_ref: "ghcr.io/example/base:tag".to_string(),
            message: "Failed to pull layer blob sha256:abc".to_string(),
            source: Some(Box::new(std::io::Error::other(
                "error sending request for url (https://ghcr.io/v2/example/base/blobs/sha256:abc): client error (SendRequest): connection error",
            ))),
        };

        assert!(is_retryable_dockdash_image_pull_error(&error));
    }

    #[test]
    fn retryable_image_pull_rejects_auth_and_not_found_errors() {
        let auth_error = dockdash::Error::ImagePull {
            image_ref: "ghcr.io/example/base:tag".to_string(),
            message: "Failed to pull layer blob sha256:abc".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::UnauthorizedError {
                    url: "https://ghcr.io/v2/example/base/blobs/sha256:abc".to_string(),
                },
            )),
        };
        let missing_error = dockdash::Error::ImagePull {
            image_ref: "ghcr.io/example/base:tag".to_string(),
            message: "Failed to pull manifest".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::ImageManifestNotFoundError(
                    "ghcr.io/example/base:tag".to_string(),
                ),
            )),
        };

        assert!(!is_retryable_dockdash_image_pull_error(&auth_error));
        assert!(!is_retryable_dockdash_image_pull_error(&missing_error));
    }

    /// A sandbox base is built for its cloud's sandbox runtime whatever targets the stack's other
    /// workloads build for: the AWS targets here are x86_64 and the MicroVM is arm64.
    #[test]
    fn a_sandbox_base_is_built_for_its_backend_architecture() {
        for (platform, expected) in [
            (
                PlatformBuildSettings::Aws {
                    managing_account_id: None,
                },
                BinaryTarget::LinuxArm64,
            ),
            (PlatformBuildSettings::Azure {}, BinaryTarget::LinuxX64),
            (PlatformBuildSettings::Gcp {}, BinaryTarget::LinuxX64),
        ] {
            let settings = BuildSettings {
                output_directory: "out".to_string(),
                platform,
                targets: Some(vec![BinaryTarget::LinuxX64, BinaryTarget::LinuxArm64]),
                cache_url: None,
                override_base_image: None,
                debug_mode: false,
                rebuild: false,
                pull_base_images: false,
                require_pinned_base_images: false,
            };
            let x86 = BuildSettings {
                targets: Some(vec![BinaryTarget::LinuxX64]),
                ..settings.clone()
            };
            for settings in [settings, x86] {
                assert_eq!(
                    sandbox_base_settings(&settings).get_targets(),
                    vec![expected],
                    "{:?} with {:?}",
                    settings.platform,
                    settings.targets
                );
            }
        }
    }

    /// A throttled registry is retryable whichever dockdash variant reports it; a local I/O
    /// failure is not.
    #[test]
    fn retryable_image_pull_follows_the_source_of_any_variant() {
        let throttled = dockdash::Error::Generic {
            message: "Failed to assemble the image".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::ServerError {
                    code: 429,
                    url: "https://ghcr.io/v2/example/base/manifests/tag".to_string(),
                    message: "Too Many Requests".to_string(),
                },
            )),
        };
        let refused = dockdash::Error::Generic {
            message: "Failed to assemble the image".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::UnauthorizedError {
                    url: "https://ghcr.io/v2/example/base/manifests/tag".to_string(),
                },
            )),
        };

        // A local read that ends early or times out is not the registry's to clear.
        let local = |kind| dockdash::Error::Io {
            message: "Failed to read the image archive".to_string(),
            source: std::io::Error::new(kind, "local archive"),
        };

        assert!(is_retryable_dockdash_image_pull_error(&throttled));
        assert!(!is_retryable_dockdash_image_pull_error(&refused));
        for kind in [
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::ConnectionReset,
        ] {
            assert!(
                !is_retryable_dockdash_image_pull_error(&local(kind)),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn retryable_image_push_detects_interrupted_transport() {
        let error = dockdash::Error::Generic {
            message: "Failed to push layer sha256:abc".to_string(),
            source: Some(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "connection reset",
            ))),
        };

        assert!(is_retryable_dockdash_transport_error(&error));

        let source_free_protocol_error = dockdash::Error::Generic {
            message: "HTTP/2 stream failed with unspecific protocol error".to_string(),
            source: None,
        };
        assert!(!is_retryable_dockdash_transport_error(
            &source_free_protocol_error
        ));

        let temporary_registry_error = dockdash::Error::Generic {
            message: "Failed to push manifest".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::ServerError {
                    code: 503,
                    url: "https://registry.example.com/v2/repo/manifests/tag".to_string(),
                    message: "Service Unavailable".to_string(),
                },
            )),
        };
        assert!(is_retryable_dockdash_transport_error(
            &temporary_registry_error
        ));

        let auth_error = dockdash::Error::Generic {
            message: "Authentication failed".to_string(),
            source: Some(Box::new(
                oci_client::errors::OciDistributionError::UnauthorizedError {
                    url: "https://registry.example.com/v2/".to_string(),
                },
            )),
        };
        assert!(!is_retryable_dockdash_transport_error(&auth_error));
        assert_eq!(
            nonretryable_push_reason(&auth_error),
            "Registry authentication failed"
        );

        let local_archive_error = dockdash::Error::OciArchive {
            message: "Failed to read local archive".to_string(),
            source: Some(Box::new(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "local filesystem error",
            ))),
        };
        assert!(!is_retryable_dockdash_transport_error(&local_archive_error));
    }

    #[test]
    fn a_push_that_ran_out_of_retries_names_its_cause() {
        let generic = |source: oci_client::errors::OciDistributionError| dockdash::Error::Generic {
            message: "push failed".to_string(),
            source: Some(Box::new(source)),
        };
        let throttled = generic(oci_client::errors::OciDistributionError::RegistryError {
            envelope: oci_client::errors::OciEnvelope {
                errors: vec![oci_client::errors::OciError {
                    code: oci_client::errors::OciErrorCode::Toomanyrequests,
                    message: String::new(),
                    detail: serde_json::Value::Null,
                }],
            },
            url: "https://registry.example.com/v2/".to_string(),
        });
        let unavailable = generic(oci_client::errors::OciDistributionError::ServerError {
            code: 503,
            url: "https://registry.example.com/v2/".to_string(),
            message: String::new(),
        });

        let reason = |error| match image_push_error("registry.example.com/repo:image", error).error
        {
            Some(ErrorData::ImagePushFailed { reason, .. }) => reason,
            other => panic!("a retried push failure, got {other:?}"),
        };
        assert_eq!(
            reason(&throttled),
            format!("Registry was rate limiting requests after {IMAGE_PUSH_MAX_ATTEMPTS} attempts")
        );
        assert_eq!(
            reason(&unavailable),
            format!("Registry connection was interrupted after {IMAGE_PUSH_MAX_ATTEMPTS} attempts")
        );
    }

    /// Only the manager's legacy-prefix refusal names a renamed repository, whether it arrives as
    /// the raw body of a refused upload or as a parsed envelope. Any other refusal stays rejected.
    #[test]
    fn only_the_legacy_prefix_refusal_names_a_renamed_repository() {
        let generic = |source: oci_client::errors::OciDistributionError| dockdash::Error::Generic {
            message: "push failed".to_string(),
            source: Some(Box::new(source)),
        };
        let body = |message: &str| {
            serde_json::json!({"errors": [{"code": "DENIED", "message": message}]}).to_string()
        };
        let upload = |code: u16, message: String| {
            generic(oci_client::errors::OciDistributionError::ServerError {
                code,
                url: "https://manager.example.com/v2/acme-artifacts-prj_a/blobs/uploads/"
                    .to_string(),
                message,
            })
        };
        let envelope = |message: &str| {
            generic(oci_client::errors::OciDistributionError::RegistryError {
                envelope: serde_json::from_str(&body(message)).unwrap(),
                url: "https://manager.example.com/v2/acme-artifacts-prj_a/manifests/v1".to_string(),
            })
        };
        let code = |error: &dockdash::Error| {
            image_push_error("manager.example.com/acme-artifacts-prj_a:v1", error).code
        };

        assert_eq!(
            code(&upload(403, body(LEGACY_REPOSITORY_PUSH_REFUSAL))),
            "IMAGE_PUSH_REPOSITORY_RENAMED"
        );
        assert_eq!(
            code(&envelope(LEGACY_REPOSITORY_PUSH_REFUSAL)),
            "IMAGE_PUSH_REPOSITORY_RENAMED"
        );
        for refused in [
            upload(403, body("Caller cannot push images to this project.")),
            upload(404, body(LEGACY_REPOSITORY_PUSH_REFUSAL)),
            upload(403, LEGACY_REPOSITORY_PUSH_REFUSAL.to_string()),
            envelope("Repository does not belong to a project the caller can access."),
        ] {
            assert_eq!(code(&refused), "IMAGE_PUSH_REJECTED", "{refused:?}");
        }
    }

    #[test]
    fn image_push_error_does_not_expose_registry_source_details() {
        let secret = "signed-registry-credential";
        let source_url =
            format!("https://registry.example.com/v2/repo/blobs/uploads/id?_alien_sig={secret}");
        let error = dockdash::Error::Generic {
            message: format!("registry request failed for {source_url}"),
            source: Some(Box::new(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                source_url,
            ))),
        };

        let rendered = image_push_error("registry.example.com/repo:image", &error).to_string();
        assert!(!rendered.contains(secret));
        assert!(!rendered.contains("_alien_sig"));
        assert_eq!(
            rendered,
            "IMAGE_PUSH_REJECTED: Container registry rejected image 'registry.example.com/repo:image': The upload request was not accepted"
        );
        assert!(!image_push_error("registry.example.com/repo:image", &error).retryable);
    }

    #[test]
    fn oci_tarball_target_maps_runtime_platform_ids() {
        assert_eq!(
            oci_tarball_target(Path::new("/x/linux-aarch64.oci.tar")),
            Some(BinaryTarget::LinuxArm64)
        );
        assert_eq!(
            oci_tarball_target(Path::new("linux-x64.oci.tar")),
            Some(BinaryTarget::LinuxX64)
        );
        assert_eq!(oci_tarball_target(Path::new("stack.json")), None);
        assert_eq!(oci_tarball_target(Path::new("linux-arm64.oci.tar")), None); // CLI spelling, not a tarball name
    }

    #[test]
    fn select_linux_tarballs_keeps_only_linux_sorted() {
        let files = vec![
            PathBuf::from("/b/windows-x64.oci.tar"),
            PathBuf::from("/b/linux-x64.oci.tar"),
            PathBuf::from("/b/darwin-aarch64.oci.tar"),
            PathBuf::from("/b/linux-aarch64.oci.tar"),
        ];
        let selected = select_linux_tarballs(&files);
        assert_eq!(
            selected.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![BinaryTarget::LinuxArm64, BinaryTarget::LinuxX64], // sorted by runtime id: linux-aarch64 < linux-x64
        );
    }

    #[test]
    fn local_push_selects_every_built_target_sorted() {
        let files = vec![
            PathBuf::from("/b/windows-x64.oci.tar"),
            PathBuf::from("/b/linux-x64.oci.tar"),
            PathBuf::from("/b/stack.json"),
            PathBuf::from("/b/darwin-aarch64.oci.tar"),
        ];
        let selected = select_all_target_tarballs(&files);
        assert_eq!(
            selected.iter().map(|(t, _)| *t).collect::<Vec<_>>(),
            vec![
                BinaryTarget::DarwinArm64,
                BinaryTarget::LinuxX64,
                BinaryTarget::WindowsX64
            ],
        );
    }

    /// A local Daemon built for two hosts is pushed as one index holding both, so a Mac and a
    /// Linux machine can run the same release. Runs against an in-process registry.
    #[tokio::test]
    async fn two_target_local_push_creates_an_index_with_both_platforms() {
        use dockdash::{Arch, Image, Layer};

        // The same registry the manager embeds for Local deployments (with a storage root).
        let registry_dir = tempfile::tempdir().unwrap();
        let registry = container_registry::ContainerRegistry::builder()
            .storage(registry_dir.path())
            .build_for_testing()
            .run_in_background();
        let host = format!("localhost:{}", registry.bound_addr().port());
        let build_dir = tempfile::tempdir().unwrap();
        for (file, os, arch) in [
            ("linux-x64.oci.tar", "linux", Arch::Amd64),
            ("darwin-aarch64.oci.tar", "darwin", Arch::ARM64),
        ] {
            let layer = Layer::builder()
                .unwrap()
                .data_with_owner(
                    "/app/agent",
                    format!("{os}-{arch:?}").as_bytes(),
                    0o755,
                    0,
                    0,
                )
                .unwrap()
                .build()
                .await
                .unwrap();
            Image::builder()
                .platform(os, &arch)
                .entrypoint(vec!["/app/agent".to_string()])
                .layer(layer)
                .output_to(build_dir.path().join(file))
                .build()
                .await
                .expect("image builds");
        }

        let daemon = Daemon::new("agent".to_string())
            .code(DaemonCode::Image {
                image: build_dir.path().to_string_lossy().into_owned(),
            })
            .permissions("default".to_string())
            .build();
        let stack = Stack::new("local-two-targets".to_string())
            .add(daemon, alien_core::ResourceLifecycle::Live)
            .build();
        let push_settings = PushSettings {
            repository: format!("{host}/alien/local-index-test"),
            destination_label: None,
            options: dockdash::test_utils::test_push_options(),
        };

        let pushed = push_stack(stack, Platform::Local, &push_settings)
            .await
            .expect("push should succeed");
        let image_uri = pushed
            .resources()
            .filter_map(|(_, entry)| entry.config.downcast_ref::<Daemon>())
            .find_map(|d| match &d.code {
                DaemonCode::Image { image } => Some(image.clone()),
                _ => None,
            })
            .expect("daemon carries a pushed image URI");

        let client = OciClient::new(OciClientConfig {
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        });
        let reference = Reference::try_from(image_uri.as_str()).unwrap();
        let (bytes, _) = client
            .pull_manifest_raw(
                &reference,
                &dockdash::RegistryAuth::Anonymous,
                &[
                    OCI_IMAGE_INDEX_MEDIA_TYPE,
                    "application/vnd.docker.distribution.manifest.list.v2+json",
                ],
            )
            .await
            .expect("the pushed tag is an index");
        let index: OciImageIndex = serde_json::from_slice(&bytes).expect("an image index");
        let mut platforms: Vec<(String, String)> = index
            .manifests
            .iter()
            .filter_map(|m| {
                m.platform
                    .as_ref()
                    .map(|p| (p.os.clone(), p.architecture.clone()))
            })
            .collect();
        platforms.sort();
        assert_eq!(
            platforms,
            vec![
                ("darwin".to_string(), "arm64".to_string()),
                ("linux".to_string(), "amd64".to_string()),
            ]
        );
    }

    #[test]
    fn assemble_image_index_sets_oci_index_shape() {
        let entry = image_index_entry(
            BinaryTarget::LinuxArm64,
            "sha256:abc".to_string(),
            123,
            OCI_IMAGE_MEDIA_TYPE.to_string(),
        );
        let platform = entry.platform.as_ref().unwrap();
        assert_eq!(platform.architecture, "arm64");
        assert_eq!(platform.os, "linux");

        let index = assemble_image_index(vec![entry]);
        assert_eq!(index.schema_version, 2);
        assert_eq!(
            index.media_type.as_deref(),
            Some(OCI_IMAGE_INDEX_MEDIA_TYPE)
        );
        assert_eq!(index.manifests.len(), 1);
        assert_eq!(index.manifests[0].digest, "sha256:abc");
        assert_eq!(index.manifests[0].size, 123);
    }

    #[tokio::test]
    async fn a_dockerfile_outside_src_is_a_cache_key_input() {
        let root = tempfile::tempdir().expect("temp dir");
        let src = root.path().join("app");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("run.sh"), "echo hi\n").unwrap();
        std::fs::write(root.path().join("Sandbox.dockerfile"), "FROM alpine:3.20\n").unwrap();
        let toolchain = ToolchainConfig::Docker {
            dockerfile: Some("../Sandbox.dockerfile".to_string()),
            build_args: None,
            target: None,
        };
        let key = || async {
            let mut hasher = Sha256::new();
            hash_build_input_source(
                src.to_str().unwrap(),
                &toolchain,
                &[BinaryTarget::LinuxArm64],
                &mut hasher,
            )
            .await
            .expect("the source should hash");
            format!("{:x}", hasher.finalize())
        };

        let before = key().await;
        std::fs::write(root.path().join("Sandbox.dockerfile"), "FROM alpine:3.21\n").unwrap();
        assert_ne!(key().await, before);
    }

    #[test]
    fn manifest_media_type_reads_field_or_none() {
        assert_eq!(
            manifest_media_type(br#"{"mediaType":"application/vnd.oci.image.manifest.v1+json"}"#),
            Some("application/vnd.oci.image.manifest.v1+json".to_string())
        );
        assert_eq!(manifest_media_type(br#"{"schemaVersion":2}"#), None);
        assert_eq!(manifest_media_type(b"not json"), None);
    }

    #[test]
    fn collect_push_targets_groups_resources_that_share_local_image_directory() {
        let temp_root = tempdir().unwrap();
        let shared_dir = temp_root.path().join("shared-image");
        let unique_dir = temp_root.path().join("unique-image");
        std::fs::create_dir_all(&shared_dir).unwrap();
        std::fs::create_dir_all(&unique_dir).unwrap();

        let shared_image = shared_dir.to_string_lossy().into_owned();
        let unique_image = unique_dir.to_string_lossy().into_owned();

        let messaging_gateway = test_container("messaging-gateway", shared_image.clone());
        let billing_worker = test_container("billing-worker", shared_image);
        let postgres = test_container("postgres", unique_image);
        let remote = test_container("remote", "registry.example.com/remote:latest".to_string());

        let mut stack = Stack::new("push-dedupe".to_string())
            .add(messaging_gateway, alien_core::ResourceLifecycle::Frozen)
            .add(billing_worker, alien_core::ResourceLifecycle::Frozen)
            .add(postgres, alien_core::ResourceLifecycle::Frozen)
            .add(remote, alien_core::ResourceLifecycle::Frozen)
            .build();

        let targets = collect_push_targets(&stack).unwrap();

        assert_eq!(targets.len(), 2);
        assert_eq!(
            targets[0].resource_names,
            vec![
                "messaging-gateway".to_string(),
                "billing-worker".to_string()
            ]
        );
        assert_eq!(
            targets[0].resource_ids,
            vec![
                "messaging-gateway".to_string(),
                "billing-worker".to_string()
            ]
        );
        assert_eq!(targets[0].resource_type, "container");
        assert_eq!(targets[0].local_image_dir, shared_dir);
        assert_eq!(targets[1].resource_names, vec!["postgres".to_string()]);

        let mut updates = targets[0].push_result_updates("registry.example.com/shared:tag".into());
        updates.extend(targets[1].push_result_updates("registry.example.com/postgres:tag".into()));
        apply_pushed_images(&mut stack, updates);

        let images = stack
            .resources()
            .filter_map(|(id, entry)| {
                entry
                    .config
                    .downcast_ref::<Container>()
                    .and_then(|container| match &container.code {
                        ContainerCode::Image { image } => Some((id.clone(), image.clone())),
                        ContainerCode::Source { .. } => None,
                    })
            })
            .collect::<HashMap<_, _>>();

        assert_eq!(
            images.get("messaging-gateway").unwrap(),
            "registry.example.com/shared:tag"
        );
        assert_eq!(
            images.get("billing-worker").unwrap(),
            "registry.example.com/shared:tag"
        );
        assert_eq!(
            images.get("postgres").unwrap(),
            "registry.example.com/postgres:tag"
        );
        assert_eq!(
            images.get("remote").unwrap(),
            "registry.example.com/remote:latest"
        );
    }

    #[test]
    fn collect_push_targets_handles_daemons_like_other_compute() {
        let temp_root = tempdir().unwrap();
        let daemon_dir = temp_root.path().join("daemon-image");
        std::fs::create_dir_all(&daemon_dir).unwrap();

        let local_daemon = Daemon::new("agent".to_string())
            .permissions("execution".to_string())
            .code(DaemonCode::Image {
                image: daemon_dir.to_string_lossy().into_owned(),
            })
            .build();
        let remote_daemon = Daemon::new("collector".to_string())
            .permissions("execution".to_string())
            .code(DaemonCode::Image {
                image: "registry.example.com/collector:latest".to_string(),
            })
            .build();

        let mut stack = Stack::new("daemon-push".to_string())
            .add(local_daemon, alien_core::ResourceLifecycle::Live)
            .add(remote_daemon, alien_core::ResourceLifecycle::Live)
            .build();

        let targets = collect_push_targets(&stack).unwrap();
        assert_eq!(
            targets.len(),
            1,
            "only the local-dir daemon is queued for push"
        );
        assert_eq!(targets[0].resource_names, vec!["agent".to_string()]);
        assert_eq!(targets[0].resource_type, "daemon");
        assert_eq!(targets[0].local_image_dir, daemon_dir);

        let updates = targets[0].push_result_updates("registry.example.com/agent:tag".into());
        apply_pushed_images(&mut stack, updates);
        let agent = stack
            .resources()
            .find(|(id, _)| *id == "agent")
            .and_then(|(_, e)| e.config.downcast_ref::<Daemon>().cloned())
            .expect("agent daemon should exist");
        assert_eq!(
            agent.code,
            DaemonCode::Image {
                image: "registry.example.com/agent:tag".to_string()
            }
        );

        // An unbuilt source daemon fails fast, same as workers and containers.
        let source_daemon = Daemon::new("raw".to_string())
            .permissions("execution".to_string())
            .code(DaemonCode::Source {
                src: ".".to_string(),
                toolchain: ToolchainConfig::Rust {
                    binary_name: "raw".to_string(),
                },
            })
            .build();
        let source_stack = Stack::new("daemon-source".to_string())
            .add(source_daemon, alien_core::ResourceLifecycle::Live)
            .build();
        let error = match collect_push_targets(&source_stack) {
            Err(error) => error,
            Ok(_) => panic!("source daemon must be rejected"),
        };
        assert!(error.to_string().contains("Run 'alien build' first"));
    }

    #[test]
    fn docker_save_platform_needs_api_1_48() {
        assert!(!api_version_supports_save_platform("1.47"));
        assert!(api_version_supports_save_platform("1.48\n"));
        assert!(api_version_supports_save_platform("1.55"));
        assert!(api_version_supports_save_platform("2.0"));
        assert!(!api_version_supports_save_platform(""));
    }

    /// Exporting a target that differs from the host must save only the pulled platform; with
    /// the containerd image store a plain `docker save` also wants the host platform's content.
    /// This only reproduces the failure on the containerd image store (and passes on the
    /// classic store, where a tag holds one platform).
    #[tokio::test]
    async fn pull_and_export_of_a_non_host_platform_saves_only_that_platform() {
        if !docker_available() {
            eprintln!("Skipping: docker not available");
            return;
        }
        let (target, tarball) = if cfg!(target_arch = "aarch64") {
            (BinaryTarget::LinuxX64, "linux-x64.oci.tar")
        } else {
            (BinaryTarget::LinuxArm64, "linux-aarch64.oci.tar")
        };
        // Start from a clean store so only the requested platform is pulled.
        let rm = Command::new("docker")
            .args(["image", "rm", "-f", "alpine:3.20"])
            .output()
            .unwrap();
        assert!(
            rm.status.success() || String::from_utf8_lossy(&rm.stderr).contains("No such image"),
            "failed to remove cached image: {}",
            String::from_utf8_lossy(&rm.stderr)
        );
        let build_dir = tempdir().unwrap();
        let settings = BuildSettings {
            output_directory: build_dir.path().to_str().unwrap().to_string(),
            platform: PlatformBuildSettings::Test {},
            targets: Some(vec![target]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let dir = pull_and_export_image(
            "alpine:3.20",
            "test-cross-platform",
            toolchain::WorkloadKind::Container,
            &settings,
            build_dir.path(),
        )
        .await
        .expect("exporting a non-host platform must succeed");
        assert!(PathBuf::from(dir).join(tarball).exists());
    }

    #[tokio::test]
    async fn test_pull_and_export_alpine() {
        if !docker_available() {
            eprintln!("Skipping test_pull_and_export_alpine: docker not available");
            return;
        }

        tracing_subscriber::fmt::try_init().ok();

        let build_dir = tempdir().unwrap();
        let settings = BuildSettings {
            output_directory: build_dir.path().to_str().unwrap().to_string(),
            platform: PlatformBuildSettings::Test {},
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        // Pull alpine:latest (small, always available)
        let result = pull_and_export_image(
            "alpine:latest",
            "test-alpine",
            toolchain::WorkloadKind::Container,
            &settings,
            build_dir.path(),
        )
        .await;

        assert!(
            result.is_ok(),
            "Should successfully pull and export alpine:latest"
        );

        let image_dir = result.unwrap();
        let image_path = PathBuf::from(&image_dir);

        // Verify directory exists and has content hash
        assert!(image_path.exists(), "Image directory should exist");
        assert!(
            image_path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("test-alpine-"),
            "Directory should have content hash suffix"
        );

        // Verify OCI tarball was created
        let tarball_path = image_path.join("linux-x64.oci.tar");
        assert!(tarball_path.exists(), "OCI tarball should exist");

        // Verify tarball is valid OCI format
        let image = Image::from_tarball(&tarball_path).expect("OCI tarball should be valid");

        let metadata = image
            .get_metadata()
            .expect("Should be able to read image metadata");

        // Alpine has a CMD
        assert!(
            metadata.cmd.is_some() || metadata.entrypoint.is_some(),
            "Alpine image should have entrypoint or cmd"
        );
    }

    #[test]
    fn canceling_an_export_lock_wait_does_not_block_runtime_shutdown() {
        let key = tempfile::tempdir().expect("unique lock key");
        let key = key.path().display().to_string();
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let held = runtime
            .block_on(lock_image_export(&key, "holder"))
            .expect("hold lock");
        drop(runtime);
        let (finished, completion) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("waiter runtime");
            runtime.block_on(async move {
                let waiting = tokio::spawn(async move { lock_image_export(&key, "waiter").await });
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert!(
                    !waiting.is_finished(),
                    "the other runtime still holds the lock"
                );
                waiting.abort();
                assert!(waiting
                    .await
                    .expect_err("waiter was canceled")
                    .is_cancelled());
            });
            drop(runtime);
            finished.send(()).expect("report runtime shutdown");
        });
        let exited_while_locked = completion.recv_timeout(Duration::from_secs(3)).is_ok();
        // Release before asserting so a regressed blocking waiter can still finish cleanup.
        drop(held);
        waiter.join().expect("waiter thread");
        assert!(
            exited_while_locked,
            "a canceled lock wait must not hold runtime shutdown open"
        );
    }

    #[tokio::test]
    async fn test_pull_and_export_parallel_architectures() {
        if !docker_available() {
            eprintln!("Skipping test_pull_and_export_parallel_architectures: docker not available");
            return;
        }
        let build_dir = tempdir().unwrap();
        let settings = BuildSettings {
            output_directory: build_dir.path().to_str().unwrap().to_string(),
            platform: PlatformBuildSettings::Test {},
            targets: Some(vec![BinaryTarget::LinuxX64, BinaryTarget::LinuxArm64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let mut reversed = settings.clone();
        reversed.targets.as_mut().unwrap().reverse();

        // Both containers share a mutable Docker tag, but request opposite
        // architectures first. Every output must still match its target.
        let (first, second) = tokio::join!(
            pull_and_export_image(
                "alpine:latest",
                "parallel-first",
                toolchain::WorkloadKind::Container,
                &settings,
                build_dir.path()
            ),
            pull_and_export_image(
                "docker.io/library/alpine:latest",
                "parallel-second",
                toolchain::WorkloadKind::Container,
                &reversed,
                build_dir.path()
            ),
        );
        for result in [first, second] {
            let directory = PathBuf::from(result.expect("parallel export should succeed"));
            for (target, architecture) in [
                (BinaryTarget::LinuxX64, "amd64"),
                (BinaryTarget::LinuxArm64, "arm64"),
            ] {
                let target = target.runtime_platform_id();
                let file =
                    std::fs::File::open(directory.join(format!("{target}.oci.tar"))).unwrap();
                let mut archive = tar::Archive::new(file);
                let mut blobs = HashMap::new();
                for entry in archive.entries().unwrap() {
                    let mut entry = entry.unwrap();
                    let path = entry.path().unwrap().to_string_lossy().into_owned();
                    let mut bytes = Vec::new();
                    std::io::Read::read_to_end(&mut entry, &mut bytes).unwrap();
                    blobs.insert(path, bytes);
                }
                let index: serde_json::Value =
                    serde_json::from_slice(&blobs["index.json"]).unwrap();
                let manifest_path = index["manifests"][0]["digest"]
                    .as_str()
                    .unwrap()
                    .replace(':', "/");
                let manifest: serde_json::Value =
                    serde_json::from_slice(&blobs[&format!("blobs/{manifest_path}")]).unwrap();
                let config_path = manifest["config"]["digest"]
                    .as_str()
                    .unwrap()
                    .replace(':', "/");
                let config: serde_json::Value =
                    serde_json::from_slice(&blobs[&format!("blobs/{config_path}")]).unwrap();
                assert_eq!(config["architecture"], architecture);
                assert_eq!(config["os"], "linux");
                Image::from_tarball(directory.join(format!("{target}.oci.tar")))
                    .unwrap()
                    .get_metadata()
                    .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn test_pull_nonexistent_image_fails() {
        if !docker_available() {
            eprintln!("Skipping test_pull_nonexistent_image_fails: docker not available");
            return;
        }

        tracing_subscriber::fmt::try_init().ok();

        let build_dir = tempdir().unwrap();
        let settings = BuildSettings {
            output_directory: build_dir.path().to_str().unwrap().to_string(),
            platform: PlatformBuildSettings::Test {},
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        // Try to pull non-existent image
        let result = pull_and_export_image(
            "this-image-definitely-does-not-exist-xyz123:nonexistent",
            "test-nonexistent",
            toolchain::WorkloadKind::Container,
            &settings,
            build_dir.path(),
        )
        .await;

        // Missing registry images must fail before an artifact is produced.
        assert!(result.is_err(), "Should fail for non-existent image");
        let err = result.unwrap_err();
        let err_str = err.to_string();
        assert!(
            err_str.contains("docker pull failed") || err_str.contains("not found"),
            "Error should identify the image resolution failure: {}",
            err_str
        );
    }

    #[tokio::test]
    async fn test_pull_and_export_produces_hash() {
        if !docker_available() {
            eprintln!("Skipping test_pull_and_export_produces_hash: docker not available");
            return;
        }

        tracing_subscriber::fmt::try_init().ok();

        let build_dir = tempdir().unwrap();
        let settings = BuildSettings {
            output_directory: build_dir.path().to_str().unwrap().to_string(),
            platform: PlatformBuildSettings::Test {},
            targets: Some(vec![BinaryTarget::LinuxX64]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        // Pull alpine image
        let result = pull_and_export_image(
            "alpine:latest",
            "test-alpine",
            toolchain::WorkloadKind::Container,
            &settings,
            build_dir.path(),
        )
        .await
        .expect("Pull should succeed");

        // Verify directory name has hash suffix
        let path = PathBuf::from(&result);
        let dir_name = path.file_name().unwrap().to_str().unwrap();

        // Should be in format: test-alpine-XXXXXXXX (8 char hash)
        assert!(
            dir_name.starts_with("test-alpine-"),
            "Should have container name prefix"
        );

        let hash_part = dir_name.strip_prefix("test-alpine-").unwrap();
        assert_eq!(hash_part.len(), 8, "Hash should be 8 characters");
        assert!(
            hash_part.chars().all(|c| c.is_ascii_hexdigit()),
            "Hash should be hexadecimal"
        );

        // Verify hash is based on tarball content
        // (Pulling same tag multiple times might get different content if image updated,
        // which is exactly why we hash - to detect changes!)
        let tarball_path = path.join("linux-x64.oci.tar");
        assert!(tarball_path.exists(), "Tarball should exist");
    }

    #[test]
    fn containers_with_different_image_users_never_share_an_image() {
        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let kubernetes = BuildSettings {
            output_directory: String::new(),
            platform: PlatformBuildSettings::Kubernetes {
                base_platform: None,
            },
            targets: None,
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let opted_out = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Unrestricted,
            run_as_user: None,
            run_as_group: None,
            read_only_root_filesystem: None,
            writable_paths: vec![],
        };
        let explicit = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Restricted,
            run_as_user: Some(1000),
            ..opted_out.clone()
        };
        let plain_restricted = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Restricted,
            ..opted_out.clone()
        };
        let key = |security| DedupeKey::for_workload("src", &toolchain, &kubernetes, security);
        let restricted = key(Some(&plain_restricted));
        assert_eq!(restricted, key(Some(&plain_restricted)));
        assert_ne!(restricted, key(Some(&opted_out)));
        // An explicit runAsUser keeps the image's user, like an opt-out and like no setting at all,
        // and unlike the restricted profile without a user.
        assert_ne!(restricted, key(Some(&explicit)));
        assert_eq!(key(Some(&opted_out)), key(Some(&explicit)));
        assert_eq!(key(None), key(Some(&opted_out)));
    }

    #[test]
    fn docker_dedupe_key_distinguishes_dockerfile_target_and_build_args() {
        let settings = BuildSettings {
            output_directory: String::new(),
            platform: PlatformBuildSettings::Local {},
            targets: None,
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let key = |toolchain: ToolchainConfig| {
            DedupeKey::for_workload("src", &toolchain, &settings, None)
        };

        let default_df = key(ToolchainConfig::Docker {
            dockerfile: None,
            build_args: None,
            target: None,
        });
        let explicit_df = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile".to_string()),
            build_args: Some(HashMap::new()),
            target: None,
        });
        assert_eq!(default_df, explicit_df);

        let worker_df = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: None,
            target: None,
        });
        assert_ne!(default_df, worker_df);

        let target_a = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: None,
            target: Some("stage-a".to_string()),
        });
        let target_b = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: None,
            target: Some("stage-b".to_string()),
        });
        assert_ne!(worker_df, target_a);
        assert_ne!(target_a, target_b);

        let args_1 = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: Some(HashMap::from([
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "2".to_string()),
            ])),
            target: Some("stage-a".to_string()),
        });
        let args_1_reordered = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: Some(HashMap::from([
                ("B".to_string(), "2".to_string()),
                ("A".to_string(), "1".to_string()),
            ])),
            target: Some("stage-a".to_string()),
        });
        let args_2 = key(ToolchainConfig::Docker {
            dockerfile: Some("Dockerfile.worker".to_string()),
            build_args: Some(HashMap::from([
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "3".to_string()),
            ])),
            target: Some("stage-a".to_string()),
        });
        assert_eq!(args_1, args_1_reordered);
        assert_ne!(target_a, args_1);
        assert_ne!(args_1, args_2);
    }

    #[tokio::test]
    async fn build_stack_deduplicates_identical_docker_workers() {
        if !docker_available() {
            eprintln!(
                "Skipping build_stack_deduplicates_identical_docker_workers: docker not available"
            );
            return;
        }

        let src = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("app-a"), b"worker-a").unwrap();
        std::fs::write(src.path().join("app-b"), b"worker-b").unwrap();
        std::fs::write(
            src.path().join("Dockerfile.worker"),
            "FROM scratch AS stage-a\nARG MODE=default\nCOPY app-a /app\nCMD [\"/app\"]\n\
             FROM scratch AS stage-b\nCOPY app-b /app\nCMD [\"/app\"]\n",
        )
        .unwrap();

        let src_str = src.path().to_string_lossy().into_owned();
        let make_worker = |id: &str, target: &str, build_args: Option<HashMap<String, String>>| {
            Worker::new(id.to_string())
                .permissions(id.to_string())
                .code(WorkerCode::Source {
                    src: src_str.clone(),
                    toolchain: ToolchainConfig::Docker {
                        dockerfile: Some("Dockerfile.worker".to_string()),
                        build_args,
                        target: Some(target.to_string()),
                    },
                })
                .build()
        };

        // Add shared workers in non-alphabetical order to also prove deterministic representative selection.
        let mut stack = Stack::new("worker-dedupe".to_string())
            .add(
                make_worker("closer", "stage-a", None),
                alien_core::ResourceLifecycle::Live,
            )
            .add(
                make_worker("alerts", "stage-a", None),
                alien_core::ResourceLifecycle::Live,
            )
            .add(
                make_worker("batches", "stage-a", None),
                alien_core::ResourceLifecycle::Live,
            )
            .add(
                make_worker("distinct-target", "stage-b", None),
                alien_core::ResourceLifecycle::Live,
            )
            .add(
                make_worker(
                    "distinct-arg",
                    "stage-a",
                    Some(HashMap::from([("MODE".to_string(), "custom".to_string())])),
                ),
                alien_core::ResourceLifecycle::Live,
            )
            .build();
        for id in [
            "closer",
            "alerts",
            "batches",
            "distinct-target",
            "distinct-arg",
        ] {
            stack.permissions.profiles.insert(
                id.to_string(),
                alien_core::permissions::PermissionProfile::new(),
            );
        }

        let settings = BuildSettings {
            output_directory: output.path().to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Local {},
            targets: Some(vec![BinaryTarget::linux_container_target()]),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let built = build_stack(stack, &settings)
            .await
            .expect("stack build should succeed");

        let images: HashMap<String, String> = built
            .resources()
            .filter_map(|(id, entry)| {
                entry
                    .config
                    .downcast_ref::<Worker>()
                    .and_then(|worker| match &worker.code {
                        WorkerCode::Image { image } => Some((id.clone(), image.clone())),
                        WorkerCode::Source { .. } => None,
                    })
            })
            .collect();

        assert_eq!(images.len(), 5);
        let shared = &images["alerts"];
        assert_eq!(&images["batches"], shared);
        assert_eq!(&images["closer"], shared);
        assert!(
            Path::new(shared)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("alerts-"),
            "representative should be deterministic (alerts-*), got {shared}"
        );
        assert_ne!(&images["distinct-target"], shared);
        assert_ne!(&images["distinct-arg"], shared);
        assert_ne!(&images["distinct-target"], &images["distinct-arg"]);

        // Only 3 image directories should be materialized on disk (not 5).
        let build_dirs: Vec<_> = std::fs::read_dir(output.path().join("build/local"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect();
        assert_eq!(
            build_dirs.len(),
            3,
            "expected 3 artifact dirs, got {build_dirs:?}"
        );

        // Push target collection groups the 3 shared workers into a single push.
        let push_targets = collect_push_targets(&built).unwrap();
        assert_eq!(push_targets.len(), 3);
        let shared_push = push_targets
            .iter()
            .find(|target| target.local_image_dir == Path::new(shared))
            .expect("shared worker push target");
        let mut shared_names = shared_push.resource_names.clone();
        shared_names.sort();
        assert_eq!(shared_names, vec!["alerts", "batches", "closer"]);
    }

    #[test]
    fn only_restricted_kubernetes_workloads_get_the_unprivileged_user() {
        let settings = |platform| BuildSettings {
            output_directory: String::new(),
            platform,
            targets: None,
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let kubernetes = settings(PlatformBuildSettings::Kubernetes {
            base_platform: None,
        });
        let opted_out = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Unrestricted,
            run_as_user: None,
            run_as_group: None,
            read_only_root_filesystem: None,
            writable_paths: vec![],
        };
        let restricted = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Restricted,
            ..opted_out.clone()
        };
        // Without a security setting the image keeps its own user, as before the profile existed.
        assert_eq!(kubernetes_image_user(&kubernetes, None), None);
        assert_eq!(
            kubernetes_image_user(&kubernetes, Some(&restricted)),
            Some("65532:65532")
        );
        assert_eq!(kubernetes_image_user(&kubernetes, Some(&opted_out)), None);
        let explicit = alien_core::ContainerSecurity {
            profile: alien_core::ContainerSecurityProfile::Restricted,
            run_as_user: Some(1000),
            ..opted_out.clone()
        };
        assert_eq!(kubernetes_image_user(&kubernetes, Some(&explicit)), None);
        for other in [
            PlatformBuildSettings::Gcp {},
            PlatformBuildSettings::Azure {},
        ] {
            assert_eq!(
                kubernetes_image_user(&settings(other), Some(&restricted)),
                None
            );
        }
        // The same source built with and without the user is a different artifact.
        let key = "abc".to_string();
        assert_eq!(with_image_user(key.clone(), None), key);
        assert_ne!(with_image_user(key.clone(), Some("65532:65532")), key);
    }

    /// `alien release` reuses a pushed image by the artifact's directory name, and GCP pushes a
    /// sandbox with the agent layered on. Folding the agent into both the cache key and the name
    /// is what makes a new agent a new push, even when the rebuilt base is byte-identical.
    #[tokio::test]
    async fn a_gcp_sandbox_artifact_is_keyed_and_named_by_its_layered_agent() {
        let src_dir = tempdir().unwrap();
        std::fs::write(src_dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let docker = ToolchainConfig::Docker {
            dockerfile: None,
            build_args: None,
            target: None,
        };
        let targets = vec![BinaryTarget::LinuxX64];
        let gcp = BuildSettings {
            output_directory: src_dir.path().join("out").to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Gcp {},
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let azure = BuildSettings {
            platform: PlatformBuildSettings::Azure {},
            ..gcp.clone()
        };
        let sandbox = crate::toolchain::WorkloadKind::SandboxBase;
        let container = crate::toolchain::WorkloadKind::Container;
        let src = src_dir.path().to_str().unwrap();

        assert_ne!(
            compute_source_artifact_cache_key(src, &docker, &gcp, &targets, sandbox)
                .await
                .unwrap(),
            compute_source_artifact_cache_key(src, &docker, &azure, &targets, sandbox)
                .await
                .unwrap(),
            "the GCP sandbox artifact folds in the agent its release layers on"
        );
        assert_eq!(
            compute_source_artifact_cache_key(src, &docker, &gcp, &targets, container)
                .await
                .unwrap(),
            compute_source_artifact_cache_key(src, &docker, &azure, &targets, container)
                .await
                .unwrap(),
            "nothing is layered onto other GCP artifacts"
        );

        let agent = layered_sandbox_agent(&gcp, sandbox);
        assert_eq!(
            agent,
            Some(format!("gcp:{}", gcp_sandbox_image::sandbox_agent_image()))
        );
        assert_eq!(
            layered_sandbox_agent(&azure, sandbox),
            Some(format!(
                "azure:{}",
                gcp_sandbox_image::sandbox_agent_image()
            ))
        );
        assert_eq!(layered_sandbox_agent(&gcp, container), None);
        let tarballs = || "tarballs".to_string();
        assert_ne!(
            artifact_hash(tarballs(), Some("registry.example.com/agent:v1")),
            artifact_hash(tarballs(), Some("registry.example.com/agent:v2")),
            "identical tarballs under a new agent get a new name"
        );
        assert_ne!(artifact_hash(tarballs(), agent.as_deref()), tarballs());
        assert_eq!(
            artifact_hash(tarballs(), None),
            tarballs(),
            "an artifact nothing is layered onto keeps its content hash"
        );
        assert_eq!(
            sandbox_image_hash(tarballs(), Platform::Gcp),
            artifact_hash(tarballs(), agent.as_deref())
        );
        // AWS layers the agent at release too, so a new agent renames its artifact as well, and
        // no two clouds share one: each layers its own contract onto the base.
        for platform in [Platform::Aws, Platform::Azure, Platform::Gcp] {
            assert_ne!(sandbox_image_hash(tarballs(), platform), tarballs());
        }
        assert_ne!(
            sandbox_image_hash(tarballs(), Platform::Azure),
            sandbox_image_hash(tarballs(), Platform::Gcp)
        );
        assert_ne!(
            sandbox_image_hash(tarballs(), Platform::Aws),
            sandbox_image_hash(tarballs(), Platform::Gcp)
        );
    }

    #[tokio::test]
    async fn docker_artifact_cache_ignores_build_arg_order_but_tracks_values() {
        let source = tempdir().unwrap();
        std::fs::write(source.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        let targets = vec![BinaryTarget::LinuxArm64];
        let settings = BuildSettings {
            output_directory: source.path().join("out").to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let mut previous = None;
        for index in 0..17 {
            let config = ToolchainConfig::Docker {
                dockerfile: None,
                target: None,
                build_args: Some(HashMap::from([
                    ("CACHE".to_string(), "shared".to_string()),
                    (
                        "MODE".to_string(),
                        if index == 16 { "debug" } else { "release" }.to_string(),
                    ),
                    ("TARGET".to_string(), "linux".to_string()),
                ])),
            };
            let key = compute_source_artifact_cache_key(
                source.path().to_str().unwrap(),
                &config,
                &settings,
                &targets,
                crate::toolchain::WorkloadKind::Container,
            )
            .await
            .unwrap();
            if let Some(previous) = &previous {
                if index == 16 {
                    assert_ne!(&key, previous);
                } else {
                    assert_eq!(&key, previous);
                }
            }
            previous = Some(key);
        }
    }

    #[tokio::test]
    async fn source_artifact_cache_key_is_shared_for_equivalent_cloud_builds() {
        let src_dir = tempdir().unwrap();
        std::fs::create_dir_all(src_dir.path().join("src")).unwrap();
        std::fs::write(
            src_dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(src_dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let targets = vec![BinaryTarget::LinuxX64];
        let gcp = BuildSettings {
            output_directory: src_dir.path().join("out").to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Gcp {},
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: Some("registry.example.com/base:tag".to_string()),
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };
        let azure = BuildSettings {
            platform: PlatformBuildSettings::Azure {},
            override_base_image: Some("registry.example.com/base:other-tag".to_string()),
            ..gcp.clone()
        };

        let gcp_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &gcp,
            &targets,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();
        let azure_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &azure,
            &targets,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();

        assert_eq!(
            gcp_key, azure_key,
            "direct workloads must ignore the Worker runtime-base override"
        );
        let gcp_daemon_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &gcp,
            &targets,
            crate::toolchain::WorkloadKind::Daemon,
        )
        .await
        .unwrap();
        let azure_daemon_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &azure,
            &targets,
            crate::toolchain::WorkloadKind::Daemon,
        )
        .await
        .unwrap();
        assert_eq!(
            gcp_daemon_key, azure_daemon_key,
            "Daemon artifacts must ignore the Worker runtime-base override"
        );

        let gcp_worker_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &gcp,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        let azure_worker_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &azure,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        assert_ne!(
            gcp_worker_key, azure_worker_key,
            "Worker artifacts must include their runtime base in the cache key"
        );

        let docker_toolchain = ToolchainConfig::Docker {
            dockerfile: None,
            build_args: None,
            target: None,
        };
        let gcp_docker_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &docker_toolchain,
            &gcp,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        let azure_docker_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &docker_toolchain,
            &azure,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        assert_eq!(
            gcp_docker_key, azure_docker_key,
            "Dockerfile builds own their base and must ignore the source Worker override"
        );

        let local_a = BuildSettings {
            platform: PlatformBuildSettings::Local {},
            ..gcp
        };
        let local_b = BuildSettings {
            platform: PlatformBuildSettings::Local {},
            ..azure
        };
        let local_a_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &local_a,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        let local_b_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &local_b,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        assert_eq!(
            local_a_key, local_b_key,
            "Local Workers run from scratch and must ignore the cloud runtime base"
        );
    }

    #[tokio::test]
    async fn typescript_cache_key_includes_addon_reached_transitively_through_sdk() {
        let workspace = tempdir().unwrap();
        let app = workspace.path().join("app");
        let sdk = app.join("node_modules").join("@alienplatform").join("sdk");
        let bindings = sdk
            .join("node_modules")
            .join("@alienplatform")
            .join("bindings");
        let addon_dir = workspace.path().join("crates").join("alien-bindings-node");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir_all(sdk.join("dist")).unwrap();
        std::fs::create_dir_all(bindings.join("dist")).unwrap();
        std::fs::create_dir_all(&addon_dir).unwrap();
        std::fs::write(app.join("src/index.ts"), "console.log('app')\n").unwrap();
        std::fs::write(sdk.join("dist/index.js"), "export {}\n").unwrap();
        std::fs::write(bindings.join("dist/native.js"), "export {}\n").unwrap();

        let addon = addon_dir.join("alien-bindings-node.linux-arm64-gnu.node");
        std::fs::write(&addon, b"first-addon").unwrap();

        let toolchain = ToolchainConfig::TypeScript {
            binary_name: Some("app".to_string()),
        };
        let targets = vec![BinaryTarget::LinuxArm64];
        let settings = BuildSettings {
            output_directory: workspace.path().join("out").to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let first = compute_source_artifact_cache_key(
            app.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        std::fs::write(&addon, b"second-addon").unwrap();
        let second = compute_source_artifact_cache_key(
            app.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();

        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn typescript_cache_key_includes_transitive_linked_dependencies() {
        let workspace = tempdir().unwrap();
        let app = workspace.path().join("app");
        let library = workspace.path().join("library");
        let shared = workspace.path().join("shared");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir_all(library.join("src")).unwrap();
        std::fs::create_dir_all(shared.join("src")).unwrap();
        std::fs::write(
            app.join("package.json"),
            r#"{"dependencies":{"library":"link:../library"}}"#,
        )
        .unwrap();
        std::fs::write(
            library.join("package.json"),
            r#"{"dependencies":{"shared":"file:../shared"}}"#,
        )
        .unwrap();
        std::fs::write(shared.join("package.json"), r#"{"name":"shared"}"#).unwrap();
        std::fs::write(app.join("src/index.ts"), "import 'library';\n").unwrap();
        std::fs::write(library.join("src/index.ts"), "import 'shared';\n").unwrap();
        std::fs::write(shared.join("src/index.ts"), "export const value = 1;\n").unwrap();

        let toolchain = ToolchainConfig::TypeScript {
            binary_name: Some("app".to_string()),
        };
        let targets = vec![BinaryTarget::LinuxArm64];
        let settings = BuildSettings {
            output_directory: workspace.path().join("out").to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let first = compute_source_artifact_cache_key(
            app.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();
        std::fs::write(shared.join("src/index.ts"), "export const value = 2;\n").unwrap();
        let second = compute_source_artifact_cache_key(
            app.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Worker,
        )
        .await
        .unwrap();

        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn rust_source_artifact_cache_key_includes_local_path_dependencies() {
        let workspace_dir = tempdir().unwrap();
        let app_dir = workspace_dir.path().join("app");
        let dep_dir = workspace_dir.path().join("dep");
        std::fs::create_dir_all(app_dir.join("src")).unwrap();
        std::fs::create_dir_all(dep_dir.join("src")).unwrap();
        std::fs::write(
            workspace_dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\", \"dep\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            app_dir.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ndep = { path = \"../dep\" }\n",
        )
        .unwrap();
        std::fs::write(app_dir.join("src/main.rs"), "fn main() { dep::value(); }\n").unwrap();
        std::fs::write(
            dep_dir.join("Cargo.toml"),
            "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dep_dir.join("src/lib.rs"), "pub fn value() -> u32 { 1 }\n").unwrap();

        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let targets = vec![BinaryTarget::LinuxX64];
        let settings = BuildSettings {
            output_directory: workspace_dir
                .path()
                .join("out")
                .to_string_lossy()
                .into_owned(),
            platform: PlatformBuildSettings::Gcp {},
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let first_key = compute_source_artifact_cache_key(
            app_dir.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();

        std::fs::write(dep_dir.join("src/lib.rs"), "pub fn value() -> u32 { 2 }\n").unwrap();

        let second_key = compute_source_artifact_cache_key(
            app_dir.to_str().unwrap(),
            &toolchain,
            &settings,
            &targets,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();

        assert_ne!(first_key, second_key);
    }

    #[tokio::test]
    async fn rust_source_artifact_cache_key_includes_workspace_toolchain_files() {
        // Toolchain files live at the workspace root, not inside the member's
        // package directory, so this must use a real `[workspace]` layout —
        // otherwise package_dir == workspace_root and hash_source_directory
        // picks the files up as ordinary source, masking a broken/deleted
        // workspace-root hashing loop.
        let workspace_dir = tempdir().unwrap();
        let app_dir = workspace_dir.path().join("app");
        std::fs::create_dir_all(app_dir.join("src")).unwrap();
        std::fs::write(
            workspace_dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
        )
        .unwrap();
        std::fs::write(
            app_dir.join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(app_dir.join("src/main.rs"), "fn main() {}\n").unwrap();

        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let targets = vec![BinaryTarget::LinuxX64];
        let settings = BuildSettings {
            output_directory: workspace_dir
                .path()
                .join("out")
                .to_string_lossy()
                .into_owned(),
            platform: PlatformBuildSettings::Gcp {},
            targets: Some(targets.clone()),
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        };

        let key = |dir: &Path| {
            let dir = dir.to_str().unwrap().to_string();
            let toolchain = toolchain.clone();
            let settings = settings.clone();
            let targets = targets.clone();
            async move {
                compute_source_artifact_cache_key(
                    &dir,
                    &toolchain,
                    &settings,
                    &targets,
                    crate::toolchain::WorkloadKind::Container,
                )
                .await
                .unwrap()
            }
        };

        let without_toolchain_file = key(&app_dir).await;

        std::fs::write(
            workspace_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.84.0\"\n",
        )
        .unwrap();
        let with_pinned_toolchain = key(&app_dir).await;
        assert_ne!(
            without_toolchain_file, with_pinned_toolchain,
            "pinning the compiler via a workspace-root rust-toolchain.toml must invalidate the artifact cache key"
        );

        std::fs::write(
            workspace_dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.85.0\"\n",
        )
        .unwrap();
        let with_changed_toolchain = key(&app_dir).await;
        assert_ne!(
            with_pinned_toolchain, with_changed_toolchain,
            "changing the content of the workspace-root rust-toolchain.toml must invalidate the artifact cache key"
        );

        std::fs::create_dir_all(workspace_dir.path().join(".cargo")).unwrap();
        std::fs::write(
            workspace_dir.path().join(".cargo/config.toml"),
            "[build]\nrustflags = [\"-C\", \"target-cpu=native\"]\n",
        )
        .unwrap();
        let with_cargo_config = key(&app_dir).await;
        assert_ne!(
            with_changed_toolchain, with_cargo_config,
            "changing rustflags via workspace-root .cargo/config.toml must invalidate the artifact cache key"
        );
    }

    #[tokio::test]
    async fn source_artifact_cache_key_differs_across_target_triples() {
        let src_dir = tempdir().unwrap();
        std::fs::create_dir_all(src_dir.path().join("src")).unwrap();
        std::fs::write(
            src_dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(src_dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let key_for = |targets: Vec<BinaryTarget>| {
            let dir = src_dir.path().to_str().unwrap().to_string();
            let out = src_dir.path().join("out").to_string_lossy().into_owned();
            let toolchain = toolchain.clone();
            async move {
                let settings = BuildSettings {
                    output_directory: out,
                    platform: PlatformBuildSettings::Gcp {},
                    targets: Some(targets.clone()),
                    cache_url: None,
                    override_base_image: None,
                    debug_mode: false,
                    rebuild: false,
                    pull_base_images: false,
                    require_pinned_base_images: false,
                };
                compute_source_artifact_cache_key(
                    &dir,
                    &toolchain,
                    &settings,
                    &targets,
                    crate::toolchain::WorkloadKind::Container,
                )
                .await
                .unwrap()
            }
        };

        let x64_key = key_for(vec![BinaryTarget::LinuxX64]).await;
        let arm64_key = key_for(vec![BinaryTarget::LinuxArm64]).await;
        assert_ne!(
            x64_key, arm64_key,
            "different target triples must not share build artifacts"
        );
    }

    /// Reuse invariant, end to end at the cache layer: after one platform's build
    /// produces artifacts, an equivalent-target build for another platform finds
    /// them (one build total), while a build for a different triple misses even
    /// though the tarball file exists (two builds total).
    #[tokio::test]
    async fn equivalent_platform_build_reuses_artifact_but_differing_triple_rebuilds() {
        let src_dir = tempdir().unwrap();
        std::fs::create_dir_all(src_dir.path().join("src")).unwrap();
        std::fs::write(
            src_dir.path().join("Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(src_dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();

        let toolchain = ToolchainConfig::Rust {
            binary_name: "app".to_string(),
        };
        let out_root = tempdir().unwrap();
        let settings_for =
            |platform: PlatformBuildSettings, targets: &[BinaryTarget]| BuildSettings {
                output_directory: out_root.path().to_string_lossy().into_owned(),
                platform,
                targets: Some(targets.to_vec()),
                cache_url: None,
                override_base_image: None,
                debug_mode: false,
                rebuild: false,
                pull_base_images: false,
                require_pinned_base_images: false,
            };
        let x64 = vec![BinaryTarget::LinuxX64];
        let arm64 = vec![BinaryTarget::LinuxArm64];

        // "First build" (gcp, linux-x64): produce the hashed artifact directory
        // exactly as build_resource finalizes it.
        let gcp_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &settings_for(PlatformBuildSettings::Gcp {}, &x64),
            &x64,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();
        let gcp_dir = out_root.path().join("build").join("gcp");
        let artifact_dir = gcp_dir.join("app-12345678");
        fs::create_dir_all(&artifact_dir).await.unwrap();
        fs::write(artifact_dir.join("linux-x64.oci.tar"), b"oci")
            .await
            .unwrap();
        // Also stage an arm64 tarball so the differing-triple case below is
        // decided by the cache key, not by a missing target file.
        fs::write(artifact_dir.join("linux-arm64.oci.tar"), b"oci")
            .await
            .unwrap();
        write_artifact_cache_metadata(&artifact_dir, &gcp_key)
            .await
            .unwrap();

        // "Second build" (azure, same source, same linux-x64 target): the key
        // matches and the sibling-platform lookup finds the gcp artifacts, so
        // no second compile happens.
        let azure_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &settings_for(PlatformBuildSettings::Azure {}, &x64),
            &x64,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();
        assert_eq!(gcp_key, azure_key, "equivalent platforms must share keys");

        let azure_dir = out_root.path().join("build").join("azure");
        fs::create_dir_all(&azure_dir).await.unwrap();
        let reused = find_cached_artifact_dir(&azure_dir, "app", &x64, &azure_key)
            .await
            .unwrap();
        assert_eq!(
            reused,
            Some(artifact_dir.clone()),
            "same inputs + equivalent targets must reuse the one built artifact"
        );

        // "Third build" (aws, linux-arm64): the tarball file exists, but the
        // key differs, so the lookup misses and a real build would run.
        let aws_key = compute_source_artifact_cache_key(
            src_dir.path().to_str().unwrap(),
            &toolchain,
            &settings_for(
                PlatformBuildSettings::Aws {
                    managing_account_id: None,
                },
                &arm64,
            ),
            &arm64,
            crate::toolchain::WorkloadKind::Container,
        )
        .await
        .unwrap();
        assert_ne!(gcp_key, aws_key);

        let aws_dir = out_root.path().join("build").join("aws");
        fs::create_dir_all(&aws_dir).await.unwrap();
        let miss = find_cached_artifact_dir(&aws_dir, "app", &arm64, &aws_key)
            .await
            .unwrap();
        assert_eq!(miss, None, "a differing triple must trigger its own build");
    }

    #[tokio::test]
    async fn artifact_cache_lookup_reuses_sibling_platform_directory() {
        let temp_root = tempdir().unwrap();
        let build_root = temp_root.path().join("build");
        let gcp_dir = build_root.join("gcp");
        let azure_dir = build_root.join("azure");
        let cached_dir = gcp_dir.join("alien-manager-abcdef12");

        fs::create_dir_all(&cached_dir).await.unwrap();
        fs::create_dir_all(&azure_dir).await.unwrap();
        fs::write(cached_dir.join("linux-x64.oci.tar"), b"oci")
            .await
            .unwrap();
        write_artifact_cache_metadata(&cached_dir, "cache-key")
            .await
            .unwrap();

        let found = find_cached_artifact_dir(
            &azure_dir,
            "alien-manager",
            &[BinaryTarget::LinuxX64],
            "cache-key",
        )
        .await
        .unwrap();

        assert_eq!(found, Some(cached_dir));
    }

    #[tokio::test]
    async fn finalize_artifact_dir_reuses_existing_final_directory() {
        let temp_root = tempdir().unwrap();
        let temp_dir = temp_root.path().join(".agent-tmp-1234");
        let final_dir = temp_root.path().join("agent-abcdef12");

        fs::create_dir_all(&temp_dir).await.unwrap();
        fs::write(temp_dir.join("linux-x64.oci.tar"), b"new-build")
            .await
            .unwrap();

        fs::create_dir_all(&final_dir).await.unwrap();
        fs::write(final_dir.join("linux-x64.oci.tar"), b"existing-build")
            .await
            .unwrap();

        let resolved = finalize_artifact_dir(&temp_dir, &final_dir, "build")
            .await
            .unwrap();

        assert_eq!(resolved, final_dir.to_string_lossy());
        assert!(final_dir.exists());
        assert!(!temp_dir.exists());
        assert_eq!(
            fs::read(final_dir.join("linux-x64.oci.tar")).await.unwrap(),
            b"existing-build"
        );
    }

    #[test]
    fn temp_artifact_dir_is_hidden_and_unique() {
        let build_output_dir = PathBuf::from("/tmp/build-output");

        let first = temp_artifact_dir(&build_output_dir, "agent");
        let second = temp_artifact_dir(&build_output_dir, "agent");

        assert_ne!(first, second);
        assert_eq!(first.parent().unwrap(), build_output_dir.as_path());
        assert!(first
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".agent-tmp-"));
        assert!(second
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with(".agent-tmp-"));
    }

    /// End-to-end: build two arches into one resource dir, push, and assert the pushed tag
    /// resolves to a real multi-arch manifest list (not a single overwritten arch).
    /// Gated on docker + a local registry (`docker run -d -p 5050:5000 registry:2`).
    #[tokio::test]
    async fn multiarch_push_produces_manifest_list() {
        use crate::toolchain::{docker::DockerToolchain, Toolchain, ToolchainContext};

        const REGISTRY: &str = "localhost:5050";
        if !docker_available() {
            eprintln!("Skipping multiarch_push_produces_manifest_list: docker not available");
            return;
        }
        if !registry_available(&format!("http://{REGISTRY}")).await {
            eprintln!(
                "Skipping multiarch_push_produces_manifest_list: no registry at {REGISTRY} (run: docker run -d -p 5050:5000 registry:2)"
            );
            return;
        }

        let src = tempfile::tempdir().unwrap();
        let build_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("Dockerfile"),
            "FROM alpine:latest\nCMD [\"echo\", \"hi\"]\n",
        )
        .unwrap();

        // Build both linux arches into the same resource dir.
        for target in [BinaryTarget::LinuxArm64, BinaryTarget::LinuxX64] {
            let toolchain = DockerToolchain {
                dockerfile: None,
                build_args: None,
                target: None,
            };
            let context = ToolchainContext {
                src_dir: src.path().to_path_buf(),
                build_dir: build_dir.path().to_path_buf(),
                cache_store: None,
                cache_prefix: "test".to_string(),
                build_target: target,
                runtime_platform_name: "aws".to_string(),
                debug_mode: false,
                pull_base_images: false,
                workload: crate::toolchain::WorkloadKind::Container,
            };
            toolchain
                .build(&context)
                .await
                .expect("docker build should succeed");
        }
        assert!(build_dir.path().join("linux-aarch64.oci.tar").exists());
        assert!(build_dir.path().join("linux-x64.oci.tar").exists());

        let container = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: build_dir.path().to_string_lossy().into_owned(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "0.5".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "512Mi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("web".to_string())
            .build();
        let stack = Stack::new("multiarch-test".to_string())
            .add(container, alien_core::ResourceLifecycle::Live)
            .build();

        let push_settings = PushSettings {
            repository: format!("{REGISTRY}/alien-multiarch-test"),
            destination_label: None,
            options: dockdash::PushOptions {
                auth: dockdash::RegistryAuth::Anonymous,
                protocol: dockdash::ClientProtocol::Http,
                ..Default::default()
            },
        };

        let pushed = push_stack(stack, Platform::Aws, &push_settings)
            .await
            .expect("push should succeed");

        let image_uri = pushed
            .resources()
            .filter_map(|(_, entry)| entry.config.downcast_ref::<Container>())
            .find_map(|c| match &c.code {
                ContainerCode::Image { image } => Some(image.clone()),
                _ => None,
            })
            .expect("container should carry a pushed image URI");
        assert!(
            image_uri.contains(REGISTRY),
            "expected a registry URI, got {image_uri}"
        );

        // The pushed tag must resolve to an image index with both linux arches.
        let client = OciClient::new(OciClientConfig {
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        });
        let reference = Reference::try_from(image_uri.as_str()).unwrap();
        let (bytes, _digest) = client
            .pull_manifest_raw(
                &reference,
                &dockdash::RegistryAuth::Anonymous,
                &[
                    OCI_IMAGE_INDEX_MEDIA_TYPE,
                    "application/vnd.docker.distribution.manifest.list.v2+json",
                ],
            )
            .await
            .expect("should pull a manifest list");
        let index: OciImageIndex =
            serde_json::from_slice(&bytes).expect("pushed tag should be an image index");
        let mut platforms: Vec<(String, String)> = index
            .manifests
            .iter()
            .filter_map(|m| {
                m.platform
                    .as_ref()
                    .map(|p| (p.os.clone(), p.architecture.clone()))
            })
            .collect();
        platforms.sort();
        assert_eq!(
            platforms,
            vec![
                ("linux".to_string(), "amd64".to_string()),
                ("linux".to_string(), "arm64".to_string()),
            ],
            "pushed tag must be a real multi-arch index"
        );
    }

    /// End-to-end: build a single arch into a resource dir, push, and assert the pushed tag
    /// resolves to a plain image manifest (not an index). This is the path every current
    /// single-platform release (aws/gcp/azure) takes, so the direct branch must stay intact.
    /// Gated on docker + a local registry (`docker run -d -p 5050:5000 registry:2`).
    #[tokio::test]
    async fn singlearch_push_produces_single_manifest() {
        use crate::toolchain::{docker::DockerToolchain, Toolchain, ToolchainContext};

        const REGISTRY: &str = "localhost:5050";
        if !docker_available() {
            eprintln!("Skipping singlearch_push_produces_single_manifest: docker not available");
            return;
        }
        if !registry_available(&format!("http://{REGISTRY}")).await {
            eprintln!(
                "Skipping singlearch_push_produces_single_manifest: no registry at {REGISTRY} (run: docker run -d -p 5050:5000 registry:2)"
            );
            return;
        }

        let src = tempfile::tempdir().unwrap();
        let build_dir = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("Dockerfile"),
            "FROM alpine:latest\nCMD [\"echo\", \"hi\"]\n",
        )
        .unwrap();

        // Build a single linux arch into the resource dir.
        let toolchain = DockerToolchain {
            dockerfile: None,
            build_args: None,
            target: None,
        };
        let context = ToolchainContext {
            src_dir: src.path().to_path_buf(),
            build_dir: build_dir.path().to_path_buf(),
            cache_store: None,
            cache_prefix: "test".to_string(),
            build_target: BinaryTarget::LinuxArm64,
            runtime_platform_name: "aws".to_string(),
            debug_mode: false,
            pull_base_images: false,
            workload: crate::toolchain::WorkloadKind::Container,
        };
        toolchain
            .build(&context)
            .await
            .expect("docker build should succeed");
        assert!(build_dir.path().join("linux-aarch64.oci.tar").exists());

        let container = Container::new("web".to_string())
            .code(ContainerCode::Image {
                image: build_dir.path().to_string_lossy().into_owned(),
            })
            .cpu(alien_core::ResourceSpec {
                min: "0.5".to_string(),
                desired: "1".to_string(),
            })
            .memory(alien_core::ResourceSpec {
                min: "512Mi".to_string(),
                desired: "1Gi".to_string(),
            })
            .permissions("web".to_string())
            .build();
        let stack = Stack::new("singlearch-test".to_string())
            .add(container, alien_core::ResourceLifecycle::Live)
            .build();

        let push_settings = PushSettings {
            repository: format!("{REGISTRY}/alien-singlearch-test"),
            destination_label: None,
            options: dockdash::PushOptions {
                auth: dockdash::RegistryAuth::Anonymous,
                protocol: dockdash::ClientProtocol::Http,
                ..Default::default()
            },
        };

        let pushed = push_stack(stack, Platform::Aws, &push_settings)
            .await
            .expect("push should succeed");

        let image_uri = pushed
            .resources()
            .filter_map(|(_, entry)| entry.config.downcast_ref::<Container>())
            .find_map(|c| match &c.code {
                ContainerCode::Image { image } => Some(image.clone()),
                _ => None,
            })
            .expect("container should carry a pushed image URI");
        assert!(
            image_uri.contains(REGISTRY),
            "expected a registry URI, got {image_uri}"
        );

        // The pushed tag must resolve to a plain image manifest, NOT an index: it has a
        // `config` descriptor and no `manifests` array.
        let client = OciClient::new(OciClientConfig {
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        });
        let reference = Reference::try_from(image_uri.as_str()).unwrap();
        let (bytes, _digest) = client
            .pull_manifest_raw(
                &reference,
                &dockdash::RegistryAuth::Anonymous,
                &[OCI_IMAGE_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE],
            )
            .await
            .expect("should pull a manifest");
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).expect("pushed tag should be valid JSON");
        assert!(
            value.get("config").is_some(),
            "single-arch push must produce an image manifest with a config descriptor, got: {value}"
        );
        assert!(
            value.get("manifests").is_none(),
            "single-arch push must not produce a manifest index, got: {value}"
        );
    }

    /// End-to-end seam: build two arches into two separate partial outputs (one per native
    /// runner), run `merge_build_outputs` to combine them, load the merged stack exactly as
    /// the release path does (deserialize stack.json), then push — asserting the merged dir
    /// resolves to a real multi-arch index. This exercises the merge→load→push chain as one
    /// flow, not as independent halves. Gated on docker + a local registry.
    #[tokio::test]
    async fn merge_then_push_produces_manifest_list() {
        use crate::toolchain::{docker::DockerToolchain, Toolchain, ToolchainContext};

        const REGISTRY: &str = "localhost:5050";
        if !docker_available() {
            eprintln!("Skipping merge_then_push_produces_manifest_list: docker not available");
            return;
        }
        if !registry_available(&format!("http://{REGISTRY}")).await {
            eprintln!(
                "Skipping merge_then_push_produces_manifest_list: no registry at {REGISTRY} (run: docker run -d -p 5050:5000 registry:2)"
            );
            return;
        }

        let src = tempfile::tempdir().unwrap();
        let input_root = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(
            src.path().join("Dockerfile"),
            "FROM alpine:latest\nCMD [\"echo\", \"hi\"]\n",
        )
        .unwrap();

        // Build each arch into its own partial: <input>/<partial>/build/aws/<dir>/<tarball>,
        // with a stack.json whose code.image is that partial's absolute artifact dir — the
        // exact shape a native-runner `alien build --output-dir` upload produces.
        for (partial, target, dir_name) in [
            ("arm", BinaryTarget::LinuxArm64, "web-aaaa1111"),
            ("x64", BinaryTarget::LinuxX64, "web-bbbb2222"),
        ] {
            let platform_dir = input_root.path().join(partial).join("build").join("aws");
            let artifact_dir = platform_dir.join(dir_name);
            std::fs::create_dir_all(&artifact_dir).unwrap();

            let toolchain = DockerToolchain {
                dockerfile: None,
                build_args: None,
                target: None,
            };
            let context = ToolchainContext {
                src_dir: src.path().to_path_buf(),
                build_dir: artifact_dir.clone(),
                cache_store: None,
                cache_prefix: "test".to_string(),
                build_target: target,
                runtime_platform_name: "aws".to_string(),
                debug_mode: false,
                pull_base_images: false,
                workload: crate::toolchain::WorkloadKind::Container,
            };
            toolchain
                .build(&context)
                .await
                .expect("docker build should succeed");

            let image = artifact_dir
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let container = Container::new("web".to_string())
                .code(ContainerCode::Image { image })
                .cpu(alien_core::ResourceSpec {
                    min: "0.5".to_string(),
                    desired: "1".to_string(),
                })
                .memory(alien_core::ResourceSpec {
                    min: "512Mi".to_string(),
                    desired: "1Gi".to_string(),
                })
                .permissions("web".to_string())
                .build();
            let stack = Stack::new("merge-push-test".to_string())
                .add(container, alien_core::ResourceLifecycle::Live)
                .build();
            std::fs::write(
                platform_dir.join("stack.json"),
                serde_json::to_string_pretty(&stack).unwrap(),
            )
            .unwrap();
        }

        // Merge the two partials into one .alien.
        let platforms = crate::merge::merge_build_outputs(input_root.path(), out.path())
            .expect("merge should succeed");
        assert_eq!(platforms, vec!["aws".to_string()]);

        // Load the merged stack the way the release path does, then push it.
        let merged_json = std::fs::read_to_string(out.path().join("build/aws/stack.json")).unwrap();
        let merged_stack: Stack =
            serde_json::from_str(&merged_json).expect("merged stack.json should deserialize");

        let push_settings = PushSettings {
            repository: format!("{REGISTRY}/alien-merge-push-test"),
            destination_label: None,
            options: dockdash::PushOptions {
                auth: dockdash::RegistryAuth::Anonymous,
                protocol: dockdash::ClientProtocol::Http,
                ..Default::default()
            },
        };

        let pushed = push_stack(merged_stack, Platform::Aws, &push_settings)
            .await
            .expect("push of the merged stack should succeed");

        let image_uri = pushed
            .resources()
            .filter_map(|(_, entry)| entry.config.downcast_ref::<Container>())
            .find_map(|c| match &c.code {
                ContainerCode::Image { image } => Some(image.clone()),
                _ => None,
            })
            .expect("container should carry a pushed image URI");

        let client = OciClient::new(OciClientConfig {
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        });
        let reference = Reference::try_from(image_uri.as_str()).unwrap();
        let (bytes, _digest) = client
            .pull_manifest_raw(
                &reference,
                &dockdash::RegistryAuth::Anonymous,
                &[
                    OCI_IMAGE_INDEX_MEDIA_TYPE,
                    "application/vnd.docker.distribution.manifest.list.v2+json",
                ],
            )
            .await
            .expect("should pull a manifest list");
        let index: OciImageIndex = serde_json::from_slice(&bytes)
            .expect("merged-then-pushed tag should be an image index");
        let mut platforms: Vec<(String, String)> = index
            .manifests
            .iter()
            .filter_map(|m| {
                m.platform
                    .as_ref()
                    .map(|p| (p.os.clone(), p.architecture.clone()))
            })
            .collect();
        platforms.sort();
        assert_eq!(
            platforms,
            vec![
                ("linux".to_string(), "amd64".to_string()),
                ("linux".to_string(), "arm64".to_string()),
            ],
            "merged stack must push as a real multi-arch index"
        );
    }
}

#[cfg(test)]
mod sandbox_build_tests {
    use super::*;
    use alien_core::{ResourceLifecycle, SandboxEgress, SandboxLifecyclePolicy};

    fn sandbox_from_source(toolchain: ToolchainConfig) -> Sandbox {
        Sandbox::new("sbx".to_string())
            .code(SandboxCode::Source {
                src: "./sandbox".to_string(),
                toolchain,
            })
            .egress(SandboxEgress::Internet)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build()
    }

    fn settings() -> BuildSettings {
        BuildSettings {
            output_directory: std::env::temp_dir().to_string_lossy().into_owned(),
            platform: PlatformBuildSettings::Aws {
                managing_account_id: None,
            },
            targets: None,
            cache_url: None,
            override_base_image: None,
            debug_mode: false,
            rebuild: false,
            pull_base_images: false,
            require_pinned_base_images: false,
        }
    }

    /// A root filesystem is built from a Dockerfile. The other toolchains lay a compiled binary on
    /// a base image Alien chooses, which is a different artifact, so they are refused by name
    /// rather than half-built.
    #[tokio::test]
    async fn a_sandbox_built_from_source_requires_a_docker_toolchain() {
        for toolchain in [
            ToolchainConfig::Rust {
                binary_name: "sbx".to_string(),
            },
            ToolchainConfig::TypeScript {
                binary_name: Some("sbx".to_string()),
            },
        ] {
            let stack = Stack::new("sandbox-build".to_string())
                .add(sandbox_from_source(toolchain), ResourceLifecycle::Live)
                .build();

            let error = build_stack(stack, &settings())
                .await
                .expect_err("a non-docker sandbox toolchain must be refused");
            let message = error.to_string();
            assert!(
                message.contains("root filesystem") && message.contains("docker"),
                "the refusal must name the reason and the fix: {message}"
            );
        }
    }

    // Reader fields from the release branch before imageUser (253e84d88).
    // v3.3.40 is not cut yet; this is its current strict Sandbox wire contract.
    #[derive(Debug, serde::Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    #[expect(
        dead_code,
        reason = "compatibility test decodes the previous wire contract"
    )]
    struct PreviousSandboxReader {
        id: String,
        #[serde(default)]
        links: Vec<alien_core::ResourceRef>,
        code: SandboxCode,
        private_base_image: Option<String>,
        limits: Option<alien_core::SandboxLimits>,
        egress: SandboxEgress,
        default_policy: Option<alien_core::EgressPolicy>,
        privileged_supervisor: Option<alien_core::SandboxPrivilegedSupervisor>,
        #[serde(alias = "session")]
        lifecycle: SandboxLifecyclePolicy,
        #[serde(default)]
        preview_ports: Vec<u16>,
    }

    fn built_archive_exists(directory: &str) -> bool {
        std::fs::read_dir(directory).is_ok_and(|entries| {
            entries
                .flatten()
                .any(|entry| entry.path().to_string_lossy().ends_with(".oci.tar"))
        })
    }

    /// The config digest of the archive in a local sandbox's build directory.
    fn built_archive_config_digest(directory: &str) -> String {
        let archive = std::fs::read_dir(directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().ends_with(".oci.tar"))
            .expect("a local sandbox build holds an OCI archive");
        DockDashImage::from_tarball(archive)
            .unwrap()
            .config_digest()
            .to_string()
    }

    #[tokio::test]
    async fn prebuilt_oci_user_is_inspected_and_local_images_are_pinned() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry().await.unwrap();
        let output = tempfile::tempdir().unwrap();
        for (tag, user, uid) in [("root", "root", 0), ("absent", "", 0), ("app", "app", 2001)] {
            let reference = format!("{host}/project/sandbox:{tag}");
            let layer = dockdash::Layer::builder()
                .unwrap()
                .compression(dockdash::LayerCompression::Gzip)
                .data_with_owner(
                    "/etc/passwd",
                    b"root:x:0:0::/root:/bin/sh\napp:x:2001:2001::/home/app:/bin/sh\n",
                    0o644,
                    0,
                    0,
                )
                .unwrap()
                .data_with_owner("/etc/group", b"root:x:0:\napp:x:2001:\n", 0o644, 0, 0)
                .unwrap()
                .build()
                .await
                .unwrap();
            let (image, _) = DockDashImage::builder()
                .platform("linux", &dockdash::Arch::Amd64)
                .user(user)
                .entrypoint(vec!["/start".into()])
                .layer(layer)
                .build()
                .await
                .unwrap();
            image
                .push(
                    &reference,
                    &dockdash::PushOptions {
                        protocol: dockdash::ClientProtocol::Http,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            for platform in [
                PlatformBuildSettings::Local {},
                PlatformBuildSettings::Gcp {},
                PlatformBuildSettings::Azure {},
                PlatformBuildSettings::Kubernetes {
                    base_platform: None,
                },
            ] {
                let mut settings = settings();
                settings.platform = platform;
                settings.targets = Some(vec![BinaryTarget::LinuxX64]);
                settings.output_directory = output.path().to_string_lossy().into_owned();
                let sandbox = Sandbox::new("sbx".into())
                    .code(SandboxCode::Image {
                        image: reference.clone(),
                        bundled_from: None,
                    })
                    .egress(SandboxEgress::None)
                    .lifecycle(SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build();
                let stack = Stack::new("prebuilt".into())
                    .add(sandbox, ResourceLifecycle::Frozen)
                    .build();
                let built = build_stack(stack, &settings).await.unwrap();
                let sandbox = built
                    .resources()
                    .find_map(|(_, entry)| entry.config.downcast_ref::<Sandbox>())
                    .unwrap();
                let platform = settings.platform.runtime_platform();
                let legacy_default =
                    user.is_empty() && matches!(platform, Platform::Local | Platform::Kubernetes);
                let requires_new_reader =
                    (uid == 0 && !legacy_default) || platform == Platform::Azure;
                if matches!(platform, Platform::Local | Platform::Kubernetes) {
                    let admitted = sandbox.validate_for_platform(platform);
                    if platform == Platform::Local && uid == 0 && !user.is_empty() {
                        assert_eq!(admitted.unwrap_err().code, "SANDBOX_CAPABILITY_UNSUPPORTED");
                    } else {
                        // Kubernetes admits a root image now (bounded boot capabilities, `none`
                        // egress here); Local still refuses it above.
                        admitted.expect("this image must be admitted on the platform");
                    }
                }
                assert_eq!(sandbox.image_user, requires_new_reader.then_some(uid));
                let old = serde_json::from_value::<PreviousSandboxReader>(
                    serde_json::to_value(sandbox).unwrap(),
                );
                if requires_new_reader {
                    assert!(old.unwrap_err().to_string().contains("imageUser"));
                } else {
                    old.expect("ordinary non-root releases must remain readable before upgrade");
                }
                if settings.platform.runtime_platform() == Platform::Local {
                    let SandboxCode::Image { image: pinned, .. } = &sandbox.code else {
                        panic!("built image")
                    };
                    // The build directory is what a session loads; its archive is this image.
                    assert_eq!(
                        built_archive_config_digest(pinned),
                        image.config_digest(),
                        "the local build output must hold the declared image"
                    );
                } else {
                    let SandboxCode::Image {
                        image: directory, ..
                    } = &sandbox.code
                    else {
                        panic!("built image")
                    };
                    let archive =
                        DockDashImage::from_tarball(Path::new(directory).join("linux-x64.oci.tar"))
                            .unwrap();
                    let command = sandbox_identity::image_command(&archive).await.unwrap();
                    assert_eq!(command.user.as_deref(), Some(user));
                    assert_eq!(command.command, ["/start"]);
                }
                // Reinspection preserves both local IDs and exported Azure archives. Full
                // planning separately refuses explicit Local/Kubernetes root, as asserted above.
                let reinspected =
                    prepare_prebuilt_sandbox(sandbox.clone(), &settings, output.path(), false)
                        .await
                        .unwrap();
                assert_eq!(reinspected.image_user, requires_new_reader.then_some(uid));
            }
        }
    }

    /// A relative output directory (`out`) still gives an absolute image path: a relative one
    /// would be read as a registry name when a local session starts.
    #[tokio::test]
    async fn a_local_sandbox_image_path_is_absolute_for_a_relative_output_directory() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry().await.unwrap();
        let reference = format!("{host}/project/sandbox:relative");
        let layer = dockdash::Layer::builder()
            .unwrap()
            .compression(dockdash::LayerCompression::Gzip)
            .data_with_owner(
                "/etc/passwd",
                b"app:x:2001:2001::/home/app:/bin/sh\n",
                0o644,
                0,
                0,
            )
            .unwrap()
            .data_with_owner("/etc/group", b"app:x:2001:\n", 0o644, 0, 0)
            .unwrap()
            .build()
            .await
            .unwrap();
        let (image, _) = DockDashImage::builder()
            .platform("linux", &dockdash::Arch::Amd64)
            .user("app")
            .entrypoint(vec!["/start".into()])
            .layer(layer)
            .build()
            .await
            .unwrap();
        image
            .push(
                &reference,
                &dockdash::PushOptions {
                    protocol: dockdash::ClientProtocol::Http,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let output = tempfile::tempdir_in(".").unwrap();
        let relative = output
            .path()
            .strip_prefix(std::env::current_dir().unwrap())
            .map(Path::to_path_buf)
            .unwrap_or_else(|_| output.path().to_path_buf());
        let mut settings = settings();
        settings.platform = PlatformBuildSettings::Local {};
        settings.targets = Some(vec![BinaryTarget::LinuxX64]);
        settings.output_directory = relative.to_string_lossy().into_owned();
        assert!(Path::new(&settings.output_directory).is_relative());
        let sandbox = Sandbox::new("sbx".into())
            .code(SandboxCode::Image {
                image: reference,
                bundled_from: None,
            })
            .egress(SandboxEgress::None)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let built = prepare_prebuilt_sandbox(sandbox, &settings, &relative, false)
            .await
            .unwrap();
        let SandboxCode::Image { image: pinned, .. } = &built.code else {
            panic!("built image")
        };
        assert!(Path::new(pinned).is_absolute(), "{pinned}");
        assert!(Path::new(pinned).is_dir(), "{pinned}");
    }

    #[tokio::test]
    async fn aws_release_selects_boot_contract_from_user_and_connector() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry().await.unwrap();
        let output = tempfile::tempdir().unwrap();
        for (user, uid) in [("", 0), ("0:0", 0), ("app", 2001)] {
            let reference = format!("{host}/project/sandbox:user-{uid}-{}", user.is_empty());
            let layer = dockdash::Layer::builder()
                .unwrap()
                .compression(dockdash::LayerCompression::Gzip)
                .data_with_owner(
                    "/etc/passwd",
                    b"app:x:2001:2001::/home/app:/bin/sh\n",
                    0o644,
                    0,
                    0,
                )
                .unwrap()
                .data_with_owner("/etc/group", b"app:x:2001:\n", 0o644, 0, 0)
                .unwrap()
                .build()
                .await
                .unwrap();
            let (image, _) = DockDashImage::builder()
                .platform("linux", &dockdash::Arch::ARM64)
                .user(user)
                .entrypoint(vec!["/start".into()])
                .layer(layer)
                .build()
                .await
                .unwrap();
            image
                .push(
                    &reference,
                    &dockdash::PushOptions {
                        protocol: dockdash::ClientProtocol::Http,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            for egress in [
                SandboxEgress::Allow,
                SandboxEgress::None,
                SandboxEgress::Internet,
            ] {
                let mut settings = settings();
                settings.output_directory = output.path().to_string_lossy().into_owned();
                let sandbox = Sandbox::new("sbx".into())
                    .code(SandboxCode::Image {
                        image: reference.clone(),
                        bundled_from: None,
                    })
                    .egress(egress.clone())
                    .lifecycle(SandboxLifecyclePolicy {
                        max_lifetime_seconds: None,
                        idle_pause_seconds: None,
                        ..Default::default()
                    })
                    .build();
                let built = build_stack(
                    Stack::new("metadata".into())
                        .add(sandbox, ResourceLifecycle::Frozen)
                        .build(),
                    &settings,
                )
                .await
                .unwrap();
                // The normal release is built before deployment prepares its managed gateway.
                assert!(!alien_core::sandbox_egress::has_sandbox_gateway(&built));
                let built = if egress == SandboxEgress::Internet {
                    let config = alien_core::DeploymentConfig::builder()
                        .stack_settings(alien_core::StackSettings::default())
                        .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                            variables: vec![],
                            hash: String::new(),
                            created_at: String::new(),
                        })
                        .allow_frozen_changes(false)
                        .external_bindings(alien_core::ExternalBindings::default())
                        .build();
                    let gate = alien_preflights::CompileTimeCheck::check(
                        &alien_preflights::compile_time::sandbox_platform_support::SandboxPlatformSupportCheck,
                        &built, Platform::Aws,
                    ).await.unwrap();
                    assert!(
                        gate.success,
                        "the planned gateway supports root before preparation: {:?}",
                        gate.errors
                    );
                    let unavailable = alien_preflights::DeploymentPrerequisiteCheck::check(
                        &alien_preflights::deployment_prerequisites::SandboxEgressGatewayCheck,
                        &built,
                        &alien_core::StackState::new(Platform::Aws),
                        &config,
                    )
                    .await
                    .unwrap();
                    assert!(
                        !unavailable.success,
                        "an unprepared deployment cannot run without a gateway"
                    );
                    alien_preflights::StackMutation::mutate(
                        &alien_preflights::mutations::sandbox_gateway::SandboxGatewayMutation,
                        built,
                        &alien_core::StackState::new(Platform::Aws),
                        &config,
                    )
                    .await
                    .unwrap()
                } else {
                    built
                };
                let sandbox = built
                    .resources()
                    .find_map(|(_, entry)| entry.config.downcast_ref::<Sandbox>())
                    .unwrap();
                assert_eq!(
                    alien_core::sandbox_egress::sandbox_needs_connector(&built, sandbox),
                    egress != SandboxEgress::Allow
                );
                let legacy = user.is_empty() && sandbox.egress == SandboxEgress::Allow;
                assert_eq!(sandbox.image_user, (!legacy).then_some(uid));
                let environment =
                    alien_core::sandbox_egress::aws_sandbox_agent_environment(&built, sandbox);
                assert_eq!(
                    environment.contains_key("ALIEN_SANDBOX_IMAGE_COMMAND"),
                    !legacy
                );
                assert_eq!(
                    environment.contains_key("ALIEN_SANDBOX_EGRESS_RUN_HOOK"),
                    !legacy
                );
                let old = serde_json::from_value::<PreviousSandboxReader>(
                    serde_json::to_value(sandbox).unwrap(),
                );
                if legacy {
                    old.expect("legacy no-USER mode must remain readable");
                } else {
                    assert!(old.unwrap_err().to_string().contains("imageUser"));
                }
                let result = alien_preflights::CompileTimeCheck::check(
                &alien_preflights::compile_time::sandbox_platform_support::SandboxPlatformSupportCheck,
                &built, Platform::Aws,
            ).await.unwrap();
                assert_eq!(
                    result.success,
                    uid != 0 || user.is_empty() || sandbox.egress != SandboxEgress::Allow,
                    "USER={user:?} {:?}: {:?}",
                    sandbox.egress,
                    result.errors
                );
            }
        }
    }
    #[tokio::test]
    async fn local_daemon_image_build_does_not_require_a_registry() {
        let output = tempfile::tempdir().unwrap();
        let tag = format!("127.0.0.1:1/local-only/sandbox:{}", rand::random::<u64>());
        std::fs::write(
            output.path().join("Dockerfile"),
            "FROM scratch\nCOPY marker /marker\nENTRYPOINT [\"/start\"]\n",
        )
        .unwrap();
        std::fs::write(output.path().join("marker"), &tag).unwrap();
        let built_image = Command::new("docker")
            .args(["build", "-t", &tag, output.path().to_str().unwrap()])
            .output()
            .await
            .unwrap();
        assert!(built_image.status.success(), "{:?}", built_image);
        let inspected = Command::new("docker")
            .args([
                "image",
                "inspect",
                "--format",
                "{{.Id}} {{.Architecture}}",
                &tag,
            ])
            .output()
            .await
            .unwrap();
        assert!(inspected.status.success());
        let metadata = String::from_utf8(inspected.stdout).unwrap();
        let (id, architecture) = metadata.trim().split_once(' ').unwrap();
        let image_id = id.to_owned();
        let target = match architecture {
            "amd64" => BinaryTarget::LinuxX64,
            "arm64" => BinaryTarget::LinuxArm64,
            other => panic!("unsupported Docker fixture architecture: {other}"),
        };
        let mut settings = settings();
        settings.platform = PlatformBuildSettings::Local {};
        settings.targets = Some(vec![target]);
        settings.output_directory = output.path().to_string_lossy().into_owned();
        let sandbox = Sandbox::new("local-only".into())
            .code(SandboxCode::Image {
                image: tag.clone(),
                bundled_from: None,
            })
            .egress(SandboxEgress::Allow)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let built = build_stack(
            Stack::new("local-only".into())
                .add(sandbox, ResourceLifecycle::Frozen)
                .build(),
            &settings,
        )
        .await;
        // Always remove the fixture tag, including when the regression fails before the fix.
        let removed = Command::new("docker")
            .args(["image", "rm", &tag])
            .output()
            .await
            .unwrap();
        assert!(removed.status.success());
        let built = built.expect("a daemon-local image must not require a registry pull");
        let sandbox = built
            .resources()
            .find_map(|(_, e)| e.config.downcast_ref::<Sandbox>())
            .unwrap();
        let SandboxCode::Image { image, .. } = &sandbox.code else {
            panic!("built image")
        };
        assert!(
            built_archive_exists(image),
            "the build output holds the image archive the daemon loads"
        );
        assert_eq!(sandbox.image_user, None);
        sandbox.validate_for_platform(Platform::Local).unwrap();
    }

    #[tokio::test]
    async fn local_cached_image_with_another_architecture_pulls_the_requested_platform() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry().await.unwrap();
        let output = tempfile::tempdir().unwrap();
        let tag = format!("{host}/local-platform/sandbox:{}", rand::random::<u64>());
        let mut ids = Vec::new();
        let arm_tag = format!("{tag}-arm");
        for (arch, reference, platform) in [
            (dockdash::Arch::Amd64, &tag, "linux/amd64"),
            (dockdash::Arch::ARM64, &arm_tag, "linux/arm64"),
        ] {
            let image = DockDashImage::builder()
                .platform("linux", &arch)
                .entrypoint(vec!["/start".into()])
                .layer(
                    dockdash::Layer::builder()
                        .unwrap()
                        .compression(dockdash::LayerCompression::Gzip)
                        .data_with_owner("/marker", reference.as_bytes(), 0o644, 0, 0)
                        .unwrap()
                        .build()
                        .await
                        .unwrap(),
                )
                .build()
                .await
                .unwrap()
                .0;
            image
                .push(
                    reference,
                    &dockdash::PushOptions {
                        protocol: dockdash::ClientProtocol::Http,
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let pulled = Command::new("docker")
                .args(["pull", "--platform", platform, reference])
                .output()
                .await
                .unwrap();
            assert!(pulled.status.success(), "{:?}", pulled);
            ids.push(image.config_digest().to_owned());
        }
        let tagged = Command::new("docker")
            .args(["tag", &arm_tag, &tag])
            .output()
            .await
            .unwrap();
        assert!(tagged.status.success());
        assert_ne!(ids[0], ids[1]);
        let mut settings = settings();
        settings.platform = PlatformBuildSettings::Local {};
        settings.targets = Some(vec![BinaryTarget::LinuxX64]);
        settings.output_directory = output.path().to_string_lossy().into_owned();
        let sandbox = Sandbox::new("local-platform".into())
            .code(SandboxCode::Image {
                image: tag,
                bundled_from: None,
            })
            .egress(SandboxEgress::Allow)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let built = build_stack(
            Stack::new("local-platform".into())
                .add(sandbox, ResourceLifecycle::Frozen)
                .build(),
            &settings,
        )
        .await;
        let pinned = Sandbox::new("pinned-platform".into())
            .code(SandboxCode::Image {
                image: ids[1].clone(),
                bundled_from: None,
            })
            .egress(SandboxEgress::Allow)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let pinned_result = build_stack(
            Stack::new("pinned-platform".into())
                .add(pinned, ResourceLifecycle::Frozen)
                .build(),
            &settings,
        )
        .await;
        let removed = Command::new("docker")
            .args(["image", "rm", "-f", &ids[0], &ids[1]])
            .output()
            .await
            .unwrap();
        assert!(removed.status.success(), "{:?}", removed);
        let rejected = pinned_result.expect_err("an immutable ID cannot switch architecture");
        assert_eq!(rejected.code, "IMAGE_BUILD_REJECTED");
        assert!(!rejected.retryable);
        let built = built.expect("a mismatched cached platform must pull the requested image");
        let sandbox = built
            .resources()
            .find_map(|(_, e)| e.config.downcast_ref::<Sandbox>())
            .unwrap();
        let SandboxCode::Image { image, .. } = &sandbox.code else {
            panic!("built image")
        };
        assert!(built_archive_exists(image));
        assert_eq!(sandbox.image_user, None);
    }

    #[tokio::test]
    async fn a_catalog_build_preserves_native_execution() {
        let output = tempfile::tempdir().unwrap();
        let mut settings = settings();
        settings.platform = PlatformBuildSettings::Azure {};
        settings.output_directory = output.path().to_string_lossy().into_owned();
        let sandbox = Sandbox::new("catalog".into())
            .code(SandboxCode::Image {
                image: "ubuntu".into(),
                bundled_from: None,
            })
            .egress(SandboxEgress::None)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        #[derive(Default)]
        struct Warnings(std::sync::Mutex<Vec<String>>);
        #[async_trait::async_trait]
        impl alien_core::events::EventHandler for Warnings {
            async fn on_event_change(
                &self,
                change: alien_core::events::EventChange,
            ) -> alien_core::Result<()> {
                if let alien_core::events::EventChange::Updated {
                    event: AlienEvent::RunningPreflights { warnings, .. },
                    ..
                } = change
                {
                    self.0.lock().unwrap().extend(warnings);
                }
                Ok(())
            }
        }
        let warnings = std::sync::Arc::new(Warnings::default());
        let bus = alien_core::EventBus::with_handlers(vec![warnings.clone()]);
        let built = bus
            .run(|| {
                build_stack(
                    Stack::new("catalog".into())
                        .add(sandbox, ResourceLifecycle::Frozen)
                        .build(),
                    &settings,
                )
            })
            .await
            .expect("catalog images retain their native build path");
        let warnings = warnings.0.lock().unwrap();
        assert!(
            warnings.iter().any(|warning| warning.contains("catalog")
                && warning.contains("Native exec may run as root")),
            "CLI must receive the catalog warning: {warnings:?}"
        );
        let sandbox = built
            .resources()
            .find_map(|(_, entry)| entry.config.downcast_ref::<Sandbox>())
            .unwrap();
        assert_eq!(sandbox.image_user, None);
        assert_eq!(
            sandbox.code,
            SandboxCode::Image {
                image: "ubuntu".into(),
                bundled_from: None,
            }
        );
        assert!(matches!(
            sandbox.azure_image().unwrap(),
            alien_core::AzureSandboxImage::Catalog(_)
        ));
    }

    /// Released AWS bundles retain their old startup contract without executing a rebuild.
    #[tokio::test]
    async fn a_released_sandbox_bundle_is_not_rebuilt() {
        let sandbox = Sandbox::new("sbx".to_string())
            .code(SandboxCode::Image {
                image: "s3://released-images/base.zip".to_string(),
                bundled_from: None,
            })
            .egress(SandboxEgress::Internet)
            .lifecycle(SandboxLifecyclePolicy {
                max_lifetime_seconds: None,
                idle_pause_seconds: None,
                ..Default::default()
            })
            .build();
        let stack = Stack::new("sandbox-build".to_string())
            .add(sandbox, ResourceLifecycle::Live)
            .build();

        let built = build_stack(stack, &settings())
            .await
            .expect("an already-imaged sandbox needs no build");
        let code = built
            .resources()
            .find_map(|(_, e)| e.config.downcast_ref::<Sandbox>().map(|s| s.code.clone()))
            .expect("sandbox should survive the build");
        assert_eq!(
            code,
            SandboxCode::Image {
                image: "s3://released-images/base.zip".to_string(),
                bundled_from: None,
            }
        );
    }
}

#[cfg(test)]
mod sandbox_push_tests {
    use super::*;
    use alien_core::{ResourceLifecycle, SandboxEgress, SandboxLifecyclePolicy};

    fn lifecycle() -> SandboxLifecyclePolicy {
        SandboxLifecyclePolicy {
            max_lifetime_seconds: None,
            idle_pause_seconds: None,
            ..Default::default()
        }
    }

    fn sandbox(id: &str, image: &str) -> Sandbox {
        Sandbox::new(id.to_string())
            .code(SandboxCode::Image {
                image: image.to_string(),
                bundled_from: None,
            })
            .egress(SandboxEgress::Internet)
            .lifecycle(lifecycle())
            .build()
    }

    fn image_of(stack: &Stack, resource_id: &str) -> String {
        let entry = stack
            .resources()
            .find(|(id, _)| id.as_str() == resource_id)
            .unwrap_or_else(|| panic!("stack has no '{resource_id}'"))
            .1;
        match &entry
            .config
            .downcast_ref::<Sandbox>()
            .expect("resource is a sandbox")
            .code
        {
            SandboxCode::Image { image, .. } => image.clone(),
            SandboxCode::Source { .. } => panic!("'{resource_id}' should still be image-sourced"),
        }
    }

    /// A locally-built base image is the only sandbox image `alien release` claims, and what the
    /// release record ends up carrying is the proxy URI — no local path, and no registry the
    /// developer had to name.
    #[test]
    fn a_locally_built_sandbox_image_is_pushed_and_replaced_by_the_proxy_uri() {
        let local = tempfile::tempdir().expect("temp dir");
        let local_image = local.path().to_string_lossy().to_string();

        let stack = Stack::new("sandboxes".to_string())
            .add(sandbox("built", &local_image), ResourceLifecycle::Live)
            .add(
                sandbox("bundle", "s3://acme-bundles-us-east-1/x/bundle.zip"),
                ResourceLifecycle::Live,
            )
            .add(
                sandbox("published", "s3://released-images/base.zip"),
                ResourceLifecycle::Live,
            )
            .build();

        let targets = collect_push_targets(&stack).expect("collects");
        assert_eq!(
            targets.len(),
            1,
            "only the local directory is Alien's to push"
        );
        assert_eq!(targets[0].resource_type, "sandbox");
        assert_eq!(targets[0].resource_ids, vec!["built".to_string()]);
        assert_eq!(targets[0].local_image_dir, local.path());

        let mut pushed = stack.clone();
        apply_pushed_images(
            &mut pushed,
            vec![(
                "built".to_string(),
                "manager.alien.dev/acme/sandbox:abc123".to_string(),
            )],
        );

        assert_eq!(
            image_of(&pushed, "built"),
            "manager.alien.dev/acme/sandbox:abc123"
        );
        // `strip_registry_host` reads `s3:` as a registry host, so a bundle URI that reached the
        // proxy-to-native rewrite would come back mangled. Nothing but the pushed target moves.
        assert_eq!(
            image_of(&pushed, "bundle"),
            "s3://acme-bundles-us-east-1/x/bundle.zip"
        );
        assert_eq!(
            image_of(&pushed, "published"),
            "s3://released-images/base.zip"
        );
    }

    /// A base image and a worker image are different artifacts even out of one directory. Merged
    /// into a single push target, one of the two resources would be rewritten to the other's URI.
    #[test]
    fn a_sandbox_and_a_worker_sharing_a_directory_stay_separate_targets() {
        let local = tempfile::tempdir().expect("temp dir");
        let local_image = local.path().to_string_lossy().to_string();

        let stack = Stack::new("mixed".to_string())
            .add(sandbox("box", &local_image), ResourceLifecycle::Live)
            .add(
                Worker::new("api".to_string())
                    .code(WorkerCode::Image {
                        image: local_image.clone(),
                    })
                    .permissions("execution".to_string())
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();

        let targets = collect_push_targets(&stack).expect("collects");
        let mut types: Vec<&str> = targets.iter().map(|target| target.resource_type).collect();
        types.sort_unstable();
        assert_eq!(types, vec!["sandbox", "worker"]);
    }

    /// A built GCP sandbox is released as the base with the agent layered on, because Agent
    /// Platform runs the image as pushed; Azure takes the base as built. The agent is a stand-in
    /// on the base's plain-HTTP registry: the agent pull uses HTTP for that registry's host only,
    /// and HTTPS for any other.
    #[tokio::test]
    async fn cloud_sandboxes_are_released_with_their_agent_contracts() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry()
            .await
            .expect("local registry");
        let options = dockdash::PushOptions {
            auth: dockdash::RegistryAuth::Anonymous,
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        };
        let image_with = |path: &'static str| async move {
            let layer = DockDashLayer::builder()
                .and_then(|layer| layer.data(path, b"#!/bin/sh\n", Some(0o755)))
                .expect("layer");
            DockDashImage::builder()
                .platform("linux", &dockdash::Arch::Amd64)
                .layer(layer.build().await.expect("layer builds"))
                .build()
                .await
                .expect("image builds")
                .0
        };
        let agent_image = format!("{host}/alien/agent:test");
        image_with(alien_core::sandbox_image::AGENT_PATH)
            .await
            .push(&agent_image, &options)
            .await
            .expect("the stand-in agent pushes");
        let base = image_with("/marker").await;
        let built = tempfile::tempdir().expect("temp dir");
        std::fs::copy(base.path(), built.path().join("linux-x64.oci.tar")).expect("tarball");
        let stack = Stack::new("sandboxes".to_string())
            .add(
                sandbox("box", &built.path().to_string_lossy()),
                ResourceLifecycle::Frozen,
            )
            .build();
        let targets = collect_push_targets(&stack).expect("collects");
        let repository = format!("{host}/proj/sandbox");

        for platform in [Platform::Gcp, Platform::Azure] {
            let image = push_target(
                &targets[0],
                &platform,
                &repository,
                &targets[0].unique_tag(),
                &options,
                &agent_image,
            )
            .await
                .expect("the sandbox pushes");
            if platform == Platform::Gcp {
                // GCP pins the released image to its digest.
                assert!(image.contains("@sha256:"), "{platform}: {image}");
            } else {
                assert!(image.ends_with("-agent"), "{platform}: {image}");
            }
            let reference = Reference::try_from(image.as_str()).expect("reference");
            let (_, _, config) = OciClient::new(OciClientConfig {
                protocol: dockdash::ClientProtocol::Http,
                ..Default::default()
            })
            .pull_manifest_and_config(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
            .await
            .expect("the released image reads back");
            let config: serde_json::Value = serde_json::from_str(&config).expect("config");
            assert_eq!(config["architecture"], "amd64", "{platform}");
            let environment = config["config"]["Env"]
                .as_array()
                .expect("agent environment");
            let authorization = if platform == Platform::Azure {
                "native-file"
            } else {
                "transport"
            };
            assert!(environment.contains(&serde_json::json!(format!(
                "ALIEN_SANDBOX_AUTHORIZATION={authorization}"
            ))));
            let user = &config["config"]["User"];
            assert_eq!(user, "0:0", "{platform}");
            assert_eq!(
                config["config"]["Entrypoint"],
                serde_json::json!([alien_core::sandbox_image::AGENT_PATH]),
                "{platform}"
            );
        }

        // The same registry under another name is outside the exception, so the agent pull
        // goes over HTTPS and the plain-HTTP registry cannot answer it.
        let elsewhere = agent_image.replacen("localhost", "127.0.0.1", 1);
        let error = push_target(
            &targets[0],
            &Platform::Gcp,
            &repository,
            &targets[0].unique_tag(),
            &options,
            &elsewhere,
        )
        .await
        .expect_err("an agent outside the base's registry is pulled over HTTPS");
        assert_eq!(error.code, "IMAGE_PULL_TEMPORARILY_UNAVAILABLE", "{error}");
        assert_eq!(
            error
                .context
                .as_ref()
                .and_then(|context| context.get("image"))
                .and_then(|image| image.as_str()),
            Some(elsewhere.as_str()),
            "the failed pull is the agent's: {error}"
        );
    }

    /// A release names an AWS sandbox by digest, so another registry can serve it only if pushing
    /// it there again gives the same digest.
    #[tokio::test]
    async fn an_aws_sandbox_pushed_to_another_repository_keeps_its_digest() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry()
            .await
            .expect("local registry");
        let options = dockdash::PushOptions {
            auth: dockdash::RegistryAuth::Anonymous,
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        };
        let image_with = |path: &'static str| async move {
            let layer = DockDashLayer::builder()
                .and_then(|layer| {
                    layer
                        .compression(dockdash::LayerCompression::Gzip)
                        .data(path, b"#!/bin/sh\n", Some(0o755))
                })
                .expect("layer");
            DockDashImage::builder()
                .platform("linux", &dockdash::Arch::ARM64)
                .layer(layer.build().await.expect("layer builds"))
                .build()
                .await
                .expect("image builds")
                .0
        };
        let agent_image = format!("{host}/alien/agent:test");
        image_with(alien_core::sandbox_image::AGENT_PATH)
            .await
            .push(&agent_image, &options)
            .await
            .expect("the stand-in agent pushes");
        let base = image_with("/marker").await;
        let built = tempfile::tempdir().expect("temp dir");
        std::fs::copy(base.path(), built.path().join("linux-aarch64.oci.tar")).expect("tarball");
        let stack = Stack::new("sandboxes".to_string())
            .add(
                sandbox("box", &built.path().to_string_lossy()),
                ResourceLifecycle::Frozen,
            )
            .build();
        let targets = collect_push_targets(&stack).expect("collects");
        let mut digests = Vec::new();
        for repository in ["first/sandbox", "second/sandbox"] {
            // File times have whole seconds: let one pass, so a stored time would show.
            sleep(Duration::from_millis(1100)).await;
            let image = push_target(
                &targets[0],
                &Platform::Aws,
                &format!("{host}/{repository}"),
                &targets[0].unique_tag(),
                &options,
                &agent_image,
            )
            .await
            .expect("the sandbox pushes");
            let (pushed_to, digest) = image.split_once('@').expect("a digest");
            assert_eq!(pushed_to, format!("{host}/{repository}"));
            digests.push(digest.to_string());
        }
        assert_eq!(digests[0], digests[1]);
    }

    #[test]
    fn image_references_end_in_a_tag_or_digest() {
        for (image, expected) in [
            ("localhost:5000/artifacts-prj_a:web-1", Some(":web-1")),
            ("manager.test/artifacts-prj_a@sha256:ab", Some("@sha256:ab")),
            ("localhost:5000/artifacts-prj_a", None),
        ] {
            assert_eq!(image_tag_or_digest(image), expected, "{image}");
        }
    }

    /// A built Kubernetes sandbox is released with the agent layered on, and the image ends as the
    /// base's own non-root user: the cluster's runtime refuses a root container, so the agent
    /// cannot start as root and drop.
    #[tokio::test]
    async fn a_kubernetes_sandbox_is_released_with_the_agent_running_as_the_images_user() {
        let (_registry, host) = dockdash::test_utils::setup_local_registry()
            .await
            .expect("local registry");
        let options = dockdash::PushOptions {
            auth: dockdash::RegistryAuth::Anonymous,
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        };
        let image_with = |path: &'static str, user: Option<&'static str>| async move {
            let layer = DockDashLayer::builder()
                .and_then(|layer| layer.data(path, b"#!/bin/sh\n", Some(0o755)))
                .expect("layer");
            let mut builder = DockDashImage::builder()
                .platform("linux", &dockdash::Arch::Amd64)
                .layer(layer.build().await.expect("layer builds"));
            if let Some(user) = user {
                builder = builder.user(user);
            }
            builder.build().await.expect("image builds").0
        };
        let agent_image = format!("{host}/alien/agent:test");
        image_with(alien_core::sandbox_image::AGENT_PATH, None)
            .await
            .push(&agent_image, &options)
            .await
            .expect("the stand-in agent pushes");
        let base = image_with("/marker", Some("1001:1001")).await;
        let built = tempfile::tempdir().expect("temp dir");
        std::fs::copy(base.path(), built.path().join("linux-x64.oci.tar")).expect("tarball");
        let stack = Stack::new("sandboxes".to_string())
            .add(
                sandbox("box", &built.path().to_string_lossy()),
                ResourceLifecycle::Frozen,
            )
            .build();
        let targets = collect_push_targets(&stack).expect("collects");
        let image = push_target(
            &targets[0],
            &Platform::Kubernetes,
            &format!("{host}/proj/sandbox"),
            &targets[0].unique_tag(),
            &options,
            &agent_image,
        )
        .await
        .expect("the sandbox pushes");
        assert!(image.ends_with("-agent"), "{image}");

        let reference = Reference::try_from(image.as_str()).expect("reference");
        let (_, _, config) = OciClient::new(OciClientConfig {
            protocol: dockdash::ClientProtocol::Http,
            ..Default::default()
        })
        .pull_manifest_and_config(&reference, &oci_client::secrets::RegistryAuth::Anonymous)
        .await
        .expect("the released image reads back");
        let config: serde_json::Value = serde_json::from_str(&config).expect("config");
        assert_eq!(config["config"]["User"], "1001:1001");
        assert_eq!(
            config["config"]["Entrypoint"],
            serde_json::json!([alien_core::sandbox_image::AGENT_PATH])
        );
        let environment = config["config"]["Env"].as_array().expect("environment");
        for expected in [
            "ALIEN_SANDBOX_AUTHORIZATION=capability",
            "ALIEN_SANDBOX_ISOLATION=platform",
            "ALIEN_SANDBOX_EXEC_UID=1001",
            "ALIEN_SANDBOX_ROOT=/sandbox",
        ] {
            assert!(
                environment.contains(&serde_json::json!(expected)),
                "{expected} missing from {environment:?}"
            );
        }
        // The agent refuses this setting unless it runs as root with uid-split isolation, which
        // a pod (non-root, platform isolation) never does: the pool pods would exit at start.
        assert!(
            !environment.iter().any(|entry| entry
                .as_str()
                .is_some_and(|e| e.starts_with("ALIEN_SANDBOX_IMAGE_COMMAND"))),
            "{environment:?}"
        );
    }

    /// An unbuilt source sandbox has no directory to push, so a release says so rather than
    /// queueing a push of a directory nothing ever wrote.
    #[test]
    fn a_source_sandbox_is_refused_at_release() {
        let stack = Stack::new("source".to_string())
            .add(
                Sandbox::new("box".to_string())
                    .code(SandboxCode::Source {
                        src: "./sandbox".to_string(),
                        toolchain: ToolchainConfig::Rust {
                            binary_name: "box".to_string(),
                        },
                    })
                    .egress(SandboxEgress::Internet)
                    .lifecycle(lifecycle())
                    .build(),
                ResourceLifecycle::Live,
            )
            .build();

        let error = collect_push_targets(&stack).expect_err("source sandboxes are refused");
        assert_eq!(error.code, "INVALID_RESOURCE_CONFIG");
        assert!(
            error.to_string().contains("Run 'alien build' first"),
            "the refusal must name the fix, got: {error}"
        );
    }
}
