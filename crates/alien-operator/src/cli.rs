//! Command-line entry point for the operator. Extracted into the lib so
//! downstream distributions can register additional controllers via
//! [`init_hook`] and then call [`cli_main`] without duplicating CLI
//! parsing, signal handling, panic hooks, or the Windows service shim.

use crate::error::{ErrorData, Result};
use crate::loops::access_requests::AccessRequestSyncLoop;
use crate::loops::debug_session::DebugSessionLoop;
use crate::loops::operations_exec::{OperationsExecLoop, OperationsSyncHandler};
use crate::{
    run_operator_with_cancel_and_loops_and_runtime, InstanceLock, OperatorConfig,
    OperatorRuntimeOptions,
};
use alien_core::embedded_config::{
    load_config_file, load_embedded_config, OperatorConfig as EmbeddedOperatorConfig,
    OPERATOR_CONFIG_PATH,
};
use alien_core::{
    sync::{OperatorImageReport, OperatorImageSource},
    validate_public_endpoint_urls, DeploymentState, DeploymentStatus, Platform, PublicEndpointUrls,
};
use alien_error::{AlienError, Context, IntoAlienError};
use alien_k8s_clients::{KubernetesClient, KubernetesClientConfig, KubernetesClientConfigExt as _};
use alien_manager_api::{types::HelmRelease, SdkResultExt as _};
use clap::{Parser, ValueEnum};
use std::net::IpAddr;
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Selects the process-wide TLS provider: aws-lc-rs, which prefers hybrid key exchange.
/// Idempotent across re-invocations in tests.
pub fn install_tls_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

#[derive(Parser, Debug)]
#[command(
    name = "operator",
    about = "Operator - Continuous deployment service (pull model)",
    long_about = "Run the Operator for continuous deployment using the pull model.

The Operator:
- Syncs with the manager every 30 seconds
- Runs the deployment step locally when updates are available
- Collects and forwards telemetry to the manager
- Supports offline/airgapped operation with state persistence",
    after_help = "Secrets are loaded from files or environment variables only — \
                  CLI flags for tokens and encryption keys were removed because \
                  argv is visible in `ps` / `/proc/<pid>/cmdline`."
)]
struct OperatorCliArgs {
    #[command(flatten)]
    args: Args,
    #[command(flatten)]
    operator_image: OperatorImageArgs,
}

#[derive(Parser, Debug)]
#[command(
    name = "operator",
    about = "Operator - Continuous deployment service (pull model)",
    long_about = "Run the Operator for continuous deployment using the pull model.

The Operator:
- Syncs with the manager every 30 seconds
- Runs the deployment step locally when updates are available
- Collects and forwards telemetry to the manager
- Supports offline/airgapped operation with state persistence",
    after_help = "Secrets are loaded from files or environment variables only — \
                  CLI flags for tokens and encryption keys were removed because \
                  argv is visible in `ps` / `/proc/<pid>/cmdline`."
)]
pub struct Args {
    /// Where this operator runs. Unset means `local`: a machine or a Docker
    /// host enrolled with only a token.
    #[arg(long, env = "PLATFORM", value_parser = parse_platform, default_value = "local")]
    pub platform: Platform,

    #[arg(long, env = "OPERATOR_BASE_PLATFORM", value_parser = parse_platform)]
    pub base_platform: Option<Platform>,

    #[arg(long, env = "SYNC_URL")]
    pub sync_url: Option<String>,

    #[arg(long, env = "SYNC_TOKEN_FILE")]
    pub sync_token_file: Option<PathBuf>,

    /// One-use component enrollment code; stored daily keys replace it after enrollment.
    #[arg(long, env = "OPERATOR_ENROLLMENT_CODE_FILE")]
    pub identity_enrollment_code_file: Option<PathBuf>,

    /// File holding a single enrollment token (`ax_join_v1_...`) that carries
    /// the manager URL and a one-use code. The audience is the manager URL.
    #[arg(long, env = "OPERATOR_ENROLLMENT_TOKEN_FILE")]
    pub enrollment_token_file: Option<PathBuf>,

    /// The same enrollment token given directly, for targets that cannot mount
    /// a file (container service secrets). Prefer the file: an environment
    /// variable stays visible in `docker inspect` and in the process
    /// environment for the life of the container. The file wins when both are
    /// set. The value is never logged.
    #[arg(long, env = "OPERATOR_ENROLLMENT_TOKEN", hide_env_values = true)]
    pub enrollment_token: Option<String>,

    /// Name of a Kubernetes Secret, in the operator's namespace, that holds the
    /// enrolled identity and the local database key. The data directory is then
    /// only a cache. Unset, the identity stays in the local database.
    #[arg(long, env = "OPERATOR_IDENTITY_SECRET")]
    pub identity_secret: Option<String>,

    /// Name or ARN of an AWS Secrets Manager secret that holds the enrolled
    /// identity and the local database key, for installs on Amazon ECS. Like
    /// `OPERATOR_IDENTITY_SECRET`, it makes the data directory a cache; set
    /// `OPERATOR_DATA_PERSISTENT=false`. The task role needs get, put,
    /// describe and version-stage updates on this one secret.
    #[arg(long, env = "OPERATOR_IDENTITY_AWS_SECRET")]
    pub identity_aws_secret: Option<String>,

    /// Exact manager audience supplied by installation configuration.
    #[arg(long, env = "ALIEN_MANAGER_AUDIENCE")]
    pub manager_audience: Option<String>,

    /// Explicit credential replacement revision; zero preserves the stored credential.
    #[arg(long, env = "SYNC_TOKEN_REVISION", default_value_t = 0)]
    pub sync_token_revision: u64,

    #[arg(long, env = "COLLECTOR_TOKEN_FILE")]
    pub collector_token_file: Option<PathBuf>,

    /// Most bytes of telemetry that may wait to be sent while connected. Unset
    /// leaves the queue unbounded.
    #[arg(long, env = "OPERATOR_OTLP_MAX_QUEUED_BYTES")]
    pub otlp_max_queued_bytes: Option<i64>,

    #[arg(long, env = "DEPLOYMENT_ID")]
    pub deployment_id: Option<String>,

    #[arg(long, env = "OPERATOR_NAME")]
    pub operator_name: Option<String>,

    /// Setup item selected by a deployment-group installation link.
    #[arg(long, env = "OPERATOR_SETUP_ITEM")]
    pub operator_setup_item: Option<String>,

    /// Stable prefix for resources created by this deployment.
    #[arg(long, env = "OPERATOR_RESOURCE_PREFIX")]
    pub operator_resource_prefix: Option<String>,

    /// Label domain used for operator-owned resources and deployment discovery.
    #[arg(long, env = "OPERATOR_LABEL_DOMAIN")]
    pub operator_label_domain: Option<String>,

    #[arg(long, env = "OPERATOR_SCOPE")]
    pub operator_scope: Option<String>,

    #[arg(long, env = "OPERATOR_LABEL_SELECTOR")]
    pub operator_label_selector: Option<String>,

    /// Observe every namespace in the cluster (cluster scope) instead of only the
    /// operator's own namespace.
    #[arg(long, env = "OPERATOR_OBSERVE_ALL_NAMESPACES")]
    pub operator_observe_all_namespaces: bool,

    /// Run containers requested through the API. The rendered manifest sets
    /// this together with the Role that allows it.
    #[arg(long, env = "OPERATOR_DYNAMIC_CONTAINERS")]
    pub operator_dynamic_containers: bool,

    /// Vendor-provided app/release version this environment runs (observe). Reported
    /// as a version-only current_release so the platform resolves a stackless release.
    #[arg(long, env = "OPERATOR_RELEASE_VERSION")]
    pub operator_release_version: Option<String>,

    #[arg(long, env = "OPERATOR_PERMISSION")]
    pub operator_permission: Option<String>,

    /// Desired release to select when this Operator registers a new deployment.
    /// This affects first registration only; later updates can assign a release.
    #[arg(
        long,
        env = "OPERATOR_INITIAL_DESIRED_RELEASE",
        value_enum,
        default_value = "active"
    )]
    pub initial_desired_release: InitialDesiredReleaseArg,

    #[arg(long, env = "OPERATOR_SETUP_METHOD")]
    pub operator_setup_method: Option<String>,

    /// Helm release that installed this Operator. With the namespace, it is
    /// reported at registration so the deployment's owner can be shown the
    /// exact `helm uninstall` command.
    #[arg(long, env = "OPERATOR_HELM_RELEASE")]
    pub operator_helm_release: Option<String>,

    #[arg(long, env = "DATA_DIR")]
    pub data_dir: Option<String>,

    #[arg(long, env = "OPERATOR_ENCRYPTION_KEY_FILE")]
    pub encryption_key_file: Option<PathBuf>,

    /// Secret the Operator owns, in its namespace. It holds the encryption key and the
    /// other values the chart would otherwise generate. The Operator creates what is
    /// missing and never replaces a value.
    #[arg(long, env = "OPERATOR_OWNED_SECRET")]
    pub owned_secret: Option<String>,

    /// The keys to keep in the owned Secret, as `key=kind` pairs separated by commas.
    #[arg(
        long,
        env = "OPERATOR_OWNED_SECRET_KEYS",
        default_value = "encryption-key=hex32"
    )]
    pub owned_secret_keys: String,

    /// Secret an upgrading chart fills with the values an earlier chart installed.
    #[arg(long, env = "OPERATOR_MIGRATION_SECRET")]
    pub migration_secret: Option<String>,

    #[arg(long, env = "KUBERNETES_NAMESPACE")]
    pub namespace: Option<String>,

    #[arg(long, env = "EXTERNAL_BINDINGS")]
    pub external_bindings: Option<String>,

    #[arg(long, env = "EXTERNAL_BINDINGS_FILE")]
    pub external_bindings_file: Option<PathBuf>,

    /// Default bindings emitted by the chart for databases it provisions.
    #[arg(long, env = "CHART_DEFAULT_BINDINGS")]
    pub chart_default_bindings: Option<String>,

    /// Site registry every workload image is pulled from (`host[/path]`).
    #[arg(long, env = "IMAGE_REGISTRY")]
    pub image_registry: Option<String>,

    /// Names of the image pull Secrets the chart's `runtime.imagePullSecrets` lists
    /// (comma separated). Dynamic containers use them to pull from a private mirror.
    #[arg(long, env = "IMAGE_PULL_SECRETS", value_delimiter = ',')]
    pub image_pull_secrets: Vec<String>,

    #[arg(long, env = "PUBLIC_ENDPOINTS")]
    pub public_endpoints: Option<String>,

    #[arg(long, env = "PUBLIC_ENDPOINTS_FILE")]
    pub public_endpoints_file: Option<PathBuf>,

    #[arg(long, env = "STACK_SETTINGS")]
    pub stack_settings: Option<String>,

    /// Operations this Operator runs when it is installed on its own (no
    /// release declares them): the same JSON a stack declares. Setting values
    /// are literals or `{ "env": "NAME" }`, read from this process's
    /// environment, and never leave it.
    #[arg(long, env = "OPERATOR_OPERATIONS")]
    pub operations: Option<String>,

    #[arg(long, env = "STACK_SETTINGS_FILE")]
    pub stack_settings_file: Option<PathBuf>,

    /// JSON map of setup-time stack inputs. Keep this file on a Secret volume.
    #[arg(long, env = "STACK_INPUT_VALUES_FILE")]
    pub stack_input_values_file: Option<PathBuf>,

    /// Whether `DATA_DIR` survives a Pod replacement. The chart sets it from
    /// `runtime.data.persistence.enabled`. Unset, as an older chart leaves it,
    /// counts as persistent.
    #[arg(long, env = "OPERATOR_DATA_PERSISTENT", action = clap::ArgAction::Set)]
    pub data_persistent: Option<bool>,

    /// This Operator's own Deployment; set to let the Operator move itself to
    /// the image the manager targets.
    #[arg(long, env = "OPERATOR_SELF_UPDATE_DEPLOYMENT")]
    pub self_update_deployment: Option<String>,

    /// Pull Secret of this Operator's own pod. Once enrolled, the Operator
    /// keeps it filled with its registry pull credential.
    #[arg(long, env = "OPERATOR_REGISTRY_SECRET")]
    pub registry_secret: Option<String>,
    /// File holding the release the installed chart was built from. It is a
    /// file, not an environment variable, so a new release with the same setup
    /// does not restart the Operator. With the target,
    /// fingerprint and fingerprint version below, it is the setup the chart
    /// carries. The Operator reports it on every sync and applies a setup
    /// update authorization only while the fingerprint matches.
    #[arg(long, env = "OPERATOR_SETUP_RELEASE_FILE")]
    pub setup_release_file: Option<PathBuf>,

    /// File holding the fingerprint of the chart currently mounted. When it
    /// differs from `OPERATOR_SETUP_FINGERPRINT`, the mounted chart was
    /// upgraded and this process still runs the old one, so it reports nothing.
    #[arg(long, env = "OPERATOR_SETUP_FINGERPRINT_FILE")]
    pub setup_fingerprint_file: Option<PathBuf>,

    /// Setup target the installed chart was generated for.
    #[arg(long, env = "OPERATOR_SETUP_TARGET")]
    pub setup_target: Option<String>,

    /// Setup compatibility fingerprint embedded in the installed chart.
    #[arg(long, env = "OPERATOR_SETUP_FINGERPRINT")]
    pub setup_fingerprint: Option<String>,

    /// Fingerprint algorithm version embedded in the installed chart.
    #[arg(long, env = "OPERATOR_SETUP_FINGERPRINT_VERSION")]
    pub setup_fingerprint_version: Option<u32>,

    /// Air-gapped: Secret that bundles write deployment targets into.
    #[arg(long, env = "AIRGAP_TARGET_SECRET")]
    pub airgap_target_secret: Option<String>,

    /// Air-gapped: Secret the Operator writes its deployment state into.
    #[arg(long, env = "AIRGAP_STATUS_SECRET")]
    pub airgap_status_secret: Option<String>,

    #[arg(long, env = "ALIEN_ENABLE_LOCAL_DEBUG", default_value_t = false)]
    pub enable_local_debug: bool,

    #[arg(long, env = "ALIEN_LOCAL_DEBUG_SHELL_COMMAND")]
    pub local_debug_shell_command: Option<String>,

    #[arg(long, env = "SYNC_INTERVAL")]
    pub sync_interval: Option<u64>,

    #[arg(long, env = "OTLP_PORT", default_value = "4318")]
    pub otlp_port: u16,

    #[arg(long, env = "OTLP_HOST", default_value = "127.0.0.1")]
    pub otlp_host: IpAddr,

    #[arg(short, long)]
    pub verbose: bool,

    #[arg(long, hide = true)]
    pub service: bool,
}

#[derive(clap::Args, Debug, Default)]
struct OperatorImageArgs {
    /// Origin of the immutable image receipt: `package` or `configured`.
    #[arg(long, env = "ALIEN_OPERATOR_IMAGE_SOURCE")]
    operator_image_source: Option<String>,

    /// Exact running image in `repository@sha256:digest` form.
    #[arg(long, env = "ALIEN_OPERATOR_IMAGE_RECEIPT")]
    operator_image: Option<String>,

    /// Exact lowercase OCI image digest.
    #[arg(long, env = "ALIEN_OPERATOR_IMAGE_DIGEST")]
    operator_image_digest: Option<String>,

    /// Package ID for a package-sourced image.
    #[arg(long, env = "ALIEN_OPERATOR_IMAGE_PACKAGE_ID")]
    operator_image_package_id: Option<String>,

    /// Package version for a package-sourced image.
    #[arg(long, env = "ALIEN_OPERATOR_IMAGE_PACKAGE_VERSION")]
    operator_image_package_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum InitialDesiredReleaseArg {
    Active,
    None,
}

/// Hook callback that runs once before the operator's deployment loop starts.
/// Downstream distributions register additional controller factories here.
pub type InitHook = fn();

/// Optional second hook that lets downstream binaries inject a real
/// [`DebugSessionLoop`] implementation. Defaults to `None`, which leaves
/// the OSS no-op stub in place.
pub type DebugLoopHook = fn() -> Option<std::sync::Arc<dyn DebugSessionLoop>>;

/// Optional third hook that lets downstream binaries inject a real
/// [`AccessRequestSyncLoop`] (the access-request approval controller). Defaults
/// to `None`, which leaves the OSS no-op stub in place.
pub type AccessRequestSyncLoopHook = fn() -> Option<std::sync::Arc<dyn AccessRequestSyncLoop>>;

/// Optional fourth hook that lets downstream binaries inject a real
/// [`OperationsExecLoop`] (pull-mode operations executor). Defaults to `None`,
/// so the OSS operator runs no authorized operations commands.
pub type OperationsExecLoopHook = fn() -> Option<std::sync::Arc<dyn OperationsExecLoop>>;

/// Optional fifth hook that lets downstream binaries inject a real
/// [`OperationsSyncHandler`] (downloads/hot-reloads the plugin registry
/// toward the sync loop's target bundle set and reports the loaded catalog
/// back). Takes the resolved data directory (after CLI/env/default
/// resolution — see [`OperatorConfig::data_dir`]) so the handler downloads
/// into the same directory the rest of the operator's state lives in,
/// rather than independently re-deriving it from `DATA_DIR`/a hardcoded
/// default and risking a mismatch with `--data-dir`. Defaults to `None`, so
/// the OSS operator reports nothing.
///
/// Also takes the operations this Operator declares through
/// `OPERATOR_OPERATIONS`, so the handler can resolve their setting values
/// from the local environment.
pub type OperationsSyncHandlerHook = fn(
    data_dir: &str,
    operations: Option<&alien_core::OperationsConfig>,
) -> Option<std::sync::Arc<dyn OperationsSyncHandler>>;

const NOOP_INIT: InitHook = || {};
const NOOP_DEBUG_LOOP_HOOK: DebugLoopHook = || None;
const NOOP_ACCESS_REQUEST_LOOP_HOOK: AccessRequestSyncLoopHook = || None;
const NOOP_OPERATIONS_EXEC_LOOP_HOOK: OperationsExecLoopHook = || None;
const NOOP_OPERATIONS_SYNC_HANDLER_HOOK: OperationsSyncHandlerHook = |_data_dir, _operations| None;

#[derive(Debug, PartialEq, Eq)]
enum StartupDeploymentId {
    Stored(String),
    Configured(String),
    Initialize,
}

/// CLI entry point. Parses args, sets up tracing/panic hooks, runs the
/// operator until SIGTERM/SIGINT/Ctrl-C. Calls `init_hook` once before the
/// deployment loop starts. The OSS `alien-operator` binary passes a no-op
/// hook; downstream binaries that wrap this entry point pass a hook that
/// registers their additional controllers.
pub fn cli_main_with_hook(init_hook: InitHook) {
    cli_main_with_hooks(init_hook, NOOP_DEBUG_LOOP_HOOK);
}

/// Like [`cli_main_with_hook`] but also accepts a [`DebugLoopHook`] so
/// downstream binaries can inject a real [`DebugSessionLoop`]. Injects no
/// operations approval controller (OSS no-op stub).
pub fn cli_main_with_hooks(init_hook: InitHook, debug_loop_hook: DebugLoopHook) {
    cli_main_with_all_loops(
        init_hook,
        debug_loop_hook,
        NOOP_ACCESS_REQUEST_LOOP_HOOK,
        NOOP_OPERATIONS_EXEC_LOOP_HOOK,
        NOOP_OPERATIONS_SYNC_HANDLER_HOOK,
    );
}

/// Full-control CLI entry point: injects the init hook plus the pluggable loops
/// (debug-session, access-request approval, pull-mode operations executor, and
/// operations-bundle sync handler). Downstream binaries call this to wire in
/// their real implementations; the OSS binary uses no-op hooks.
pub fn cli_main_with_all_loops(
    init_hook: InitHook,
    debug_loop_hook: DebugLoopHook,
    access_request_loop_hook: AccessRequestSyncLoopHook,
    operations_exec_loop_hook: OperationsExecLoopHook,
    operations_sync_handler_hook: OperationsSyncHandlerHook,
) {
    // rustls 0.23 with both `aws-lc-rs` (pulled by aws-sdk) and `ring`
    // (pulled by other deps) present in the tree can't auto-pick a provider
    // and panics on first TLS use ("Could not automatically determine the
    // process-level CryptoProvider"). Install one explicitly before any
    // rustls-backed client (reqwest, tokio-tungstenite, aws-sdk) is touched.
    // Ignoring `Err` makes this idempotent across re-invocations in tests.
    install_tls_provider();

    // `setup-credential` runs next to a live Operator (kubectl exec), so it
    // skips the instance lock and tracing and has its own flags.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "setup-credential")
    {
        std::process::exit(crate::setup_credential::main(std::env::args_os().skip(2)));
    }

    // `verify-workload-patch-policy` is the chart's install-time check; it needs
    // no state, lock or tracing.
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "verify-workload-patch-policy")
    {
        std::process::exit(crate::workload_patch_probe::main(
            std::env::args_os().skip(2),
        ));
    }

    let OperatorCliArgs {
        args,
        operator_image,
    } = OperatorCliArgs::parse();

    #[cfg(windows)]
    if args.service {
        windows_entry::run_as_service(
            init_hook,
            debug_loop_hook,
            access_request_loop_hook,
            operations_exec_loop_hook,
            operations_sync_handler_hook,
        );
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    if let Err(e) = rt.block_on(run(
        args,
        operator_image,
        init_hook,
        debug_loop_hook,
        access_request_loop_hook,
        operations_exec_loop_hook,
        operations_sync_handler_hook,
    )) {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}

/// Convenience wrapper: [`cli_main_with_hook`] with a no-op init hook.
pub fn cli_main() {
    cli_main_with_hook(NOOP_INIT);
}

async fn run(
    args: Args,
    operator_image: OperatorImageArgs,
    init_hook: InitHook,
    debug_loop_hook: DebugLoopHook,
    access_request_loop_hook: AccessRequestSyncLoopHook,
    operations_exec_loop_hook: OperationsExecLoopHook,
    operations_sync_handler_hook: OperationsSyncHandlerHook,
) -> Result<()> {
    run_operator_cli(
        args,
        operator_image,
        init_hook,
        debug_loop_hook,
        access_request_loop_hook,
        operations_exec_loop_hook,
        operations_sync_handler_hook,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_operator_cli(
    mut args: Args,
    operator_image_args: OperatorImageArgs,
    init_hook: InitHook,
    debug_loop_hook: DebugLoopHook,
    access_request_loop_hook: AccessRequestSyncLoopHook,
    operations_exec_loop_hook: OperationsExecLoopHook,
    operations_sync_handler_hook: OperationsSyncHandlerHook,
) -> Result<()> {
    let packaged_config = load_operator_package_config()?;

    args.operator_name = args
        .operator_name
        .or_else(|| env_string("OPERATOR_NAME"))
        .or_else(|| {
            packaged_config
                .as_ref()
                .and_then(|config| config.name.clone())
        });
    args.encryption_key_file = args
        .encryption_key_file
        .or_else(|| env_path("OPERATOR_ENCRYPTION_KEY_FILE"));
    args.collector_token_file = args
        .collector_token_file
        .or_else(|| env_path("COLLECTOR_TOKEN_FILE"));

    setup_tracing(args.verbose);

    if let Some(config) = packaged_config.as_ref() {
        info!(
            name = ?config.name,
            display_name = ?config.display_name,
            brand = ?config.brand,
            env_prefix = ?config.env_prefix,
            label_domain = ?config.label_domain,
            "Loaded packaged operator configuration"
        );
    }

    let operator_image = parse_operator_image_report(&operator_image_args)?;

    // Run the extension hook before any operator state is touched. Idempotent.
    init_hook();

    let data_dir = args
        .data_dir
        .unwrap_or_else(|| "/var/lib/operator".to_string());
    let data_dir_path = PathBuf::from(&data_dir);

    let _lock = InstanceLock::acquire(&data_dir_path)
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to acquire instance lock in '{}'", data_dir),
        })?;

    install_panic_hook(&data_dir_path);

    info!("Starting operator (pull model)");
    info!("   Platform: {}", args.platform);
    info!("   Data directory: {}", data_dir);

    // The token is only needed until the operator is enrolled. A release
    // upgraded without it has no token file, and the saved identity is enough.
    let join_token = resolve_join_token(
        args.enrollment_token_file.as_deref(),
        args.enrollment_token.as_deref(),
    )
    .await?;
    refuse_owned_secret_with_identity_store(
        args.owned_secret.as_deref(),
        has_identity_store(
            args.identity_secret.as_deref(),
            args.identity_aws_secret.as_deref(),
        ),
    )?;
    refuse_encryption_key_with_identity_store(
        args.encryption_key_file.as_deref(),
        env_string("OPERATOR_ENCRYPTION_KEY").is_some(),
        has_identity_store(
            args.identity_secret.as_deref(),
            args.identity_aws_secret.as_deref(),
        ),
    )?;
    let owned_values = load_owned_secret(
        args.owned_secret.as_deref(),
        &args.owned_secret_keys,
        args.migration_secret.as_deref(),
        args.namespace.as_deref(),
        &data_dir_path,
    )
    .await?;
    let (db, encryption_key) = match owned_values.get("encryption-key") {
        Some(key) => (
            crate::db::OperatorDb::new(&data_dir, key).await?,
            key.clone(),
        ),
        None => {
            open_operator_db(
                &data_dir,
                args.identity_secret.as_deref(),
                args.identity_aws_secret.as_deref(),
                args.namespace.clone(),
                args.encryption_key_file.as_deref(),
                args.data_persistent,
                join_token.is_some(),
            )
            .await?
        }
    };
    let db = std::sync::Arc::new(db);
    db.set_telemetry_queue_cap(args.otlp_max_queued_bytes);
    // The manager an Operator talks to is fixed by its installation. A Secret that
    // names another one, or one that is not HTTPS, is refused before anything is sent.
    if args.identity_secret.is_some() || args.identity_aws_secret.is_some() {
        let configured = join_token
            .as_ref()
            .map(|token| token.manager_url.as_str())
            .or(args.sync_url.as_deref())
            .or_else(|| {
                packaged_config
                    .as_ref()
                    .and_then(|config| config.manager_url.as_deref())
            });
        check_saved_manager(configured, db.read_daily_identity().await?.as_ref())?;
    }
    // A token for another manager never overrides an enrolled operator.
    let join_token =
        join_token_for_saved_identity(join_token, db.read_daily_identity().await?.as_ref());

    let cli_sync_token = load_sync_token(args.sync_token_file.as_deref()).await?;
    let collector_token = match owned_values.get("collector-token") {
        Some(token) => Some(token.clone()),
        None => load_collector_token(args.collector_token_file.as_deref()).await?,
    };

    let effective_sync_url = join_token
        .as_ref()
        .map(|token| token.manager_url.clone())
        .or(args.sync_url)
        .or_else(|| packaged_config.as_ref().and_then(|c| c.manager_url.clone()));
    if let Some(url) = effective_sync_url.as_deref() {
        if let Some(warning) = plain_http_url_warning(url) {
            warn!("{warning}");
        }
    }
    let effective_sync_token =
        cli_sync_token.or_else(|| packaged_config.as_ref().and_then(|c| c.token.clone()));
    let configured_deployment_id = args.deployment_id.or_else(|| {
        packaged_config
            .as_ref()
            .and_then(|c| c.deployment_id.clone())
    });
    let operator_scope = args.operator_scope.or_else(|| args.namespace.clone());
    let operator_permission = args.operator_permission;
    let operator_setup_method = args.operator_setup_method;
    let release_signing = release_signing(
        args.platform,
        args.namespace.as_deref(),
        args.operator_helm_release.as_deref(),
        &db,
    )
    .await?;
    let helm_release = args
        .operator_helm_release
        .zip(args.namespace.clone())
        .map(|(name, namespace)| HelmRelease { name, namespace });
    let stack_input_values_json = load_config_value(
        None,
        args.stack_input_values_file.as_deref(),
        "stack input values",
        false,
    )
    .await?;
    let stack_input_values = parse_json_opt::<serde_json::Map<String, serde_json::Value>>(
        stack_input_values_json,
        "stack input values",
    )?
    .unwrap_or_default();
    let pinned_legacy_label_domain = env_string("ALIEN_RUNTIME_LEGACY_DEPLOYMENT_LABEL_KEY")
        .map(|key| {
            key.strip_suffix("/deployment")
                .filter(|domain| !domain.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    AlienError::new(ErrorData::ConfigurationError {
                        message:
                            "ALIEN_RUNTIME_LEGACY_DEPLOYMENT_LABEL_KEY must end with /deployment"
                                .to_string(),
                    })
                })
        })
        .transpose()?;

    if args.identity_enrollment_code_file.is_none()
        && args.manager_audience.is_none()
        && join_token.is_none()
    {
        enroll_with_deployment_token(
            &db,
            args.platform,
            args.data_persistent,
            effective_sync_url.as_deref(),
            effective_sync_token.as_deref(),
            args.sync_token_revision,
        )
        .await?;
    }
    let stored_identity = db.read_daily_identity().await?;
    let enrolled_at_start = stored_identity
        .as_ref()
        .is_some_and(|identity| !identity.deployment_id.is_empty());
    if (args.enrollment_token_file.is_some() || args.enrollment_token.is_some())
        && join_token.is_none()
        && !stored_identity
            .as_ref()
            .is_some_and(|identity| !identity.deployment_id.is_empty())
    {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "This operator has no saved identity and no enrollment token. Install with the enrollment token (or a Secret that holds it under the key `token`); a token is used once, so issue a new one if it was already used.".into(),
        }));
    }
    // A key saved before its enrollment finished is no identity yet.
    let sync_config = if args.identity_enrollment_code_file.is_some()
        || join_token.is_some()
        || stored_identity
            .as_ref()
            .is_some_and(|identity| !identity.deployment_id.is_empty())
        || args.manager_audience.is_some()
    {
        let manager_url = effective_sync_url
            .or_else(|| {
                stored_identity
                    .as_ref()
                    .map(|identity| identity.manager_url.clone())
            })
            .ok_or_else(|| {
                AlienError::new(ErrorData::ConfigurationError {
                    message: "Component enrollment requires a manager URL".into(),
                })
            })?;
        // An enrolled operator keeps the audience it enrolled with: a later
        // token may spell the same manager URL differently.
        let audience = stored_identity
            .as_ref()
            .filter(|identity| !identity.deployment_id.is_empty())
            .map(|identity| identity.audience.clone())
            .or_else(|| join_token.as_ref().map(|token| token.manager_url.clone()))
            .or(args.manager_audience)
            .or_else(|| {
                stored_identity
                    .as_ref()
                    .map(|identity| identity.audience.clone())
            })
            .ok_or_else(|| {
                AlienError::new(ErrorData::ConfigurationError {
                    message: "Component enrollment requires the configured manager audience".into(),
                })
            })?;
        let code = match &join_token {
            Some(token) => token.code.clone(),
            None => load_sync_token(args.identity_enrollment_code_file.as_deref())
                .await?
                .unwrap_or_default(),
        };
        let enrolled_before = stored_identity
            .as_ref()
            .is_some_and(|identity| !identity.deployment_id.is_empty());
        let identity = std::sync::Arc::new(crate::daily_identity::DailyIdentity::new(db.clone())?);
        let (deployment_id, token) = identity
            .clone()
            .connect(crate::daily_identity::EnrollmentRequest {
                manager_url: &manager_url,
                audience: &audience,
                code: &code,
                deployment_id: configured_deployment_id.as_deref(),
            })
            .await
            .map_err(|error| {
                if join_token.is_some() && !enrolled_before && identity.code_was_refused() {
                    return AlienError::new(ErrorData::ConfigurationError {
                        message: "The enrollment token was already used, has expired or is not valid, and this operator has no saved identity. Issue a new enrollment token and install again with it.".into(),
                    });
                }
                error
            })?;
        // A start from an empty cache has no deployment state yet; an
        // observe-only environment starts as running, as it does when it
        // registers itself.
        if starts_observe_only(
            has_identity_store(
                args.identity_secret.as_deref(),
                args.identity_aws_secret.as_deref(),
            ),
            join_token.is_some(),
            args.initial_desired_release,
        ) && db.get_deployment_state().await?.is_none()
        {
            db.set_deployment_state(&observe_only_initial_state(
                args.platform,
                args.base_platform,
            ))
            .await?;
        }
        if configured_deployment_id
            .as_ref()
            .is_some_and(|expected| expected != &deployment_id)
        {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "Enrolled component belongs to another deployment".into(),
            }));
        }
        Some(crate::SyncConfig {
            url: manager_url
                .parse()
                .into_alien_error()
                .context(ErrorData::ConfigurationError {
                    message: "Invalid manager URL".into(),
                })?,
            token,
        })
    } else {
        match (effective_sync_url, effective_sync_token) {
            (Some(sync_url_str), Some(mut sync_token)) => {
                let sync_url = sync_url_str
                    .parse::<url::Url>()
                    .into_alien_error()
                    .context(ErrorData::ConfigurationError {
                        message: "Invalid sync URL".to_string(),
                    })?;

                info!("   Sync URL: {}", sync_url);

                match select_startup_deployment_id(
                    db.get_deployment_id().await?,
                    configured_deployment_id,
                    &data_dir,
                )? {
                    StartupDeploymentId::Stored(stored_deployment_id) => {
                        info!("   Using stored deployment ID: {}", stored_deployment_id);
                        if args.sync_token_revision > db.get_sync_token_revision().await? {
                            // Never consume a registration token as a rotation: initialize would
                            // otherwise create a new identity before we could reject the response.
                            if !has_deployment_token_prefix(&sync_token) {
                                return Err(AlienError::new(ErrorData::ConfigurationError {
                                message: "Credential rotation requires a deployment-scoped token, not a setup token".to_string(),
                            }));
                            }
                            let (verified_id, replacement) = initialize_with_manager(
                                &sync_url,
                                &sync_token,
                                args.platform,
                                args.base_platform,
                                args.operator_name.as_deref(),
                                args.operator_resource_prefix.as_deref(),
                                args.operator_setup_item.as_deref(),
                                operator_scope.as_deref(),
                                operator_permission.as_deref(),
                                operator_setup_method.as_deref(),
                                helm_release.as_ref(),
                                release_signing.as_ref(),
                                InitialDesiredReleaseArg::None,
                                &stack_input_values,
                            )
                            .await?;
                            if verified_id != stored_deployment_id || replacement.is_some() {
                                return Err(AlienError::new(ErrorData::ConfigurationError {
                                message: "Replacement credential does not belong to the stored deployment; local credentials were not changed".to_string(),
                            }));
                            }
                            db.rotate_sync_token(&sync_token, args.sync_token_revision)
                                .await?;
                            info!(
                                revision = args.sync_token_revision,
                                "Stored replacement deployment credential"
                            );
                        }
                        if let Some(stored_sync_token) = db.get_sync_token().await? {
                            info!("   Using stored deployment-scoped sync token");
                            sync_token = stored_sync_token;
                        }
                    }
                    StartupDeploymentId::Configured(deployment_id) => {
                        if args.sync_token_revision > 0 {
                            return Err(AlienError::new(ErrorData::ConfigurationError {
                                message: "Credential rotation requires an existing identity volume"
                                    .to_string(),
                            }));
                        }
                        info!("   Using configured deployment ID: {}", deployment_id);
                        db.set_deployment_id(&deployment_id).await?;
                    }
                    StartupDeploymentId::Initialize => {
                        if args.sync_token_revision > 0 {
                            return Err(AlienError::new(ErrorData::ConfigurationError {
                                message: "Credential rotation requires an existing identity volume"
                                    .to_string(),
                            }));
                        }
                        info!("   First startup, initializing with manager...");

                        let (initialized_deployment_id, deployment_token) =
                            initialize_with_manager(
                                &sync_url,
                                &sync_token,
                                args.platform,
                                args.base_platform,
                                args.operator_name.as_deref(),
                                args.operator_resource_prefix.as_deref(),
                                args.operator_setup_item.as_deref(),
                                operator_scope.as_deref(),
                                operator_permission.as_deref(),
                                operator_setup_method.as_deref(),
                                helm_release.as_ref(),
                                release_signing.as_ref(),
                                args.initial_desired_release,
                                &stack_input_values,
                            )
                            .await?;

                        sync_token = persist_initialized_manager_identity(
                            &db,
                            &initialized_deployment_id,
                            deployment_token,
                            &sync_token,
                            args.platform,
                            args.base_platform,
                            args.initial_desired_release,
                        )
                        .await?;

                        info!(
                            "   Initialized successfully, deployment ID: {}",
                            initialized_deployment_id
                        );
                    }
                }

                Some(crate::SyncConfig {
                    url: sync_url,
                    token: sync_token,
                })
            }
            (None, None) => {
                warn!("   Running in airgapped mode (no sync server connection)");
                // Air-gapped deployments are registered by the vendor; the bundle
                // carries the deployment ID the Operator reports under.
                if db.get_deployment_id().await?.is_none() {
                    if let Some(deployment_id) = &configured_deployment_id {
                        db.set_deployment_id(deployment_id).await?;
                    }
                }
                None
            }
            (Some(_), None) => {
                return Err(AlienError::new(ErrorData::ConfigurationError {
                    message: "Sync token is required when sync URL is provided".to_string(),
                }));
            }
            (None, Some(_)) => {
                return Err(AlienError::new(ErrorData::ConfigurationError {
                    message: "Sync URL is required when sync token is provided".to_string(),
                }));
            }
        }
    };

    let external_bindings_json = load_config_value(
        args.external_bindings,
        args.external_bindings_file.as_deref(),
        "external bindings",
        true,
    )
    .await?;
    let external_bindings = parse_json_opt::<alien_core::ExternalBindings>(
        external_bindings_json,
        "external bindings",
    )?;
    let public_endpoints_json = load_config_value(
        args.public_endpoints,
        args.public_endpoints_file.as_deref(),
        "public endpoints",
        false,
    )
    .await?;
    let public_endpoints =
        parse_json_opt::<PublicEndpointUrls>(public_endpoints_json, "public endpoints")?;
    if let Some(public_endpoints) = public_endpoints.as_ref() {
        validate_public_endpoint_urls(public_endpoints).context(ErrorData::ConfigurationError {
            message: "Invalid public endpoints configuration".to_string(),
        })?;
    }
    let stack_settings_json = load_config_value(
        args.stack_settings,
        args.stack_settings_file.as_deref(),
        "stack settings",
        false,
    )
    .await?;
    let mut stack_settings =
        parse_json_opt::<alien_core::StackSettings>(stack_settings_json, "stack settings")?
            .unwrap_or_default();

    stack_settings = stack_settings_with_bindings(stack_settings, external_bindings);
    let chart_default_bindings = parse_json_opt::<alien_core::ExternalBindings>(
        args.chart_default_bindings,
        "chart default bindings",
    )?;
    let operations = parse_operator_operations(args.operations)?;
    let installed_setup = installed_setup_from_args(
        args.setup_release_file.clone(),
        args.setup_target.clone(),
        args.setup_fingerprint.clone(),
        args.setup_fingerprint_version,
        helm_release
            .as_ref()
            .map(|r| (r.name.clone(), r.namespace.clone())),
    )?;

    let operator_config = OperatorConfig::builder()
        .platform(args.platform)
        .maybe_base_platform(args.base_platform)
        .maybe_agent_name(args.operator_name)
        .maybe_operator_permission(operator_permission)
        .maybe_sync(sync_config)
        .data_dir(data_dir)
        .encryption_key(encryption_key)
        .sync_interval_seconds(
            args.sync_interval
                .or_else(|| {
                    packaged_config
                        .as_ref()
                        .map(|config| config.sync_interval_secs)
                })
                .unwrap_or(30),
        )
        .otlp_server_port(args.otlp_port)
        .otlp_server_host(args.otlp_host)
        .maybe_namespace(args.namespace)
        .maybe_label_selector(args.operator_label_selector)
        .observe_all_namespaces(args.operator_observe_all_namespaces)
        .dynamic_containers(args.operator_dynamic_containers)
        .maybe_app_version(args.operator_release_version)
        .maybe_label_domain(
            args.operator_label_domain
                .or(pinned_legacy_label_domain)
                .or_else(|| {
                    packaged_config.as_ref().and_then(|config| {
                        config.label_domain.clone().or_else(|| config.brand.clone())
                    })
                }),
        )
        .maybe_collector_token(collector_token)
        .maybe_public_endpoints(public_endpoints)
        .stack_settings(stack_settings)
        .maybe_chart_default_bindings(chart_default_bindings)
        .maybe_image_registry(args.image_registry.clone().filter(|r| !r.trim().is_empty()))
        .image_pull_secrets(
            args.image_pull_secrets
                .iter()
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect(),
        )
        .maybe_operations(operations)
        .maybe_installed_setup(installed_setup)
        .maybe_setup_release_file(args.setup_release_file.clone())
        .maybe_setup_fingerprint_file(args.setup_fingerprint_file.clone())
        .local_debug_enabled(args.enable_local_debug)
        .maybe_self_update_deployment(args.self_update_deployment)
        .maybe_registry_secret(args.registry_secret)
        .maybe_resource_prefix(args.operator_resource_prefix.clone())
        .maybe_airgap_target_secret(args.airgap_target_secret)
        .maybe_airgap_status_secret(args.airgap_status_secret)
        .maybe_local_debug_shell_command(args.local_debug_shell_command)
        .maybe_release_signing(release_signing)
        .stack_input_values(stack_input_values.clone())
        .build();

    let cancel = CancellationToken::new();

    let signal_cancel = cancel.clone();
    let signal_db = db.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        info!("Received shutdown signal");
        // A terminating pod must not write its identity into a Secret that a
        // newer install has created since.
        signal_db.stop_identity_writes();
        signal_cancel.cancel();
    });

    let service_provider: Option<std::sync::Arc<dyn alien_infra::PlatformServiceProvider>> =
        if args.platform == alien_core::Platform::Local {
            let data_path = std::path::Path::new(&operator_config.data_dir);
            let local_bindings = alien_local::LocalBindingsProvider::new(data_path).context(
                ErrorData::ConfigurationError {
                    message: "Failed to create LocalBindingsProvider".to_string(),
                },
            )?;
            Some(std::sync::Arc::new(
                alien_infra::DefaultPlatformServiceProvider::with_local_bindings(local_bindings),
            ))
        } else {
            None
        };

    let operations_sync_handler = operations_sync_handler_hook(
        &operator_config.data_dir,
        operator_config.operations.as_ref(),
    );
    let enrolled_by_token = install_collects_host(&db, join_token.is_some()).await?;
    let host_logs = crate::host_logs::config_from_env()?;
    let runtime_options = OperatorRuntimeOptions {
        readiness_server_port: crate::readiness_server_port_from_env()?,
        identity_initialized_config_map: crate::identity_initialized_config_map_from_env()?,
        runtime_deployment_scope: crate::runtime_deployment_scope_from_env()?,
        pod_log_collection: crate::pod_logs::config_from_env()?,
        host_logs,
        host_inventory: crate::host_logs::inventory_config(host_logs, enrolled_by_token),
        ecs: crate::ecs::config_from_env()?.map(|mut ecs| {
            ecs.enrolled_at_start = enrolled_at_start;
            ecs
        }),
    };
    run_operator_with_cancel_and_loops_and_runtime(
        operator_config,
        operator_image,
        service_provider,
        debug_loop_hook(),
        access_request_loop_hook(),
        operations_exec_loop_hook(),
        operations_sync_handler,
        cancel,
        runtime_options,
        // The loops always use the database opened here: it carries the identity store when one
        // is selected, and the settings made on it (such as the telemetry queue cap). A second
        // database opened by the loops would read no identity and ignore those settings.
        Some(db.clone()),
    )
    .await?;

    Ok(())
}

/// Whether this is a new install that reports its host: no enrolled identity
/// exists yet, so the token is spent on this start. An enrolled identity keeps
/// the choice saved when it was made; a token still present in the environment
/// of an earlier install does not change it. This does not start any log source.
async fn install_collects_host(
    db: &std::sync::Arc<crate::db::OperatorDb>,
    token_given: bool,
) -> Result<bool> {
    Ok(
        match db
            .read_daily_identity()
            .await?
            .filter(|identity| !identity.deployment_id.is_empty())
        {
            Some(identity) => identity.collects_host,
            None => token_given,
        },
    )
}

/// The Operator sends its deployment token to the manager URL. An `http` URL still works,
/// so the Operator only warns about it.
fn plain_http_url_warning(url: &str) -> Option<String> {
    let (scheme, _) = url.split_once("://")?;
    (!scheme.eq_ignore_ascii_case("https")).then(|| {
        format!(
            "The manager URL {url} is not https, so the deployment token is sent in clear text. \
             Set the manager URL to its https:// address."
        )
    })
}

// This only excludes setup/admin credentials before initialize can create an identity.
// Both manager token formats still require authenticated exact-deployment verification.
/// An Operator installed with a deployment token (an older chart, often
/// moved to this image by self-update) enrolls with that token once and then
/// runs on its daily key. Without a code from the manager it keeps the token.
async fn enroll_with_deployment_token(
    db: &std::sync::Arc<crate::db::OperatorDb>,
    platform: Platform,
    data_persistent: Option<bool>,
    sync_url: Option<&str>,
    configured_token: Option<&str>,
    sync_token_revision: u64,
) -> Result<()> {
    // Workloads on Local have no credential path once the Operator is
    // enrolled: a Container is refused for lack of access to a credential file.
    // Local is for development, so it keeps its token.
    if platform == Platform::Local {
        return Ok(());
    }
    // A key saved in a temporary directory is lost with the Pod, and once the
    // manager revokes the token nothing else can enroll the replacement. A
    // chart that does not say (an older one) counts as persistent.
    if data_persistent == Some(false) {
        return Ok(());
    }
    if db
        .read_daily_identity()
        .await?
        .is_some_and(|identity| !identity.deployment_id.is_empty())
    {
        return Ok(());
    }
    let (Some(sync_url), Some(deployment_id)) = (sync_url, db.get_deployment_id().await?) else {
        return Ok(());
    };
    // A pending token rotation runs first, in token mode.
    if sync_token_revision > db.get_sync_token_revision().await? {
        return Ok(());
    }
    let token = match db.get_sync_token().await? {
        Some(stored) => stored,
        None => match configured_token.filter(|token| has_deployment_token_prefix(token)) {
            Some(configured) => configured.to_string(),
            None => return Ok(()),
        },
    };
    let identity = crate::daily_identity::DailyIdentity::new(db.clone())?;
    match identity
        .enroll_with_deployment_token(sync_url, &deployment_id, &token)
        .await
    {
        Ok(true) => {
            info!("   Enrolled with the deployment token; using the daily key");
            return Ok(());
        }
        Ok(false) => info!("   Manager issued no enrollment code; using the deployment token"),
        Err(error) => {
            // A key saved after an uncertain answer is kept, so the next start
            // can prove it. The Operator runs on its token meanwhile.
            warn!(error = %error, "Enrollment with the deployment token failed; using the token");
            return Ok(());
        }
    }
    // Drop a key left by an earlier attempt that stopped halfway, so the
    // Operator starts in token mode.
    db.clear_unenrolled_daily_identity().await
}

fn has_deployment_token_prefix(token: &str) -> bool {
    token.starts_with("ax_dep_") || token.starts_with("ax_deploy_")
}

fn select_startup_deployment_id(
    stored_deployment_id: Option<String>,
    configured_deployment_id: Option<String>,
    data_dir: &str,
) -> Result<StartupDeploymentId> {
    match (stored_deployment_id, configured_deployment_id) {
        (Some(stored), Some(configured)) if stored != configured => {
            Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "Operator data directory '{}' is already initialized for deployment '{}', but this service was configured for deployment '{}'. Use the original deployment name/token for this host, or stop the service and clear the data directory before assigning this host to a different deployment.",
                    data_dir, stored, configured
                ),
            }))
        }
        (Some(stored), _) => Ok(StartupDeploymentId::Stored(stored)),
        (None, Some(configured)) => Ok(StartupDeploymentId::Configured(configured)),
        (None, None) => Ok(StartupDeploymentId::Initialize),
    }
}

async fn persist_initialized_manager_identity(
    db: &crate::db::OperatorDb,
    deployment_id: &str,
    replacement_token: Option<String>,
    configured_sync_token: &str,
    platform: Platform,
    base_platform: Option<Platform>,
    initial_desired_release: InitialDesiredReleaseArg,
) -> Result<String> {
    if replacement_token.is_some() {
        info!("   Received deployment-scoped token from manager");
    }
    let initial_state = (initial_desired_release == InitialDesiredReleaseArg::None)
        .then(|| observe_only_initial_state(platform, base_platform));
    db.persist_initialized_identity(
        deployment_id,
        initial_state.as_ref(),
        replacement_token.as_deref(),
    )
    .await?;
    Ok(replacement_token.unwrap_or_else(|| configured_sync_token.to_string()))
}

fn observe_only_initial_state(
    platform: Platform,
    base_platform: Option<Platform>,
) -> DeploymentState {
    DeploymentState {
        platform,
        status: DeploymentStatus::Running,
        current_release: None,
        target_release: None,
        stack_state: None,
        error: None,
        environment_info: None,
        runtime_metadata: None,
        retry_requested: false,
        protocol_version: alien_core::deployment_protocol_version_for_platform(
            platform,
            base_platform,
        ),
    }
}

/// Protected mode is on when the chart wrote signing settings to the kept
/// ConfigMap `<release>-signing` in the Operator's namespace; the Operator
/// reads it and the cluster's identity itself. An Operator whose ledger holds
/// a trust root refuses to start without those settings.
async fn release_signing(
    platform: Platform,
    namespace: Option<&str>,
    release: Option<&str>,
    db: &crate::db::OperatorDb,
) -> Result<Option<crate::protected::ReleaseSigning>> {
    let stored = db.get_signing_trust().await?;
    let (Platform::Kubernetes, Some(namespace), Some(release)) = (platform, namespace, release)
    else {
        if let Some(stored) = stored.filter(|stored| stored.ledger.is_sticky()) {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "this install accepted signed state under fingerprint {}, but the Operator has no Kubernetes namespace and Helm release to find its signing settings",
                    stored.ledger.fingerprint.unwrap_or_default()
                ),
            }));
        }
        return Ok(None);
    };
    let client = alien_k8s_clients::KubernetesClient::new(
        <alien_k8s_clients::KubernetesClientConfig as alien_k8s_clients::KubernetesClientConfigExt>::try_incluster()
            .await
            .context(ErrorData::ConfigurationError {
                message: "loading in-cluster credentials to read the signing settings".to_string(),
            })?,
    )
    .await
    .context(ErrorData::ConfigurationError {
        message: "creating the Kubernetes client to read the signing settings".to_string(),
    })?;
    let client = std::sync::Arc::new(client);
    let ledger = std::sync::Arc::new(crate::protected::ConfigMapLedger {
        client: client.clone(),
        namespace: namespace.to_string(),
        name: crate::protected::ledger_config_map(release),
    });
    let Some((signing, kept)) = crate::protected::find_signing(
        &crate::protected::KubernetesReads(client.as_ref()),
        ledger,
        namespace,
        release,
        stored.as_ref(),
    )
    .await?
    else {
        return Ok(None);
    };
    // The install's ledger rises to what the database held, and the
    // database to what the install's ledger held.
    signing.ledger.store(&kept.ledger).await?;
    db.set_signing_trust(&kept).await?;
    Ok(Some(signing))
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate()).expect("failed to install SIGTERM handler");
    let mut sigint = signal(SignalKind::interrupt()).expect("failed to install SIGINT handler");

    tokio::select! {
        _ = sigterm.recv() => {},
        _ = sigint.recv() => {},
    }
}

#[cfg(windows)]
async fn wait_for_shutdown_signal() {
    tokio::signal::ctrl_c()
        .await
        .expect("failed to install Ctrl+C handler");
}

fn install_panic_hook(data_dir: &PathBuf) {
    let panic_log_path = data_dir.join("panic.log");
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            s.to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "unknown panic payload".to_string()
        };

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());

        let timestamp = chrono::Utc::now().to_rfc3339();
        let msg = format!("[{}] PANIC at {}: {}\n", timestamp, location, payload);

        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&panic_log_path)
            .and_then(|mut f| {
                use std::io::Write;
                f.write_all(msg.as_bytes())
            });

        eprintln!("{}", msg);
    }));
}

#[cfg(windows)]
mod windows_entry {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;
    use tracing::error;
    use windows_service::{
        define_windows_service,
        service::{
            ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
            ServiceType,
        },
        service_control_handler::{self, ServiceControlHandlerResult},
        service_dispatcher,
    };

    const SERVICE_NAME: &str = "operator";

    define_windows_service!(ffi_service_main, service_main);

    /// Per-process slots holding the hooks the binary registered before entering
    /// the service dispatcher. The Win32 service entry point (`service_main`)
    /// takes no user arguments, so the hooks can't be threaded through as
    /// parameters — they ride these statics instead. Only one operator runs per
    /// process, so a single slot per hook is sufficient.
    static INIT_HOOK: std::sync::Mutex<Option<InitHook>> = std::sync::Mutex::new(None);
    static DEBUG_LOOP_HOOK: std::sync::Mutex<Option<DebugLoopHook>> = std::sync::Mutex::new(None);
    static ACCESS_REQUEST_LOOP_HOOK: std::sync::Mutex<Option<AccessRequestSyncLoopHook>> =
        std::sync::Mutex::new(None);
    static OPERATIONS_EXEC_LOOP_HOOK: std::sync::Mutex<Option<OperationsExecLoopHook>> =
        std::sync::Mutex::new(None);
    static OPERATIONS_SYNC_HANDLER_HOOK: std::sync::Mutex<Option<OperationsSyncHandlerHook>> =
        std::sync::Mutex::new(None);

    pub fn run_as_service(
        init_hook: InitHook,
        debug_loop_hook: DebugLoopHook,
        access_request_loop_hook: AccessRequestSyncLoopHook,
        operations_exec_loop_hook: OperationsExecLoopHook,
        operations_sync_handler_hook: OperationsSyncHandlerHook,
    ) -> ! {
        *INIT_HOOK.lock().expect("init hook lock") = Some(init_hook);
        *DEBUG_LOOP_HOOK.lock().expect("debug loop hook lock") = Some(debug_loop_hook);
        *ACCESS_REQUEST_LOOP_HOOK
            .lock()
            .expect("access-request loop hook lock") = Some(access_request_loop_hook);
        *OPERATIONS_EXEC_LOOP_HOOK
            .lock()
            .expect("operations-exec loop hook lock") = Some(operations_exec_loop_hook);
        *OPERATIONS_SYNC_HANDLER_HOOK
            .lock()
            .expect("operations-sync handler hook lock") = Some(operations_sync_handler_hook);
        service_dispatcher::start(SERVICE_NAME, ffi_service_main)
            .expect("failed to start service dispatcher");
        std::process::exit(0);
    }

    fn service_main(_args: Vec<std::ffi::OsString>) {
        let (stop_tx, stop_rx) = mpsc::channel();

        let status_handle =
            service_control_handler::register(SERVICE_NAME, move |control| match control {
                ServiceControl::Stop | ServiceControl::Shutdown => {
                    let _ = stop_tx.send(());
                    ServiceControlHandlerResult::NoError
                }
                ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
                _ => ServiceControlHandlerResult::NotImplemented,
            })
            .expect("failed to register service control handler");

        status_handle
            .set_service_status(ServiceStatus {
                service_type: ServiceType::OWN_PROCESS,
                current_state: ServiceState::Running,
                controls_accepted: ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                exit_code: ServiceExitCode::Win32(0),
                checkpoint: 0,
                wait_hint: Duration::default(),
                process_id: None,
            })
            .expect("failed to set running status");

        let init_hook = INIT_HOOK
            .lock()
            .expect("init hook lock")
            .unwrap_or(super::NOOP_INIT);
        let debug_loop_hook = DEBUG_LOOP_HOOK
            .lock()
            .expect("debug loop hook lock")
            .unwrap_or(super::NOOP_DEBUG_LOOP_HOOK);
        let access_request_loop_hook = ACCESS_REQUEST_LOOP_HOOK
            .lock()
            .expect("access-request loop hook lock")
            .unwrap_or(super::NOOP_ACCESS_REQUEST_LOOP_HOOK);
        let operations_exec_loop_hook = OPERATIONS_EXEC_LOOP_HOOK
            .lock()
            .expect("operations-exec loop hook lock")
            .unwrap_or(super::NOOP_OPERATIONS_EXEC_LOOP_HOOK);
        let operations_sync_handler_hook = OPERATIONS_SYNC_HANDLER_HOOK
            .lock()
            .expect("operations-sync handler hook lock")
            .unwrap_or(super::NOOP_OPERATIONS_SYNC_HANDLER_HOOK);
        let OperatorCliArgs {
            args,
            operator_image,
        } = OperatorCliArgs::parse();
        let cancel = CancellationToken::new();
        let cancel_for_stop = cancel.clone();

        std::thread::spawn(move || {
            let _ = stop_rx.recv();
            cancel_for_stop.cancel();
        });

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build tokio runtime");

        let exit_code = match rt.block_on(super::run(
            args,
            operator_image,
            init_hook,
            debug_loop_hook,
            access_request_loop_hook,
            operations_exec_loop_hook,
            operations_sync_handler_hook,
        )) {
            Ok(()) => 0,
            Err(e) => {
                error!(error = %e, "Operator exited with error");
                1
            }
        };

        let _ = status_handle.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: ServiceState::Stopped,
            controls_accepted: ServiceControlAccept::empty(),
            exit_code: ServiceExitCode::Win32(exit_code),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        });
    }
}

async fn initialize_with_manager(
    sync_url: &url::Url,
    token: &str,
    platform: Platform,
    base_platform: Option<Platform>,
    operator_name: Option<&str>,
    resource_prefix: Option<&str>,
    setup_item: Option<&str>,
    operator_scope: Option<&str>,
    operator_permission: Option<&str>,
    operator_setup_method: Option<&str>,
    helm_release: Option<&HelmRelease>,
    release_signing: Option<&crate::protected::ReleaseSigning>,
    initial_desired_release: InitialDesiredReleaseArg,
    input_values: &serde_json::Map<String, serde_json::Value>,
) -> Result<(String, Option<String>)> {
    use alien_manager_api::types::Platform as SdkPlatform;
    use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, USER_AGENT};

    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {}", token))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Invalid token format".to_string(),
            })?,
    );
    headers.insert(USER_AGENT, HeaderValue::from_static("operator"));

    let http_client = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to create HTTP client".to_string(),
        })?;

    let base_url = sync_url.as_str().trim_end_matches('/');
    let client = alien_manager_api::Client::new_with_client(base_url, http_client);

    let sdk_platform = |platform| match platform {
        Platform::Aws => SdkPlatform::Aws,
        Platform::Gcp => SdkPlatform::Gcp,
        Platform::Azure => SdkPlatform::Azure,
        Platform::Kubernetes => SdkPlatform::Kubernetes,
        Platform::Machines => SdkPlatform::Machines,
        Platform::Local => SdkPlatform::Local,
        Platform::Test => SdkPlatform::Test,
    };

    let default_name = operator_name.map(|s| s.to_string()).or_else(|| {
        std::env::var("HOSTNAME")
            .ok()
            .or_else(|| hostname::get().ok().and_then(|h| h.into_string().ok()))
    });

    let sdk_initial_desired_release = match initial_desired_release {
        InitialDesiredReleaseArg::Active => alien_manager_api::types::InitialDesiredRelease::Active,
        InitialDesiredReleaseArg::None => alien_manager_api::types::InitialDesiredRelease::None,
    };
    let mut builder = client.initialize().body_map(|b| {
        b.platform(sdk_platform(platform))
            .initial_desired_release(sdk_initial_desired_release)
            .input_values(input_values.clone())
    });

    if let Some(base_platform) = base_platform {
        builder = builder.body_map(|b| b.base_platform(sdk_platform(base_platform)));
    }
    if let Some(name) = default_name {
        builder = builder.body_map(|b| b.name(name));
    }
    if let Some(resource_prefix) = resource_prefix {
        builder = builder.body_map(|b| b.resource_prefix(resource_prefix.to_string()));
    }
    if let Some(setup_item) = setup_item {
        builder = builder.body_map(|b| b.setup_item(setup_item.to_string()));
    }
    if let Some(scope) = operator_scope {
        builder = builder.body_map(|b| b.scope(scope.to_string()));
    }
    if let Some(permission) = operator_permission {
        builder = builder.body_map(|b| b.permission(permission.to_string()));
    }
    if let Some(setup_method) = operator_setup_method {
        builder = builder.body_map(|b| b.setup_method(setup_method.to_string()));
    }
    if let Some(helm_release) = helm_release {
        builder = builder.body_map(|b| b.helm_release(helm_release.clone()));
    }
    // A protected install tells the manager what it pinned, so the manager sends it the signed
    // config. The manager keeps this only on a deployment it creates here, and the install
    // enforces its own settings whatever the manager believes.
    if let Some(signing) = release_signing {
        let stack_settings =
            serde_json::from_value::<alien_manager_api::types::StackSettings>(serde_json::json!({
                "signing": {
                    "fingerprint": signing.settings.fingerprint,
                    "channel": signing.settings.channel,
                },
            }))
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: "Failed to describe the install's signing settings".to_string(),
            })?;
        builder = builder.body_map(|b| b.stack_settings(stack_settings));
    }

    let response =
        builder
            .send()
            .await
            .into_sdk_error()
            .await
            .context(ErrorData::ConfigurationError {
                message: "Failed to call initialize endpoint".to_string(),
            })?;

    let init_response = response.into_inner();

    Ok((init_response.deployment_id, init_response.token))
}

fn setup_tracing(verbose: bool) {
    let filter = if verbose {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("debug,turso_core=warn,hyper_util=warn"))
    } else {
        EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("info,turso_core=warn,hyper_util=warn"))
    };

    tracing_subscriber::registry()
        .with(filter)
        .with(fmt::layer().with_target(false))
        .try_init()
        .ok();
}

fn parse_platform(s: &str) -> std::result::Result<Platform, String> {
    match s.to_lowercase().as_str() {
        "aws" => Ok(Platform::Aws),
        "gcp" => Ok(Platform::Gcp),
        "azure" => Ok(Platform::Azure),
        "kubernetes" | "k8s" => Ok(Platform::Kubernetes),
        "local" => Ok(Platform::Local),
        "test" => Ok(Platform::Test),
        _ => Err(format!(
            "Invalid platform: {}. Must be one of: aws, gcp, azure, kubernetes, local, test",
            s
        )),
    }
}

/// The setup a chart records for the Operator: the release in a file, the rest
/// in the environment. All four or none: a partial record would report a setup
/// that no chart carries.
fn installed_setup_from_args(
    release_file: Option<PathBuf>,
    setup_target: Option<String>,
    setup_fingerprint: Option<String>,
    setup_fingerprint_version: Option<u32>,
    release: Option<(String, String)>,
) -> Result<Option<alien_core::sync::InstalledSetup>> {
    let release_id = match release_file {
        Some(path) => Some(
            std::fs::read_to_string(&path)
                .into_alien_error()
                .context(ErrorData::ConfigurationError {
                    message: format!(
                        "failed to read OPERATOR_SETUP_RELEASE_FILE {}",
                        path.display()
                    ),
                })?
                .trim()
                .to_string(),
        ),
        None => None,
    };
    match (
        release_id,
        setup_target,
        setup_fingerprint,
        setup_fingerprint_version,
    ) {
        (None, None, None, None) => Ok(None),
        (Some(release_id), Some(setup_target), Some(setup_fingerprint), Some(version))
            if !release_id.is_empty()
                && !setup_target.is_empty()
                && !setup_fingerprint.is_empty() =>
        {
            Ok(Some(alien_core::sync::InstalledSetup {
                release_id,
                setup_target,
                setup_fingerprint,
                setup_fingerprint_version: version,
                release_name: release.as_ref().map(|(name, _)| name.clone()),
                namespace: release.map(|(_, namespace)| namespace),
            }))
        }
        _ => Err(AlienError::new(ErrorData::ConfigurationError {
            message: "OPERATOR_SETUP_RELEASE_FILE, OPERATOR_SETUP_TARGET, OPERATOR_SETUP_FINGERPRINT and OPERATOR_SETUP_FINGERPRINT_VERSION must be set together and non-empty".to_string(),
        })),
    }
}

/// Parse `OPERATOR_OPERATIONS`. An Operator installed on its own has no stack,
/// so setting values must be literals or local environment variables.
fn parse_operator_operations(json: Option<String>) -> Result<Option<alien_core::OperationsConfig>> {
    let Some(config) =
        parse_json_opt::<alien_core::OperationsConfig>(json.map(with_plugins_key), "operations")?
    else {
        return Ok(None);
    };
    let plugins = config
        .plugins
        .iter()
        .map(|(name, plugin)| (name.as_str(), plugin))
        .chain(
            config
                .custom
                .iter()
                .map(|plugin| (plugin.name.as_str(), &plugin.config)),
        );
    for (plugin, plugin_config) in plugins {
        for (key, value) in &plugin_config.settings {
            if !matches!(
                value,
                alien_core::OperationSettingValue::Literal(_)
                    | alien_core::OperationSettingValue::Env { .. }
            ) {
                return Err(AlienError::new(ErrorData::ConfigurationError {
                    message: format!(
                        "Operations setting '{plugin}.{key}' must be a string or {{ \"env\": \"NAME\" }}: an Operator without a release has no stack inputs or resources"
                    ),
                }));
            }
        }
    }
    Ok((!config.is_empty()).then_some(config))
}

/// Earlier Operators read `OPERATOR_OPERATIONS` as the plugin map itself, as in
/// `{"kubernetes":{"approval":{"get-pods":"auto"}}}`. Helm values written for them
/// have no `plugins` key, and would otherwise parse as an empty declaration.
/// Preserve the JSON text so typed deserialization still rejects duplicate fields.
fn with_plugins_key(json: String) -> String {
    match serde_json::from_str::<serde_json::Value>(&json) {
        Ok(serde_json::Value::Object(map))
            if !map.is_empty() && !map.contains_key("plugins") && !map.contains_key("custom") =>
        {
            warn!(
                "OPERATOR_OPERATIONS has no `plugins` key; reading its entries as built-in plugins"
            );
            format!(r#"{{"plugins":{json}}}"#)
        }
        _ => json,
    }
}

pub(crate) fn parse_json_opt<T: serde::de::DeserializeOwned>(
    json_str: Option<String>,
    label: &str,
) -> Result<Option<T>> {
    match json_str {
        Some(json) => {
            let value: T = serde_json::from_str(&json).into_alien_error().context(
                ErrorData::ConfigurationError {
                    message: format!("Invalid {} JSON", label),
                },
            )?;
            Ok(Some(value))
        }
        None => Ok(None),
    }
}

pub(crate) fn stack_settings_with_bindings(
    mut settings: alien_core::StackSettings,
    bindings: Option<alien_core::ExternalBindings>,
) -> alien_core::StackSettings {
    if let Some(bindings) = bindings {
        settings
            .external_bindings
            .get_or_insert_with(Default::default)
            .0
            .extend(bindings.0);
    }
    settings
}

async fn load_config_value(
    inline: Option<String>,
    file: Option<&std::path::Path>,
    label: &str,
    sensitive: bool,
) -> Result<Option<String>> {
    if let Some(value) = inline {
        return Ok(Some(value));
    }
    if let Some(path) = file {
        return if sensitive {
            Ok(Some(read_secret_file(path, label).await?))
        } else {
            Ok(Some(read_config_file(path, label).await?))
        };
    }
    Ok(None)
}

async fn read_config_file(path: &std::path::Path, label: &str) -> Result<String> {
    let contents = tokio::fs::read_to_string(path)
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to read {} file '{}'", label, path.display()),
        })?;
    let trimmed = contents.trim().to_string();
    if trimmed.is_empty() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("{} file '{}' is empty", label, path.display()),
        }));
    }
    Ok(trimmed)
}

async fn read_secret_file(path: &std::path::Path, label: &str) -> Result<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = tokio::fs::metadata(path).await.into_alien_error().context(
            ErrorData::ConfigurationError {
                message: format!("Failed to stat {} file '{}'", label, path.display()),
            },
        )?;
        let mode = metadata.permissions().mode() & 0o777;
        if !is_secret_file_mode_allowed(mode) {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "{} file '{}' has permissions {:o}; required owner-readable with no group write or world access",
                    label,
                    path.display(),
                    mode
                ),
            }));
        }
    }

    let contents = tokio::fs::read_to_string(path)
        .await
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: format!("Failed to read {} file '{}'", label, path.display()),
        })?;
    let trimmed = contents.trim().to_string();
    if trimmed.is_empty() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("{} file '{}' is empty", label, path.display()),
        }));
    }
    Ok(trimmed)
}

#[cfg(unix)]
fn is_secret_file_mode_allowed(mode: u32) -> bool {
    let mode = mode & 0o777;
    let has_owner_read = mode & 0o400 != 0;
    let has_group_write_or_execute = mode & 0o030 != 0;
    let has_world_access = mode & 0o007 != 0;
    let has_owner_execute = mode & 0o100 != 0;

    has_owner_read && !has_owner_execute && !has_group_write_or_execute && !has_world_access
}

/// The Secret the Operator owns (database key and collector token) and the identity Secret are
/// two ways to keep the Operator's state. With both set the owned Secret's key would win and
/// the identity store would silently never be used, so the enrolled identity would not be
/// kept outside the cache. Refuse the combination instead.
fn refuse_owned_secret_with_identity_store(
    owned_secret: Option<&str>,
    has_identity_store: bool,
) -> Result<()> {
    if owned_secret.is_some() && has_identity_store {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "OPERATOR_OWNED_SECRET and an identity store (OPERATOR_IDENTITY_SECRET or OPERATOR_IDENTITY_AWS_SECRET) are both set. Set only one: an install uses either the owned Secret or an identity store, not both.".to_string(),
        }));
    }
    Ok(())
}

/// With an identity store the database key lives in the store, so a key given
/// by file or variable would be ignored without a word. Refuse the combination
/// instead, like the owned Secret.
fn refuse_encryption_key_with_identity_store(
    encryption_key_file: Option<&std::path::Path>,
    has_encryption_key_env: bool,
    has_identity_store: bool,
) -> Result<()> {
    if has_identity_store && (encryption_key_file.is_some() || has_encryption_key_env) {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "An encryption key (OPERATOR_ENCRYPTION_KEY_FILE or OPERATOR_ENCRYPTION_KEY) and an identity store (OPERATOR_IDENTITY_SECRET or OPERATOR_IDENTITY_AWS_SECRET) are both set. Set only one: with an identity store the database key is kept in the store and the given key would be ignored.".to_string(),
        }));
    }
    Ok(())
}

/// The values in the Secret the Operator owns, created first if they are missing. Empty when
/// the chart names no such Secret (an Operator started with a key file or variable).
async fn load_owned_secret(
    name: Option<&str>,
    keys: &str,
    migration: Option<&str>,
    namespace: Option<&str>,
    data_dir: &std::path::Path,
) -> Result<std::collections::BTreeMap<String, String>> {
    let Some(name) = name else {
        return Ok(Default::default());
    };
    let namespace = namespace.ok_or_else(|| {
        AlienError::new(ErrorData::ConfigurationError {
            message: "OPERATOR_OWNED_SECRET needs KUBERNETES_NAMESPACE".to_string(),
        })
    })?;
    let owned = crate::owned_secret::OwnedSecret::parse(name, keys, migration)?;
    let client = KubernetesClient::new(KubernetesClientConfig::try_incluster().await.context(
        ErrorData::ConfigurationError {
            message: "loading in-cluster credentials for the Operator's Secret".to_string(),
        },
    )?)
    .await
    .context(ErrorData::ConfigurationError {
        message: "creating the Kubernetes client for the Operator's Secret".to_string(),
    })?;
    let ensured = crate::owned_secret::ensure(
        &client,
        namespace,
        &owned,
        crate::owned_secret::has_state(data_dir),
    )
    .await?;
    crate::owned_secret::report(&owned, &ensured);
    Ok(ensured.values)
}

/// Open the local database. With an identity Secret the database key and the
/// enrolled identity live in the Secret and the data directory is a cache: a
/// cache that cannot be opened with the key (the Secret was recreated) is
/// emptied and opened again.
async fn open_operator_db(
    data_dir: &str,
    identity_secret: Option<&str>,
    identity_aws_secret: Option<&str>,
    namespace: Option<String>,
    encryption_key_file: Option<&std::path::Path>,
    data_persistent: Option<bool>,
    has_join_token: bool,
) -> Result<(crate::db::OperatorDb, String)> {
    if identity_secret.is_some() && identity_aws_secret.is_some() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Set only one of OPERATOR_IDENTITY_SECRET and OPERATOR_IDENTITY_AWS_SECRET"
                .into(),
        }));
    }
    let (backend, secret_name): (
        std::sync::Arc<dyn crate::identity_store::SecretBackend>,
        &str,
    ) = match (identity_secret, identity_aws_secret) {
        (Some(secret_name), _) => {
            let namespace = match namespace {
                Some(namespace) => namespace,
                None => tokio::fs::read_to_string(IN_CLUSTER_NAMESPACE_FILE)
                    .await
                    .map(|namespace| namespace.trim().to_string())
                    .ok()
                    .filter(|namespace| !namespace.is_empty())
                    .ok_or_else(|| {
                        AlienError::new(ErrorData::ConfigurationError {
                            message: "OPERATOR_IDENTITY_SECRET needs the operator's namespace"
                                .into(),
                        })
                    })?,
            };
            // Tests point the startup at a fake API server; nothing else sets this.
            #[cfg(test)]
            let test_server = TEST_KUBE_SERVER.try_with(|url| url.clone()).ok();
            #[cfg(not(test))]
            let test_server: Option<String> = None;
            let backend = match test_server {
                #[cfg(test)]
                Some(url) => crate::identity_store::KubernetesSecret::with_client(
                    alien_k8s_clients::KubernetesClient::new(
                        alien_core::KubernetesClientConfig::Manual {
                            server_url: url,
                            certificate_authority_data: None,
                            insecure_skip_tls_verify: None,
                            client_certificate_data: None,
                            client_key_data: None,
                            token: None,
                            username: None,
                            password: None,
                            namespace: Some(namespace.clone()),
                            additional_headers: Default::default(),
                        },
                    )
                    .await
                    .into_alien_error()
                    .context(ErrorData::ConfigurationError {
                        message: "Cannot create the test Kubernetes client".into(),
                    })?,
                    &namespace,
                    secret_name,
                ),
                _ => {
                    crate::identity_store::KubernetesSecret::in_cluster(&namespace, secret_name)
                        .await?
                }
            };
            (std::sync::Arc::new(backend), secret_name)
        }
        (None, Some(secret_id)) => (
            std::sync::Arc::new(
                crate::identity_store_aws::AwsSecret::from_environment(secret_id).await?,
            ),
            secret_id,
        ),
        (None, None) => {
            let key =
                match local_key_file_to_generate(data_dir, encryption_key_file, has_join_token) {
                    Some(path) => load_or_create_local_key(&path).await?,
                    None => load_encryption_key(encryption_key_file).await?,
                };
            return Ok((crate::db::OperatorDb::new(data_dir, &key).await?, key));
        }
    };
    let store = std::sync::Arc::new(crate::identity_store::SecretIdentityStore::new(
        backend,
        secret_name,
    ));
    let key = identity_secret_key(&store).await?;
    let db = open_cache(data_dir, &key, data_persistent).await?;
    Ok((db.use_identity_store(store).await?, key))
}

/// The local key from the identity Secret. While the API server cannot be asked
/// the operator waits and tries again, rather than start with a key that would
/// orphan its cache or an identity it does not know it has.
async fn identity_secret_key(store: &crate::identity_store::SecretIdentityStore) -> Result<String> {
    const ATTEMPTS: u32 = 8;
    let mut delay = std::time::Duration::from_secs(1);
    let mut attempt = 1;
    loop {
        match store.encryption_key().await {
            Ok(key) => return Ok(key),
            Err(error) if attempt < ATTEMPTS => {
                warn!(error = %error, attempt, "Cannot read the identity Secret yet; trying again");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(std::time::Duration::from_secs(30));
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Open the local database in the data directory. The directory is a cache only
/// when `OPERATOR_DATA_PERSISTENT=false`; then a database that cannot be opened
/// with the key (the Secret was recreated) is emptied and opened again. On a
/// persistent volume the database may hold the only copy of an identity, so it
/// is never deleted: the operator stops with a message instead.
async fn open_cache(
    data_dir: &str,
    key: &str,
    data_persistent: Option<bool>,
) -> Result<crate::db::OperatorDb> {
    match crate::db::OperatorDb::new(data_dir, key).await {
        Ok(db) => Ok(db),
        Err(error) if data_persistent == Some(false) && crate::db::OperatorDb::is_key_mismatch(&error) => {
            warn!(error = %error, "The local cache was written with another key; starting with an empty one");
            let mut entries = tokio::fs::read_dir(data_dir).await.ok();
            while let Some(entry) = match entries.as_mut() {
                Some(entries) => entries.next_entry().await.ok().flatten(),
                None => None,
            } {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("operator.db")
                {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                }
            }
            crate::db::OperatorDb::new(data_dir, key).await
        }
        Err(error) => Err(error).context(ErrorData::ConfigurationError {
            message: "The operator's local database cannot be opened with the key in the identity Secret, and the data directory is persistent, so it is kept. Remove the database files by hand if the identity is safe in the Secret, or set OPERATOR_DATA_PERSISTENT=false for a cache directory.".into(),
        }),
    }
}

/// In identity Secret mode the manager comes from the Secret when nothing else
/// names one, and anyone who can edit the Secret could point the Operator at their own manager on
/// its next start. The saved address must be a usable one (HTTPS, or loopback) and, when the
/// installation names a manager (the token, `SYNC_URL`, the packaged configuration), the same one.
fn check_saved_manager(
    configured: Option<&str>,
    saved: Option<&crate::daily_identity::DailyIdentityState>,
) -> Result<()> {
    // Only an enrolled identity is held to its manager. An unenrolled candidate
    // (a refused first enrollment) is discarded when a token enrolls again, so a
    // corrected token for another manager must be able to replace it.
    let Some(saved) =
        saved.filter(|saved| !saved.manager_url.is_empty() && !saved.deployment_id.is_empty())
    else {
        return Ok(());
    };
    if let Some(problem) = crate::enrollment_token::manager_url_problem(&saved.manager_url) {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!(
                "The manager address saved in the identity Secret cannot be used: {problem}. The operator did not start. Delete the identity Secret (`helm upgrade` creates it again empty) and install with a newly issued token."
            ),
        }));
    }
    if let Some(configured) = configured {
        if !crate::daily_identity::same_endpoint(&saved.manager_url, configured) {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "The manager address saved in the identity Secret is not the one this installation is configured with. The operator did not start. If the Secret was changed by mistake, delete it (`helm upgrade` creates it again empty) and install with a newly issued token.".into(),
            }));
        }
    }
    Ok(())
}

/// An enrolled operator keeps its identity when it is given a token for another
/// manager (a token is a trust root, and an operator that works does not move).
/// It says so once and goes on; it never fails to start for it.
fn join_token_for_saved_identity(
    token: Option<crate::enrollment_token::EnrollmentToken>,
    saved: Option<&crate::daily_identity::DailyIdentityState>,
) -> Option<crate::enrollment_token::EnrollmentToken> {
    let token = token?;
    let Some(saved) = saved.filter(|saved| !saved.deployment_id.is_empty()) else {
        return Some(token);
    };
    if crate::daily_identity::same_endpoint(&saved.manager_url, &token.manager_url) {
        return Some(token);
    }
    warn!(
        saved_manager = %saved.manager_url,
        "The enrollment token names another manager than the one this operator is enrolled with; \
         ignoring it. To move the operator, uninstall the release (which deletes its identity Secret) and install again."
    );
    None
}

#[cfg(test)]
tokio::task_local! {
    /// The address of a fake Kubernetes API server for the identity Secret, in a test.
    static TEST_KUBE_SERVER: String;
}

const IN_CLUSTER_NAMESPACE_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/namespace";

/// Where an operator installed with only an enrollment token keeps its local
/// database key: `operator.key` beside the database. Used when no key was
/// given, and either a token was or the key file is already there.
fn local_key_file_to_generate(
    data_dir: &str,
    encryption_key_file: Option<&std::path::Path>,
    has_join_token: bool,
) -> Option<PathBuf> {
    if encryption_key_file.is_some() || env_string("OPERATOR_ENCRYPTION_KEY").is_some() {
        return None;
    }
    let path = PathBuf::from(data_dir).join(LOCAL_KEY_FILE_NAME);
    (has_join_token || path.exists()).then_some(path)
}

const LOCAL_KEY_FILE_NAME: &str = "operator.key";

/// Read the local key, or create it (64 hex characters, mode 0600, never
/// replacing an existing file) on the first start.
///
/// The key is written to a temporary file, flushed to disk and then linked into
/// place, so `operator.key` is either absent or complete: a crash cannot leave
/// an empty file that blocks the next start. A file that is empty anyway (left
/// by an earlier version that wrote in place) is treated as absent only when no
/// database exists beside it: the database is created after the key is read,
/// so with none, no data was ever encrypted with a key from this file. With a
/// database present the file is the only copy of its key, so the start fails
/// and names the file.
async fn load_or_create_local_key(path: &std::path::Path) -> Result<String> {
    if tokio::fs::try_exists(path).await.unwrap_or(false) {
        let empty = tokio::fs::read_to_string(path)
            .await
            .map(|contents| contents.trim().is_empty())
            .unwrap_or(false);
        if !empty {
            return read_secret_file(path, "local encryption key").await;
        }
        let has_database = path.parent().is_some_and(crate::owned_secret::has_state);
        if has_database {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "The local encryption key file '{}' is empty but the database beside it exists, so its key is lost. Restore the file from a backup, or remove the data directory to start over (the Operator then enrolls again).",
                    path.display()
                ),
            }));
        }
        warn!(path = %path.display(), "The local encryption key file is empty and no database exists beside it; creating a new key");
        tokio::fs::remove_file(path)
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Cannot replace the empty key file '{}'", path.display()),
            })?;
    }
    let mut random = [0u8; 32];
    getrandom::fill(&mut random).map_err(|_| {
        AlienError::new(ErrorData::ConfigurationError {
            message: "Cannot generate the local encryption key".into(),
        })
    })?;
    let key: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!("Cannot create '{}'", parent.display()),
            })?;
    }
    let write_error = |error: std::io::Error| {
        AlienError::new(ErrorData::ConfigurationError {
            message: format!("Cannot write '{}': {error}", path.display()),
        })
    };
    let mut temporary_name = path.as_os_str().to_owned();
    temporary_name.push(format!(".tmp-{}", std::process::id()));
    let temporary = PathBuf::from(temporary_name);
    // A temporary left by this process id's earlier crash is removed first.
    let _ = tokio::fs::remove_file(&temporary).await;
    {
        use tokio::io::AsyncWriteExt;
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await.map_err(write_error)?;
        file.write_all(key.as_bytes()).await.map_err(write_error)?;
        file.sync_all().await.map_err(write_error)?;
    }
    // A hard link never replaces: another start that created the key first wins.
    let linked = tokio::fs::hard_link(&temporary, path).await;
    let _ = tokio::fs::remove_file(&temporary).await;
    match linked {
        Ok(()) => {
            // Flush the directory entry, so the file is there after a crash.
            if let Some(parent) = path.parent() {
                if let Ok(directory) = tokio::fs::File::open(parent).await {
                    let _ = directory.sync_all().await;
                }
            }
            Ok(key)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read_secret_file(path, "local encryption key").await
        }
        Err(error) => Err(write_error(error)),
    }
}

pub(crate) async fn load_encryption_key(file: Option<&std::path::Path>) -> Result<String> {
    if let Some(path) = file {
        return read_secret_file(path, "encryption key").await;
    }
    match env_string("OPERATOR_ENCRYPTION_KEY").or_else(|| env_string("OPERATOR_ENCRYPTION_KEY")) {
        Some(value) => Ok(value),
        _ => Err(AlienError::new(ErrorData::ConfigurationError {
            message: "Encryption key required: pass --encryption-key-file <PATH> (mode 0600), set OPERATOR_ENCRYPTION_KEY, or set OPERATOR_ENCRYPTION_KEY".to_string(),
        })),
    }
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn env_path(name: &str) -> Option<PathBuf> {
    env_string(name).map(PathBuf::from)
}

fn load_operator_package_config() -> Result<Option<EmbeddedOperatorConfig>> {
    let configured_path = env_path("OPERATOR_CONFIG_FILE");
    let path = configured_path
        .clone()
        .unwrap_or_else(|| PathBuf::from(OPERATOR_CONFIG_PATH));

    if configured_path.is_some() || path.exists() {
        return load_config_file(&path)
            .map(Some)
            .into_alien_error()
            .context(ErrorData::ConfigurationError {
                message: format!(
                    "Failed to load packaged operator configuration from '{}'",
                    path.display()
                ),
            });
    }

    load_embedded_config()
        .into_alien_error()
        .context(ErrorData::ConfigurationError {
            message: "Failed to load legacy embedded operator configuration".to_string(),
        })
}

fn parse_operator_image_report(args: &OperatorImageArgs) -> Result<Option<OperatorImageReport>> {
    let optional_value = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let source = optional_value(&args.operator_image_source);
    let image = optional_value(&args.operator_image);
    let digest = optional_value(&args.operator_image_digest);
    let package_id = optional_value(&args.operator_image_package_id);
    let package_version = optional_value(&args.operator_image_package_version);

    if source.is_none()
        && image.is_none()
        && digest.is_none()
        && package_id.is_none()
        && package_version.is_none()
    {
        return Ok(None);
    }

    let source = match source.as_deref() {
        Some("package") => OperatorImageSource::Package,
        Some("configured") => OperatorImageSource::Configured,
        Some(_) => {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: "ALIEN_OPERATOR_IMAGE_SOURCE must be package or configured".to_string(),
            }));
        }
        None => {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message:
                    "ALIEN_OPERATOR_IMAGE_SOURCE is required when image identity is configured"
                        .to_string(),
            }));
        }
    };
    let report = OperatorImageReport {
        source,
        package_id,
        package_version,
        image: image.ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message:
                    "ALIEN_OPERATOR_IMAGE_RECEIPT is required when image identity is configured"
                        .to_string(),
            })
        })?,
        digest: digest.ok_or_else(|| {
            AlienError::new(ErrorData::ConfigurationError {
                message:
                    "ALIEN_OPERATOR_IMAGE_DIGEST is required when image identity is configured"
                        .to_string(),
            })
        })?,
    };
    report
        .validate()
        .map_err(|message| {
            AlienError::new(ErrorData::ConfigurationError {
                message: message.to_string(),
            })
        })
        .map(|()| Some(report))
}

/// Whether the identity lives in a store outside the database (a Kubernetes Secret or an
/// AWS Secrets Manager secret).
fn has_identity_store(secret: Option<&str>, aws_secret: Option<&str>) -> bool {
    secret.is_some() || aws_secret.is_some()
}

/// Whether a start with no deployment state writes the observe-only one: with the
/// Secret identity store when no release is wanted (as before), and for every install
/// enrolled by a join token, which has no Secret on a machine or a Docker host. The initial
/// desired release only matters when the Operator registers a new deployment, and an
/// enrolled install is registered before it starts, so it does not decide this: a Docker
/// command that does not set it would otherwise leave the deployment `pending` for good.
fn starts_observe_only(
    identity_secret: bool,
    join_token: bool,
    initial_desired_release: InitialDesiredReleaseArg,
) -> bool {
    join_token || (identity_secret && initial_desired_release == InitialDesiredReleaseArg::None)
}

/// The enrollment token from its file when that exists, else from the
/// environment value. A blank value counts as no token.
async fn resolve_join_token(
    file: Option<&std::path::Path>,
    inline: Option<&str>,
) -> Result<Option<crate::enrollment_token::EnrollmentToken>> {
    if let Some(path) = file {
        if tokio::fs::try_exists(path).await.unwrap_or(false) {
            return Ok(Some(crate::enrollment_token::EnrollmentToken::parse(
                &read_secret_file(path, "enrollment token").await?,
            )?));
        }
    }
    match inline.map(str::trim) {
        Some(value) if !value.is_empty() => {
            warn!(
                "The enrollment token is read from the environment, which stays visible in \
                 the container's configuration and process environment. Mount it as a file \
                 and set OPERATOR_ENROLLMENT_TOKEN_FILE instead."
            );
            Ok(Some(crate::enrollment_token::EnrollmentToken::parse(
                value,
            )?))
        }
        _ => Ok(None),
    }
}

async fn load_sync_token(file: Option<&std::path::Path>) -> Result<Option<String>> {
    if let Some(path) = file {
        return Ok(Some(read_secret_file(path, "sync token").await?));
    }
    match std::env::var("SYNC_TOKEN") {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        _ => Ok(None),
    }
}

async fn load_collector_token(file: Option<&std::path::Path>) -> Result<Option<String>> {
    if let Some(path) = file {
        return Ok(Some(read_secret_file(path, "collector token").await?));
    }
    match std::env::var("COLLECTOR_TOKEN") {
        Ok(value) if !value.is_empty() => Ok(Some(value)),
        _ => Ok(None),
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn an_owned_secret_with_an_identity_store_is_refused_not_silently_ignored() {
        let refuse = super::refuse_owned_secret_with_identity_store;
        // The Kubernetes Secret and the AWS secret both count as an identity store.
        assert!(refuse(Some("owned"), super::has_identity_store(Some("id"), None)).is_err());
        assert!(refuse(Some("owned"), super::has_identity_store(None, Some("arn"))).is_err());
        assert!(refuse(Some("owned"), false).is_ok());
        assert!(refuse(None, true).is_ok());
        assert!(refuse(None, false).is_ok());
    }

    #[test]
    fn an_encryption_key_with_an_identity_store_is_refused_not_silently_ignored() {
        let refuse = super::refuse_encryption_key_with_identity_store;
        let file = std::path::Path::new("/keys/operator.key");
        assert!(refuse(Some(file), false, true).is_err());
        assert!(refuse(None, true, true).is_err());
        assert!(refuse(Some(file), true, false).is_ok());
        assert!(refuse(None, false, true).is_ok());
    }

    #[tokio::test]
    async fn the_local_key_is_created_whole_and_an_empty_file_is_handled_by_what_it_protects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("operator.key");
        let key = super::load_or_create_local_key(&path).await.unwrap();
        assert_eq!(key.len(), 64);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), key);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // No temporary is left beside it, and a second start reads the same key.
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(super::load_or_create_local_key(&path).await.unwrap(), key);

        // An empty file with no database beside it protects nothing: replaced.
        let empty_dir = tempfile::tempdir().unwrap();
        let empty = empty_dir.path().join("operator.key");
        std::fs::write(&empty, "").unwrap();
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o600)).unwrap();
        let replaced = super::load_or_create_local_key(&empty).await.unwrap();
        assert_eq!(replaced.len(), 64);

        // With a database beside it the key is lost: fail, naming the file.
        let lost_dir = tempfile::tempdir().unwrap();
        let lost = lost_dir.path().join("operator.key");
        std::fs::write(&lost, "").unwrap();
        std::fs::set_permissions(&lost, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(lost_dir.path().join("operator.db"), "x").unwrap();
        let error = super::load_or_create_local_key(&lost).await.unwrap_err();
        assert!(error.to_string().contains("operator.key"), "{error}");
        assert_eq!(std::fs::read_to_string(&lost).unwrap(), "");
    }

    use super::{
        has_deployment_token_prefix, is_secret_file_mode_allowed, load_operator_package_config,
        observe_only_initial_state, parse_operator_image_report, parse_operator_operations,
        persist_initialized_manager_identity, run_operator_cli, select_startup_deployment_id, Args,
        InitialDesiredReleaseArg, OperatorCliArgs, StartupDeploymentId,
        NOOP_ACCESS_REQUEST_LOOP_HOOK, NOOP_DEBUG_LOOP_HOOK, NOOP_INIT,
        NOOP_OPERATIONS_EXEC_LOOP_HOOK, NOOP_OPERATIONS_SYNC_HANDLER_HOOK,
    };
    use alien_core::{sync::OperatorImageSource, DeploymentStatus, Platform};
    use clap::Parser;
    use std::os::unix::fs::PermissionsExt;

    fn join_token(manager: &str) -> crate::enrollment_token::EnrollmentToken {
        crate::enrollment_token::EnrollmentToken {
            manager_url: manager.into(),
            code: "ax_enroll_v1_x".into(),
        }
    }

    fn saved_identity(
        manager: &str,
        deployment: &str,
    ) -> crate::daily_identity::DailyIdentityState {
        crate::daily_identity::DailyIdentityState {
            manager_url: manager.into(),
            audience: manager.into(),
            deployment_id: deployment.into(),
            current: "ax_day_v1_k".into(),
            pending: None,
            pending_started_at: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(20),
            enrolled_code_hash: None,
            collects_host: false,
            pending_enrollment: None,
            previous: None,
            store_version: Default::default(),
        }
    }

    #[test]
    fn an_enrolled_operator_ignores_a_token_for_another_manager() {
        let saved = saved_identity("https://a.example", "dep_1");
        // Another manager: ignored, and the operator keeps running on its identity.
        assert!(super::join_token_for_saved_identity(
            Some(join_token("https://b.example")),
            Some(&saved)
        )
        .is_none());
        // The same manager, even with a trailing slash: the token is used.
        assert!(super::join_token_for_saved_identity(
            Some(join_token("https://a.example/")),
            Some(&saved)
        )
        .is_some());
        // Nothing enrolled yet (or only a candidate): the token is used.
        let candidate = saved_identity("https://a.example", "");
        assert!(super::join_token_for_saved_identity(
            Some(join_token("https://b.example")),
            Some(&candidate)
        )
        .is_some());
        assert!(
            super::join_token_for_saved_identity(Some(join_token("https://b.example")), None)
                .is_some()
        );
        assert!(super::join_token_for_saved_identity(None, Some(&saved)).is_none());
    }

    #[tokio::test]
    async fn host_report_follows_the_enrollment_of_this_start_not_a_leftover_token() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_str().unwrap();
        let db = std::sync::Arc::new(
            crate::db::OperatorDb::new(path, &"a".repeat(64))
                .await
                .unwrap(),
        );
        // No identity yet: the token is spent on this start.
        assert!(super::install_collects_host(&db, true).await.unwrap());
        assert!(!super::install_collects_host(&db, false).await.unwrap());

        // An install enrolled before this choice existed, with its old token
        // still in the environment, starts nothing.
        db.write_daily_identity(&saved_identity("https://a.example", "dep_1"))
            .await
            .unwrap();
        assert!(!super::install_collects_host(&db, true).await.unwrap());
        assert!(!super::install_collects_host(&db, false).await.unwrap());

        // The install made by enrollment saved the choice.
        let mut identity = saved_identity("https://a.example", "dep_1");
        identity.collects_host = true;
        db.write_daily_identity(&identity).await.unwrap();
        assert!(super::install_collects_host(&db, false).await.unwrap());

        // No log source starts without OPERATOR_HOST_LOGS, whatever the token says.
        assert!(crate::host_logs::parse_sources(None).unwrap().is_none());
    }

    #[tokio::test]
    async fn a_persistent_data_directory_is_never_emptied_but_a_cache_is() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_str().unwrap();
        // A database written with another key, as after the Secret was recreated.
        crate::db::OperatorDb::new(path, &"a".repeat(64))
            .await
            .unwrap();
        let files = |dir: &std::path::Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("operator.db"))
                .count()
        };
        let before = files(directory.path());
        assert!(before > 0);

        for persistent in [None, Some(true)] {
            let error = super::open_cache(path, &"b".repeat(64), persistent)
                .await
                .err()
                .expect("a persistent directory is not emptied");
            assert!(error.to_string().contains("persistent"));
            assert_eq!(files(directory.path()), before);
        }
        super::open_cache(path, &"b".repeat(64), Some(false))
            .await
            .expect("a cache directory is emptied and opened again");
    }

    #[tokio::test]
    async fn a_cache_is_emptied_only_for_a_key_that_does_not_match_not_for_other_open_errors() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().to_str().unwrap();
        crate::db::OperatorDb::new(path, &"a".repeat(64))
            .await
            .unwrap();
        let count = || {
            std::fs::read_dir(directory.path())
                .unwrap()
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .starts_with("operator.db")
                })
                .count()
        };
        let before = count();
        // Not a key mismatch (the key is not even a valid key): the files stay.
        super::open_cache(path, "not-a-key", Some(false))
            .await
            .err()
            .expect("an unusable key is an error");
        assert_eq!(count(), before);
    }

    /// Counts the enrollment-code requests an Operator makes with its token.
    async fn manager_counting_code_requests(
    ) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = hits.clone();
        let app = axum::Router::new().route(
            "/v1/deployments/dep_local/enrollment-code",
            axum::routing::post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::http::StatusCode::NOT_FOUND
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, hits)
    }

    /// An Operator on Local keeps its deployment token: workloads there have no
    /// credential path once the Operator is enrolled (a Container fails with
    /// "Local container credential file access is not configured"), so it must
    /// not enroll on a later restart. Other platforms still ask for a code.
    #[tokio::test]
    async fn a_local_operator_does_not_enroll_with_its_token() {
        for (platform, expected_requests) in [(Platform::Local, 0), (Platform::Kubernetes, 1)] {
            let (url, hits) = manager_counting_code_requests().await;
            let directory = tempfile::tempdir().unwrap();
            let db = std::sync::Arc::new(
                crate::db::OperatorDb::new(directory.path().to_str().unwrap(), &"a".repeat(64))
                    .await
                    .unwrap(),
            );
            db.set_deployment_id("dep_local").await.unwrap();
            super::enroll_with_deployment_token(
                &db,
                platform,
                None,
                Some(&url),
                Some("ax_deploy_fixture"),
                0,
            )
            .await
            .unwrap();
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst),
                expected_requests,
                "{platform}"
            );
            assert!(
                db.read_daily_identity().await.unwrap().is_none(),
                "{platform}"
            );
        }
    }

    /// A daily key saved in a temporary directory is lost with the Pod, and
    /// once the manager revokes the deployment token nothing else can enroll
    /// the replacement. So an Operator on temporary storage keeps its token.
    /// One whose chart says nothing (older charts) or says persistent enrolls.
    #[tokio::test]
    async fn an_operator_on_temporary_storage_does_not_enroll_with_its_token() {
        for (persistent, expected_requests) in [(Some(false), 0), (Some(true), 1), (None, 1)] {
            let (url, hits) = manager_counting_code_requests().await;
            let directory = tempfile::tempdir().unwrap();
            let db = std::sync::Arc::new(
                crate::db::OperatorDb::new(directory.path().to_str().unwrap(), &"a".repeat(64))
                    .await
                    .unwrap(),
            );
            db.set_deployment_id("dep_local").await.unwrap();
            super::enroll_with_deployment_token(
                &db,
                Platform::Kubernetes,
                persistent,
                Some(&url),
                Some("ax_deploy_fixture"),
                0,
            )
            .await
            .unwrap();
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst),
                expected_requests,
                "{persistent:?}"
            );
        }
    }

    #[test]
    fn the_observe_only_start_state_is_kept_for_the_secret_store_and_added_for_join_tokens() {
        use super::InitialDesiredReleaseArg::{Active, None as NoRelease};
        // A Kubernetes install with the identity Secret that wants no release, as before.
        // Both store kinds count as a store: an ECS task (AWS secret) with no release wanted
        // and no token starts observe-only, like the Kubernetes Secret.
        assert!(super::has_identity_store(Some("a"), None));
        assert!(super::has_identity_store(None, Some("arn")));
        assert!(!super::has_identity_store(None, None));
        assert!(super::starts_observe_only(
            super::has_identity_store(None, Some("arn")),
            false,
            NoRelease
        ));
        assert!(super::starts_observe_only(true, false, NoRelease));
        assert!(super::starts_observe_only(true, true, NoRelease));
        // A Secret install that asks for the active release registers and runs it itself.
        assert!(!super::starts_observe_only(true, false, Active));
        // A machine or Docker host enrolled by a join token, whatever the release setting:
        // the default is `active`, and a command that leaves it out must still reach `running`.
        assert!(super::starts_observe_only(false, true, NoRelease));
        assert!(super::starts_observe_only(false, true, Active));
        assert!(super::starts_observe_only(true, true, Active));
        // A local install with neither starts with no state, as before.
        assert!(!super::starts_observe_only(false, false, NoRelease));
        assert!(!super::starts_observe_only(false, false, Active));
    }

    #[tokio::test]
    async fn a_generated_local_key_is_private_stable_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data").join("operator.key");
        let first = super::load_or_create_local_key(&path).await.unwrap();
        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // Same key on the next start.
        assert_eq!(super::load_or_create_local_key(&path).await.unwrap(), first);
        // A key file that was given wins; nothing is generated beside it.
        assert!(
            super::local_key_file_to_generate(dir.path().to_str().unwrap(), Some(&path), true)
                .is_none()
        );
        // A token given as a flag (not only as an environment variable) starts
        // a fresh install: the key file is chosen for it.
        let fresh = tempfile::tempdir().unwrap();
        assert_eq!(
            super::local_key_file_to_generate(fresh.path().to_str().unwrap(), None, true),
            Some(fresh.path().join("operator.key"))
        );
        assert!(
            super::local_key_file_to_generate(fresh.path().to_str().unwrap(), None, false)
                .is_none()
        );
        // A key file that is too open is refused, not read.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(super::load_or_create_local_key(&path).await.is_err());
    }

    #[tokio::test]
    async fn the_join_token_comes_from_the_file_or_the_environment_value() {
        use base64::Engine as _;
        let token = |code: &str| {
            format!(
                "ax_join_v1_{}",
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!(
                    r#"{{"u":"https://manager.example.com","c":"{code}"}}"#
                ))
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        std::fs::write(&file, token("from-file")).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();

        let from_env = super::resolve_join_token(None, Some(&token("from-env")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(from_env.code, "from-env");
        // The file wins, and a missing file falls through to the value.
        let both = super::resolve_join_token(Some(&file), Some(&token("from-env")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(both.code, "from-file");
        let missing = dir.path().join("absent");
        let fallback = super::resolve_join_token(Some(&missing), Some(&token("from-env")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fallback.code, "from-env");
        assert!(super::resolve_join_token(None, Some("  "))
            .await
            .unwrap()
            .is_none());
        let error = super::resolve_join_token(None, Some("ax_join_v1_secretsecret"))
            .await
            .unwrap_err()
            .to_string();
        assert!(!error.contains("secretsecret"), "{error}");
    }

    #[test]
    fn rotation_accepts_both_deployment_token_formats_but_excludes_setup_and_admin_tokens() {
        for token in ["ax_dep_candidate", "ax_deploy_candidate"] {
            assert!(
                has_deployment_token_prefix(token),
                "deployment candidate must reach manager verification"
            );
        }
        for token in [
            "ax_dg_bootstrap",
            "ax_admin_admin",
            "ax_ws_admin",
            "ax_proj_developer",
            "",
            "ax_deployment_invalid",
        ] {
            assert!(
                !has_deployment_token_prefix(token),
                "non-deployment token must not reach initialize"
            );
        }
    }

    #[test]
    fn secret_file_mode_allows_kubernetes_fs_group_read() {
        assert!(is_secret_file_mode_allowed(0o600));
        assert!(is_secret_file_mode_allowed(0o400));
        assert!(is_secret_file_mode_allowed(0o640));
        assert!(is_secret_file_mode_allowed(0o440));
    }

    #[test]
    fn secret_file_mode_rejects_wider_access() {
        assert!(!is_secret_file_mode_allowed(0o660));
        assert!(!is_secret_file_mode_allowed(0o644));
        assert!(!is_secret_file_mode_allowed(0o700));
        assert!(!is_secret_file_mode_allowed(0o040));
    }

    #[test]
    fn startup_deployment_id_uses_matching_stored_id() {
        let selected = select_startup_deployment_id(
            Some("dep_existing".to_string()),
            Some("dep_existing".to_string()),
            "/var/lib/alien-operator",
        )
        .expect("matching configured deployment should be accepted");

        assert_eq!(
            selected,
            StartupDeploymentId::Stored("dep_existing".to_string())
        );
    }

    #[test]
    fn startup_deployment_id_rejects_mismatched_configured_id() {
        let err = select_startup_deployment_id(
            Some("dep_existing".to_string()),
            Some("dep_other".to_string()),
            "/var/lib/alien-operator",
        )
        .expect_err("mismatched configured deployment should fail");

        assert_eq!(err.code, "CONFIGURATION_ERROR");
        assert!(err.message.contains("dep_existing"));
        assert!(err.message.contains("dep_other"));
    }

    #[test]
    fn startup_deployment_id_uses_configured_id_without_stored_state() {
        let selected = select_startup_deployment_id(
            None,
            Some("dep_configured".to_string()),
            "/var/lib/alien-operator",
        )
        .expect("configured deployment should be used for empty state");

        assert_eq!(
            selected,
            StartupDeploymentId::Configured("dep_configured".to_string())
        );
    }

    #[tokio::test]
    async fn admin_initialization_persists_identity_without_requiring_a_replacement_token() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let data_dir = data_dir.path().to_str().expect("data dir path is UTF-8");
        let db = crate::db::OperatorDb::new(
            data_dir,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .await
        .expect("open encrypted operator database");

        let effective_token = persist_initialized_manager_identity(
            &db,
            "dep_admin",
            None,
            "ax_admin_existing",
            Platform::Kubernetes,
            None,
            InitialDesiredReleaseArg::Active,
        )
        .await
        .expect("persist admin-token initialization");

        assert_eq!(effective_token, "ax_admin_existing");
        assert_eq!(
            db.get_deployment_id().await.expect("read deployment ID"),
            Some("dep_admin".to_string())
        );
        assert_eq!(
            db.get_sync_token().await.expect("read replacement token"),
            None,
            "an absent manager replacement must preserve the configured admin-token workflow"
        );
    }

    #[test]
    fn no_desired_release_initializes_running_observed_state() {
        let state = observe_only_initial_state(Platform::Kubernetes, None);
        assert_eq!(state.status, DeploymentStatus::Running);
        assert_eq!(state.platform, Platform::Kubernetes);
        assert!(state.current_release.is_none());
        assert!(state.target_release.is_none());
        assert!(state.stack_state.is_none());
    }

    #[test]
    fn initial_release_selection_is_independent_from_permission() {
        let args = Args::try_parse_from([
            "operator",
            "--platform",
            "kubernetes",
            "--operator-permission",
            "observe",
            "--initial-desired-release",
            "active",
        ])
        .expect("public operator arguments should parse");

        assert_eq!(
            args.initial_desired_release,
            InitialDesiredReleaseArg::Active
        );
        assert_eq!(args.operator_permission.as_deref(), Some("observe"));
    }

    #[test]
    fn operator_operations_accept_only_local_setting_values() {
        let parsed = parse_operator_operations(Some(
            r#"{"plugins":{"db":{"settings":{"url":"https://db:8443","password":{"env":"DB_PASSWORD"}},"approval":{"*":"auto"}}}}"#
                .to_string(),
        ))
        .expect("literal and env settings are accepted")
        .expect("a declared plugin yields a config");
        assert_eq!(parsed.plugins["db"].settings.len(), 2);
        let reported = parsed.without_settings();
        assert!(reported.plugins["db"].settings.is_empty());
        assert_eq!(
            reported.plugins["db"].approval,
            parsed.plugins["db"].approval
        );

        let error = parse_operator_operations(Some(
            r#"{"plugins":{"db":{"settings":{"url":{"input":"dbUrl"}}}}}"#.to_string(),
        ))
        .expect_err("stack inputs need a release");
        assert_eq!(error.code, "CONFIGURATION_ERROR");
        assert!(parse_operator_operations(Some("{}".to_string()))
            .expect("an empty declaration parses")
            .is_none());
    }

    #[test]
    fn operator_operations_read_a_plugin_map_without_the_plugins_key() {
        let parsed = parse_operator_operations(Some(
            r#"{"kubernetes":{"approval":{"get-pods":"auto"}}}"#.to_string(),
        ))
        .expect("the earlier plugin-map shape parses")
        .expect("a declared plugin yields a config");
        assert_eq!(parsed.plugins.keys().collect::<Vec<_>>(), ["kubernetes"]);
        assert_eq!(
            parsed,
            parse_operator_operations(Some(
                r#"{"plugins":{"kubernetes":{"approval":{"get-pods":"auto"}}}}"#.to_string(),
            ))
            .expect("the current shape parses")
            .expect("a declared plugin yields a config"),
        );
    }

    #[test]
    fn operator_operations_reject_duplicate_fields() {
        for json in [
            r#"{"plugins":{},"plugins":{"kubernetes":{}}}"#,
            r#"{"custom":[],"custom":[]}"#,
            r#"{"plugins":{"kubernetes":{"approval":{"*":"manual"},"approval":{"*":"auto"}}}}"#,
            r#"{"plugins":{"db":{"settings":{"url":"first"},"settings":{"url":"second"}}}}"#,
            r#"{"kubernetes":{"approval":{"*":"manual"},"approval":{"*":"auto"}}}"#,
            r#"{"db":{"settings":{"url":"first"},"settings":{"url":"second"}}}"#,
            r#"{"custom":[{"name":"first","name":"second","version":"1.0.0"}]}"#,
            r#"{"custom":[{"name":"db","version":"1.0.0","version":"2.0.0"}]}"#,
        ] {
            let error = parse_operator_operations(Some(json.to_string()))
                .expect_err("duplicate configuration fields must be rejected");
            assert_eq!(error.code, "CONFIGURATION_ERROR", "input: {json}");
            assert!(error.to_string().contains("duplicate field"), "{error}");
        }
    }

    #[test]
    fn label_domain_is_configurable_at_runtime() {
        let args = Args::try_parse_from([
            "operator",
            "--platform",
            "kubernetes",
            "--operator-label-domain",
            "example.dev",
        ])
        .expect("operator arguments should parse");

        assert_eq!(args.operator_label_domain.as_deref(), Some("example.dev"));
    }

    #[test]
    fn loads_all_packaged_operator_fields_from_config_file() {
        let directory = tempfile::tempdir().expect("create config directory");
        let path = directory.path().join("operator-config.json");
        std::fs::write(
            &path,
            r#"{"syncIntervalSecs":7,"name":"acme-operator","brand":"acme","displayName":"Acme Operator","envPrefix":"ACME","labelDomain":"acme.dev"}"#,
        )
        .expect("write packaged config");

        temp_env::with_var("OPERATOR_CONFIG_FILE", Some(path.as_os_str()), || {
            let config = load_operator_package_config()
                .expect("packaged config should load")
                .expect("packaged config should exist");
            assert_eq!(config.sync_interval_secs, 7);
            assert_eq!(config.name.as_deref(), Some("acme-operator"));
            assert_eq!(config.brand.as_deref(), Some("acme"));
            assert_eq!(config.display_name.as_deref(), Some("Acme Operator"));
            assert_eq!(config.env_prefix.as_deref(), Some("ACME"));
            assert_eq!(config.label_domain.as_deref(), Some("acme.dev"));
        });
    }

    #[test]
    fn file_bindings_override_database_and_preserve_other_settings() {
        let supplied: alien_core::ExternalBindings = serde_json::from_value(serde_json::json!({
            "database":{"type":"postgres","service":"external","host":"db.example.com","port":5432,"database":"app","username":"app","password":"existing-password"},
            "bucket":{"type":"storage","service":"s3","bucketName":"existing-bucket"}
        })).unwrap();
        let defaults: alien_core::ExternalBindings = serde_json::from_value(serde_json::json!({
            "database":{"type":"postgres","service":"external","host":"new-db.site.svc","port":5432,"database":"app","username":"postgres","password":{"secretKeyRef":{"name":"new-db","key":"password"}}}
        })).unwrap();
        let settings = super::stack_settings_with_bindings(
            alien_core::StackSettings {
                external_bindings: Some(supplied.clone()),
                ..Default::default()
            },
            Some(defaults.clone()),
        );
        let actual = settings.external_bindings.unwrap();
        assert_eq!(actual.get("database"), defaults.get("database"));
        assert_eq!(actual.get("bucket"), supplied.get("bucket"));
    }

    #[tokio::test]
    async fn cli_persists_identity_before_later_runtime_config_errors() {
        let temp = tempfile::tempdir().expect("create temporary operator directory");
        let data_dir = temp.path().join("data");
        let encryption_key_file = temp.path().join("encryption-key");
        let sync_token_file = temp.path().join("sync-token");
        std::fs::write(&encryption_key_file, "a".repeat(64)).expect("write test encryption key");
        std::fs::write(&sync_token_file, "ax_setup_test").expect("write test setup credential");
        std::fs::set_permissions(&encryption_key_file, std::fs::Permissions::from_mode(0o600))
            .expect("restrict test encryption key");
        std::fs::set_permissions(&sync_token_file, std::fs::Permissions::from_mode(0o600))
            .expect("restrict test setup credential");
        let OperatorCliArgs {
            args,
            operator_image,
        } = OperatorCliArgs::try_parse_from([
            "operator",
            "--platform",
            "kubernetes",
            "--sync-url",
            "http://127.0.0.1:1",
            "--sync-token-file",
            sync_token_file.to_str().expect("UTF-8 sync token path"),
            "--deployment-id",
            "dep_configured",
            "--data-dir",
            data_dir.to_str().expect("UTF-8 data directory"),
            "--encryption-key-file",
            encryption_key_file
                .to_str()
                .expect("UTF-8 encryption key path"),
            "--namespace",
            "product",
            "--external-bindings",
            "{",
        ])
        .expect("parse operator test arguments");
        let error = run_operator_cli(
            args,
            operator_image,
            NOOP_INIT,
            NOOP_DEBUG_LOOP_HOOK,
            NOOP_ACCESS_REQUEST_LOOP_HOOK,
            NOOP_OPERATIONS_EXEC_LOOP_HOOK,
            NOOP_OPERATIONS_SYNC_HANDLER_HOOK,
        )
        .await
        .expect_err("invalid later runtime configuration must stop startup");

        assert!(error.message.contains("Invalid external bindings JSON"));
        let db = crate::db::OperatorDb::new(&data_dir.to_string_lossy(), &"a".repeat(64))
            .await
            .expect("reopen operator database");
        assert_eq!(
            db.get_deployment_id().await.expect("read deployment ID"),
            Some("dep_configured".to_string())
        );
    }

    #[test]
    fn package_operator_image_identity_is_strict_and_complete() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let args = OperatorCliArgs::try_parse_from([
            "operator",
            "--platform",
            "kubernetes",
            "--operator-image-source",
            "package",
            "--operator-image",
            &format!("registry.example.com/operator@{digest}"),
            "--operator-image-digest",
            &digest,
            "--operator-image-package-id",
            "pkg_operator",
            "--operator-image-package-version",
            "1.2.3",
        ])
        .expect("operator image arguments should parse");

        let report = parse_operator_image_report(&args.operator_image)
            .expect("package identity should validate")
            .expect("identity should be present");
        assert_eq!(report.source, OperatorImageSource::Package);
        assert_eq!(report.package_id.as_deref(), Some("pkg_operator"));
        assert_eq!(report.package_version.as_deref(), Some("1.2.3"));
    }

    #[test]
    fn installer_operator_image_override_is_not_an_image_receipt() {
        temp_env::with_var(
            "ALIEN_OPERATOR_IMAGE",
            Some("registry.example.com/operator:installer-override"),
            || {
                let args =
                    OperatorCliArgs::try_parse_from(["operator", "--platform", "kubernetes"])
                        .expect("operator arguments should parse");

                assert!(parse_operator_image_report(&args.operator_image)
                    .expect("installer override must not parse as a receipt")
                    .is_none());
            },
        );
    }

    #[test]
    fn configured_operator_image_identity_rejects_package_fields() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let args = OperatorCliArgs::try_parse_from([
            "operator",
            "--platform",
            "aws",
            "--operator-image-source",
            "configured",
            "--operator-image",
            &format!("registry.example.com/operator@{digest}"),
            "--operator-image-digest",
            &digest,
            "--operator-image-package-id",
            "pkg_operator",
        ])
        .expect("operator image arguments should parse");

        let error = parse_operator_image_report(&args.operator_image)
            .expect_err("configured image must not carry package fields");
        assert_eq!(error.code, "CONFIGURATION_ERROR");
        assert!(error.message.contains("must not include package identity"));
    }

    #[test]
    fn operator_image_identity_is_optional_for_older_installations() {
        let args = OperatorCliArgs::try_parse_from(["operator", "--platform", "kubernetes"])
            .expect("operator arguments should parse");
        assert!(parse_operator_image_report(&args.operator_image)
            .unwrap()
            .is_none());
    }
}

#[cfg(test)]
mod initialize_tests {
    use super::{initialize_with_manager, InitialDesiredReleaseArg};
    use alien_core::Platform;
    use alien_manager_api::types::HelmRelease;
    use axum::{routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    async fn register(signing: Option<&crate::protected::ReleaseSigning>) -> serde_json::Value {
        let received = Arc::new(Mutex::new(None));
        let app = Router::new().route(
            "/v1/initialize",
            post({
                let received = received.clone();
                move |Json(body): Json<serde_json::Value>| async move {
                    *received.lock().unwrap() = Some(body);
                    Json(serde_json::json!({
                        "deploymentId": "dep_a",
                        "deploymentModel": "pull",
                        "token": "ax_dep_a"
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let sync_url = url::Url::parse(&format!("http://{address}")).unwrap();

        let (deployment_id, token) = initialize_with_manager(
            &sync_url,
            "ax_dg_setup",
            Platform::Kubernetes,
            None,
            Some("orders"),
            None,
            None,
            None,
            None,
            Some("helm"),
            Some(&HelmRelease {
                name: "shop-operator".to_string(),
                namespace: "customer-shop".to_string(),
            }),
            signing,
            InitialDesiredReleaseArg::Active,
            &serde_json::Map::new(),
        )
        .await
        .expect("initialize succeeds");

        assert_eq!(deployment_id, "dep_a");
        assert_eq!(token.as_deref(), Some("ax_dep_a"));
        let body = received.lock().unwrap().take().expect("initialize request");
        body
    }

    #[tokio::test]
    async fn helm_registration_reports_the_release_name_and_namespace() {
        let body = register(None).await;
        assert_eq!(body["setupMethod"], "helm");
        assert_eq!(
            body["helmRelease"],
            serde_json::json!({"name": "shop-operator", "namespace": "customer-shop"})
        );
        assert!(
            body.get("stackSettings")
                .is_none_or(|settings| settings.get("signing").is_none()),
            "an install without pinned signing reports none: {body:#}"
        );
    }

    #[tokio::test]
    async fn a_protected_registration_reports_the_signing_the_install_pinned() {
        let signing = crate::protected::test_signing("shop");
        let body = register(Some(&signing)).await;
        assert_eq!(
            body["stackSettings"]["signing"],
            serde_json::json!({
                "fingerprint": signing.settings.fingerprint,
                "channel": "production",
            })
        );
    }
}

#[cfg(test)]
mod plain_http_warning_tests {
    use super::plain_http_url_warning;

    #[test]
    fn only_a_non_https_manager_url_is_warned_about() {
        let warning = plain_http_url_warning("http://manager.example.test:8080").unwrap();
        assert!(
            warning.contains("http://manager.example.test:8080"),
            "{warning}"
        );
        assert!(warning.contains("https://"), "{warning}");
        assert!(plain_http_url_warning("https://manager.example.test").is_none());
        assert!(plain_http_url_warning("HTTPS://manager.example.test").is_none());
    }
}

/// Startup in identity Secret mode, driven through `run_operator_cli` against a fake Kubernetes
/// API server and a fake manager, both real HTTP servers on loopback.
#[cfg(all(test, unix))]
mod secret_startup_tests {
    use super::*;
    use alien_core::Platform;
    use axum::{
        extract::{Path as AxPath, State},
        http::StatusCode,
        response::{IntoResponse, Response},
        routing::{get, post},
        Json, Router,
    };
    use base64::Engine as _;
    use clap::Parser;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };

    // ----- a Kubernetes API server that serves one Secret, with `resourceVersion` checks -----

    #[derive(Clone, Default)]
    struct Kube {
        secret: Arc<Mutex<Option<serde_json::Value>>>,
        version: Arc<AtomicUsize>,
        puts: Arc<AtomicUsize>,
    }

    fn status(code: u16, reason: &str) -> Response {
        (
            StatusCode::from_u16(code).unwrap(),
            Json(serde_json::json!({
                "kind": "Status", "apiVersion": "v1", "status": "Failure",
                "reason": reason, "code": code, "message": reason,
                "details": {"name": "identity", "kind": "secrets"},
            })),
        )
            .into_response()
    }

    async fn kube_get(State(kube): State<Kube>, AxPath(_): AxPath<(String, String)>) -> Response {
        match kube.secret.lock().unwrap().clone() {
            Some(secret) => Json(secret).into_response(),
            None => status(404, "NotFound"),
        }
    }

    async fn kube_put(
        State(kube): State<Kube>,
        AxPath(_): AxPath<(String, String)>,
        Json(mut body): Json<serde_json::Value>,
    ) -> Response {
        kube.puts.fetch_add(1, Ordering::SeqCst);
        let mut current = kube.secret.lock().unwrap();
        let Some(existing) = current.as_ref() else {
            return status(404, "NotFound");
        };
        if existing["metadata"]["resourceVersion"] != body["metadata"]["resourceVersion"] {
            return status(409, "Conflict");
        }
        body["metadata"]["uid"] = existing["metadata"]["uid"].clone();
        body["metadata"]["resourceVersion"] = (kube.version.fetch_add(1, Ordering::SeqCst) + 100)
            .to_string()
            .into();
        *current = Some(body.clone());
        Json(body).into_response()
    }

    impl Kube {
        /// An empty Secret, as the chart creates it.
        fn with_empty_secret() -> Self {
            let kube = Self::default();
            *kube.secret.lock().unwrap() = Some(serde_json::json!({
                "apiVersion": "v1", "kind": "Secret",
                "metadata": {"name": "identity", "namespace": "ns", "uid": "uid-1", "resourceVersion": "1"},
            }));
            kube
        }
        async fn serve(&self) -> String {
            let app = Router::new()
                .route(
                    "/api/v1/namespaces/{ns}/secrets/{name}",
                    get(kube_get).put(kube_put),
                )
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
        fn identity(&self) -> Option<serde_json::Value> {
            let secret = self.secret.lock().unwrap().clone()?;
            let encoded = secret["data"]["identity"].as_str()?.to_owned();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap();
            serde_json::from_slice(&bytes).ok()
        }
        fn put_identity(&self, identity: serde_json::Value) {
            let mut secret = self.secret.lock().unwrap();
            let secret = secret.as_mut().unwrap();
            secret["data"] = serde_json::json!({
                "identity": base64::engine::general_purpose::STANDARD
                    .encode(identity.to_string()),
            });
            secret["metadata"]["resourceVersion"] = "50".into();
        }
    }

    // ----- a manager: codes enroll once, a key proves itself by its hash -----

    #[derive(Clone, Default)]
    struct Manager {
        /// code -> the key hash it enrolled, once used
        codes: Arc<Mutex<HashMap<String, Option<String>>>>,
        keys: Arc<Mutex<Vec<String>>>,
        enrolls: Arc<AtomicUsize>,
        accepted: Arc<AtomicUsize>,
        exchanges: Arc<AtomicUsize>,
    }

    fn hash_of(key: &str) -> String {
        Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    async fn manager_enroll(
        State(m): State<Manager>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        m.enrolls.fetch_add(1, Ordering::SeqCst);
        let hash = body["initialKeyHash"].as_str().unwrap().to_owned();
        {
            let mut codes = m.codes.lock().unwrap();
            match codes.get_mut(body["code"].as_str().unwrap_or_default()) {
                Some(used @ None) => *used = Some(hash.clone()),
                Some(Some(used)) if *used == hash => {}
                // Used by someone else, or not a code at all.
                _ => return StatusCode::UNAUTHORIZED.into_response(),
            }
        }
        m.accepted.fetch_add(1, Ordering::SeqCst);
        m.keys.lock().unwrap().push(hash);
        Json(serde_json::json!({
            "deploymentId": "dep_1", "revision": 1,
            "expiresAt": chrono::Utc::now() + chrono::Duration::hours(23),
        }))
        .into_response()
    }

    async fn manager_exchange(
        State(m): State<Manager>,
        Json(body): Json<serde_json::Value>,
    ) -> Response {
        m.exchanges.fetch_add(1, Ordering::SeqCst);
        let hash = hash_of(body["proof"]["key"].as_str().unwrap_or_default());
        if !m.keys.lock().unwrap().contains(&hash) {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        Json(serde_json::json!({
            "token": "ax_cap_v1_fixture",
            "expiresAt": chrono::Utc::now() + chrono::Duration::minutes(30),
        }))
        .into_response()
    }

    impl Manager {
        fn with_codes(codes: &[&str]) -> Self {
            let manager = Self::default();
            for code in codes {
                manager.codes.lock().unwrap().insert((*code).into(), None);
            }
            manager
        }
        async fn serve(&self) -> String {
            let app = Router::new()
                .route("/v1/identity/enroll", post(manager_enroll))
                .route("/v1/identity/exchange", post(manager_exchange))
                .with_state(self.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            url
        }
    }

    // ----- one pod's start -----

    struct Pod {
        _directory: tempfile::TempDir,
        args: Args,
        operator_image: OperatorImageArgs,
    }

    fn token(manager: &str, code: &str) -> String {
        let payload = serde_json::json!({"u": manager, "c": code}).to_string();
        format!(
            "ax_join_v1_{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload)
        )
    }

    /// A pod with the token mounted (or none), a cache directory of its own, and the identity Secret
    /// named `identity` in `ns`.
    fn pod(token: Option<String>) -> Pod {
        let directory = tempfile::tempdir().unwrap();
        let mut argv: Vec<String> = [
            "operator",
            "--platform",
            "kubernetes",
            "--namespace",
            "ns",
            "--identity-secret",
            "identity",
            "--otlp-port",
            "0",
        ]
        .map(String::from)
        .into();
        argv.extend([
            "--data-dir".into(),
            directory.path().join("data").display().to_string(),
        ]);
        if let Some(token) = token {
            let file = directory.path().join("token");
            std::fs::write(&file, token).unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
            argv.extend(["--enrollment-token-file".into(), file.display().to_string()]);
        }
        let OperatorCliArgs {
            args,
            operator_image,
        } = OperatorCliArgs::try_parse_from(argv).expect("parse operator test arguments");
        Pod {
            _directory: directory,
            args,
            operator_image,
        }
    }

    /// Start the pod and wait a moment: `Err` when it stopped, `Ok` when it was still running.
    async fn start(pod: Pod, api: &str) -> std::result::Result<(), AlienError<ErrorData>> {
        let run = TEST_KUBE_SERVER.scope(
            api.to_string(),
            run_operator_cli(
                pod.args,
                pod.operator_image,
                NOOP_INIT,
                NOOP_DEBUG_LOOP_HOOK,
                NOOP_ACCESS_REQUEST_LOOP_HOOK,
                NOOP_OPERATIONS_EXEC_LOOP_HOOK,
                NOOP_OPERATIONS_SYNC_HANDLER_HOOK,
            ),
        );
        match tokio::time::timeout(std::time::Duration::from_secs(6), run).await {
            Ok(result) => result,
            Err(_) => Ok(()),
        }
    }

    fn identity_json(manager: &str, key: &str) -> serde_json::Value {
        serde_json::json!({
            "managerUrl": manager, "audience": manager, "deploymentId": "dep_1",
            "current": key, "expiresAt": chrono::Utc::now() + chrono::Duration::hours(20),
            "enrolledCodeHash": null, "pendingEnrollment": null, "previous": null,
            "pending": null, "pendingStartedAt": null,
        })
    }

    #[tokio::test]
    async fn a_missing_secret_with_a_token_mounted_stops_before_the_code_is_used() {
        let manager = Manager::with_codes(&["code-1"]);
        let url = manager.serve().await;
        let kube = Kube::default(); // no Secret at all
        let api = kube.serve().await;
        let error = start(pod(Some(token(&url, "code-1"))), &api)
            .await
            .expect_err("an operator with nowhere to keep its identity must not enroll");
        assert!(error.to_string().contains("identity Secret"), "{error}");
        assert_eq!(
            manager.enrolls.load(Ordering::SeqCst),
            0,
            "the code was used"
        );
        assert!(kube.secret.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_used_token_on_restart_keeps_the_enrolled_identity() {
        let manager = Manager::with_codes(&["code-1"]);
        let url = manager.serve().await;
        let kube = Kube::with_empty_secret();
        let api = kube.serve().await;
        // First start: enrolls.
        start(pod(Some(token(&url, "code-1"))), &api)
            .await
            .expect("first start");
        assert_eq!(manager.accepted.load(Ordering::SeqCst), 1);
        let enrolled = kube.identity().expect("the identity reached the Secret");
        assert_eq!(enrolled["deploymentId"], "dep_1");
        // A restart with the same, now used, token: the saved identity is the credential.
        start(pod(Some(token(&url, "code-1"))), &api)
            .await
            .expect("a used token must not stop an enrolled operator");
        assert_eq!(manager.accepted.load(Ordering::SeqCst), 1, "enrolled again");
        assert_eq!(kube.identity().unwrap()["current"], enrolled["current"]);
        assert!(manager.exchanges.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn a_used_token_on_restart_without_an_enrolled_secret_says_to_issue_a_new_one() {
        let manager = Manager::with_codes(&["code-1"]);
        let url = manager.serve().await;
        // The code was used by an earlier install; this Secret holds no identity.
        manager
            .codes
            .lock()
            .unwrap()
            .insert("code-1".into(), Some("someone-else".into()));
        let kube = Kube::with_empty_secret();
        let api = kube.serve().await;
        let error = start(pod(Some(token(&url, "code-1"))), &api)
            .await
            .expect_err("nothing can enroll with a used code");
        assert!(
            error.to_string().contains("Issue a new enrollment token"),
            "{error}"
        );
        assert!(kube.identity().is_none_or(|i| i["deploymentId"] == ""));
    }

    #[tokio::test]
    async fn two_pods_enrolling_at_once_leave_one_identity_that_the_manager_knows() {
        let manager = Manager::with_codes(&["code-1"]);
        let url = manager.serve().await;
        let kube = Kube::with_empty_secret();
        let api = kube.serve().await;
        let (a, b) = tokio::join!(
            start(pod(Some(token(&url, "code-1"))), &api),
            start(pod(Some(token(&url, "code-1"))), &api),
        );
        // Both pods may send the one key the first of them saved in the Secret; the manager
        // never accepts two different keys for one code.
        let distinct: std::collections::HashSet<_> =
            manager.keys.lock().unwrap().iter().cloned().collect();
        assert_eq!(distinct.len(), 1, "a code enrolled two different keys");
        // At least one pod runs on the identity that reached the Secret.
        assert!(a.is_ok() || b.is_ok(), "{a:?} {b:?}");
        let saved = kube.identity().expect("an identity in the Secret");
        assert_eq!(saved["deploymentId"], "dep_1");
        let key = saved["current"].as_str().unwrap();
        assert!(
            manager.keys.lock().unwrap().contains(&hash_of(key)),
            "the Secret holds a key the manager never accepted"
        );
    }

    #[tokio::test]
    async fn a_refused_token_then_a_corrected_token_for_another_manager_ends_enrolled() {
        // The first manager does not know the code: the enrollment is refused and an
        // unenrolled candidate stays in the Secret.
        let first = Manager::with_codes(&[]);
        let first_url = first.serve().await;
        let kube = Kube::with_empty_secret();
        let api = kube.serve().await;
        start(pod(Some(token(&first_url, "code-1"))), &api)
            .await
            .expect_err("a refused code stops the start");
        assert!(kube.identity().is_some_and(|i| i["deploymentId"] == ""));
        // A corrected token names another manager: the candidate is discarded, not held to
        // the first manager.
        let second = Manager::with_codes(&["code-2"]);
        let second_url = second.serve().await;
        start(pod(Some(token(&second_url, "code-2"))), &api)
            .await
            .expect("a corrected token must recover the install");
        let saved = kube.identity().expect("an identity in the Secret");
        assert_eq!(saved["deploymentId"], "dep_1");
        assert_eq!(saved["managerUrl"], second_url.as_str());
        assert_eq!(second.accepted.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_secret_naming_another_manager_or_plain_http_is_refused_at_start() {
        let manager = Manager::with_codes(&[]);
        let url = manager.serve().await;
        for (saved, token_for) in [
            ("https://attacker.example", Some(url.clone())),
            ("http://attacker.example", Some(url.clone())),
            ("http://attacker.example", None),
        ] {
            let kube = Kube::with_empty_secret();
            kube.put_identity(identity_json(saved, "ax_day_v1_x"));
            let api = kube.serve().await;
            let token = token_for.map(|url| token(&url, "code-1"));
            let error = start(pod(token), &api)
                .await
                .expect_err(&format!("{saved} must be refused"));
            assert!(
                error
                    .to_string()
                    .contains("manager address saved in the identity Secret"),
                "{error}"
            );
        }
        assert_eq!(manager.exchanges.load(Ordering::SeqCst), 0);
    }
}
