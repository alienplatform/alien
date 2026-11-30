//! Builder for constructing an `AlienManager` with customizable providers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use alien_bindings::BindingsProviderApi;
use alien_core::Platform;
use alien_error::AlienError;
use tracing::{info, warn};

use crate::auth::Authz;
use crate::config::ManagerConfig;
use crate::error::ErrorData;
use crate::server::AlienManager;
use crate::traits::*;

pub struct AlienManagerBuilder {
    config: ManagerConfig,
    deployment_store: Option<Arc<dyn DeploymentStore>>,
    release_store: Option<Arc<dyn ReleaseStore>>,
    token_store: Option<Arc<dyn TokenStore>>,
    credential_resolver: Option<Arc<dyn CredentialResolver>>,
    telemetry_backend: Option<Arc<dyn TelemetryBackend>>,
    auth_validator: Option<Arc<dyn AuthValidator>>,
    runtime_credentials: Option<Arc<crate::auth::runtime_capability::RuntimeCredentials>>,
    runtime_identity_verifier:
        Option<Arc<dyn crate::auth::identity_exchange::RuntimeIdentityVerifier>>,
    authz: Option<Arc<dyn Authz>>,
    project_store: Option<Arc<dyn ProjectStore>>,
    server_bindings: Option<ServerBindings>,
    extra_routes: Option<axum::Router<crate::routes::AppState>>,
    platform_routes: Option<axum::Router<crate::routes::AppState>>,
    dev_status_tx: Option<tokio::sync::watch::Sender<()>>,
    log_buffer: Option<Arc<crate::dev::LogBuffer>>,
    /// When `true`, the default `/v1/initialize` route is omitted from the router.
    /// Use this when embedding in a process that overrides initialize via `extra_routes`.
    skip_initialize: bool,
    /// When `true`, the install script (`/v1/install`) is omitted from the router.
    skip_install: bool,
    /// Override the bindings provider for cross-account registry access.
    /// When set in `with_standalone_defaults()`, this is stored in `ServerBindings`
    /// so `reconcile_registry_access()` can load the artifact registry and grant
    /// cross-account ECR/GAR pull permissions.
    bindings_provider_override: Option<Arc<dyn alien_bindings::BindingsProviderApi>>,
    /// Per-target bindings providers, keyed by platform. Each target cloud has
    /// its own artifact registry (ECR/GAR/ACR). Stored in `ServerBindings` so
    /// `reconcile_registry_access()` can look up the correct provider.
    target_bindings_providers_override: Option<
        std::collections::HashMap<
            alien_core::Platform,
            Arc<dyn alien_bindings::BindingsProviderApi>,
        >,
    >,
    /// The embedder's importers, layered over Alien's in every stack's importer registry.
    host_importers: fn(&mut alien_infra::ImporterRegistry),
    /// Chart settings; `Some` serves Helm charts from the registry.
    charts: Option<Arc<crate::routes::charts::ChartSettings>>,
    /// Release channels; `None` sends every release to every deployment.
    release_channels: Option<Arc<dyn crate::traits::ReleaseChannelStore>>,
    /// Signer lists, pending changes and signed config.
    signing: Option<Arc<dyn crate::traits::SigningStore>>,
    /// Signs air-gapped bundles.
    bundle_signing_key: Option<Arc<alien_core::bundle_signature::BundleSigner>>,
    /// Where bundles' charts and Operator images come from.
    bundle_sources: Option<Arc<dyn crate::traits::BundleSourceResolver>>,
    /// Where extension bundles are stored.
    extension_bundle_store: Option<Arc<dyn crate::traits::ExtensionBundleStore>>,
    /// Where deployment values are kept; `None` serves no values.
    value_store: Option<Arc<crate::values::ValueStore>>,
    /// Who may use the value endpoints; the standalone rules when unset.
    value_access: Option<Arc<dyn crate::values::ValueAccessAuthorizer>>,
    /// The state directory is lost when the process restarts.
    ephemeral_state_dir: bool,
    /// Where the controllers of extensions are found on this machine, for `alien dev`.
    local_extension_controllers: Option<crate::extension_bundles::LocalControllers>,
}

impl AlienManagerBuilder {
    pub fn new(config: ManagerConfig) -> Self {
        Self {
            config,
            deployment_store: None,
            release_store: None,
            token_store: None,
            credential_resolver: None,
            telemetry_backend: None,
            auth_validator: None,
            runtime_credentials: None,
            runtime_identity_verifier: None,
            authz: None,
            project_store: None,
            server_bindings: None,
            extra_routes: None,
            platform_routes: None,
            dev_status_tx: None,
            log_buffer: None,
            skip_initialize: false,
            skip_install: false,
            bindings_provider_override: None,
            target_bindings_providers_override: None,
            host_importers: alien_infra::HostRegistrations::NONE.importers,
            charts: None,
            release_channels: None,
            signing: None,
            bundle_signing_key: None,
            bundle_sources: None,
            extension_bundle_store: None,
            value_store: None,
            value_access: None,
            ephemeral_state_dir: false,
            local_extension_controllers: None,
        }
    }

    /// Keep extension bundles in `store`. Without it, a manager with a state directory keeps
    /// them under it, and one without stores none.
    pub fn extension_bundle_store(
        mut self,
        store: Arc<dyn crate::traits::ExtensionBundleStore>,
    ) -> Self {
        self.extension_bundle_store = Some(store);
        self
    }

    /// Say that the state directory does not survive a restart (see
    /// [`crate::values::state_dir_is_ephemeral`]). Values that would be kept in
    /// it are then refused; a values key keeps them in the key-value store
    /// instead.
    pub fn ephemeral_state_dir(mut self, ephemeral: bool) -> Self {
        self.ephemeral_state_dir = ephemeral;
        self
    }

    /// Keep deployment values (see [`crate::values`]) in `store`. Without
    /// it the manager serves no values and does not advertise the
    /// capability. Standalone defaults use the manager's own database, or
    /// its key-value binding when one is configured.
    pub fn value_store(mut self, store: crate::values::ValueStore) -> Self {
        self.value_store = Some(Arc::new(store));
        self
    }

    /// Decide who may use the value endpoints. Default: the same tokens and
    /// deployment rights as the rest of the API.
    pub fn value_access(
        mut self,
        authorizer: Arc<dyn crate::values::ValueAccessAuthorizer>,
    ) -> Self {
        self.value_access = Some(authorizer);
        self
    }

    /// Run each extension's controller as a process on this machine, as `alien dev` does.
    /// Without it, a manager runs no controller process.
    pub fn local_extension_controllers(
        mut self,
        local: crate::extension_bundles::LocalControllers,
    ) -> Self {
        self.local_extension_controllers = Some(local);
        self
    }

    /// Sign air-gapped bundles with the Ed25519 `key` alone. Environments
    /// pin its public key, so it must stay the same across restarts and
    /// replicas.
    pub fn bundle_signing_key(
        mut self,
        key: alien_core::bundle_signature::BundleSigningKey,
    ) -> Self {
        self.bundle_signing_key = Some(Arc::new(
            alien_core::bundle_signature::BundleSigner::legacy(key),
        ));
        self
    }

    /// Sign air-gapped bundles with `signer`: its Ed25519 key and, when it
    /// has one, the key of its bundle key chain. Both must stay the same
    /// across restarts and replicas.
    pub fn bundle_signer(mut self, signer: alien_core::bundle_signature::BundleSigner) -> Self {
        self.bundle_signing_key = Some(Arc::new(signer));
        self
    }

    /// Resolve bundles' charts and Operator images with `resolver`, for a
    /// manager whose charts are published elsewhere. Without it, bundles use
    /// the charts this manager serves (see [`Self::charts`]).
    pub fn bundle_sources(
        mut self,
        resolver: Arc<dyn crate::traits::BundleSourceResolver>,
    ) -> Self {
        self.bundle_sources = Some(resolver);
        self
    }

    /// Store signer lists and signed config (see [`crate::traits::SigningStore`]).
    pub fn signing(mut self, store: Arc<dyn crate::traits::SigningStore>) -> Self {
        self.signing = Some(store);
        self
    }

    /// Route releases through channels (see [`crate::traits::ReleaseChannelStore`]).
    /// Standalone defaults set a SQLite store next to the SQLite deployment store.
    pub fn release_channels(mut self, store: Arc<dyn crate::traits::ReleaseChannelStore>) -> Self {
        self.release_channels = Some(store);
        self
    }

    /// Serve an installable Helm chart for every release with a Kubernetes
    /// stack at `oci://<manager>/charts/<stack-id>`, pre-wired to this
    /// manager.
    pub fn charts(mut self, settings: crate::routes::charts::ChartSettings) -> Self {
        self.charts = Some(Arc::new(settings));
        self
    }

    pub fn deployment_store(mut self, store: Arc<dyn DeploymentStore>) -> Self {
        self.deployment_store = Some(store);
        self
    }

    pub fn release_store(mut self, store: Arc<dyn ReleaseStore>) -> Self {
        self.release_store = Some(store);
        self
    }

    pub fn token_store(mut self, store: Arc<dyn TokenStore>) -> Self {
        self.token_store = Some(store);
        self
    }

    pub fn credential_resolver(mut self, resolver: Arc<dyn CredentialResolver>) -> Self {
        self.credential_resolver = Some(resolver);
        self
    }

    pub fn telemetry_backend(mut self, backend: Arc<dyn TelemetryBackend>) -> Self {
        self.telemetry_backend = Some(backend);
        self
    }

    pub fn auth_validator(mut self, validator: Arc<dyn AuthValidator>) -> Self {
        self.auth_validator = Some(validator);
        self
    }

    /// Accept bounded runtime credentials in addition to the configured validator.
    /// Issuers and receivers must share this manager's audience and signing key.
    pub fn runtime_credentials(
        mut self,
        credentials: Arc<crate::auth::runtime_capability::RuntimeCredentials>,
    ) -> Self {
        self.runtime_credentials = Some(credentials);
        self
    }

    /// Enable identity exchange using authoritative component proof verification.
    /// Requires `runtime_credentials` to configure this manager's issuer/receiver.
    pub fn runtime_identity_verifier(
        mut self,
        verifier: Arc<dyn crate::auth::identity_exchange::RuntimeIdentityVerifier>,
    ) -> Self {
        self.runtime_identity_verifier = Some(verifier);
        self
    }

    /// Inject the authorization policy. Default:
    /// [`crate::providers::OssAuthz`].
    pub fn authz(mut self, authz: Arc<dyn Authz>) -> Self {
        self.authz = Some(authz);
        self
    }

    /// Inject the project lookup the registry proxy authorizes image access
    /// with. Default: [`crate::providers::SingleWorkspaceProjects`].
    pub fn project_store(mut self, store: Arc<dyn ProjectStore>) -> Self {
        self.project_store = Some(store);
        self
    }

    pub fn server_bindings(mut self, bindings: ServerBindings) -> Self {
        self.server_bindings = Some(bindings);
        self
    }

    /// Set the primary bindings provider (for registry proxy, credential resolution, etc.)
    pub fn bindings_provider(
        mut self,
        provider: Arc<dyn alien_bindings::BindingsProviderApi>,
    ) -> Self {
        self.bindings_provider_override = Some(provider);
        self
    }

    pub fn extra_routes(mut self, routes: axum::Router<crate::routes::AppState>) -> Self {
        self.extra_routes = Some(routes);
        self
    }

    /// Add platform-specific routes that are merged into the main router.
    pub fn platform_routes(mut self, routes: axum::Router<crate::routes::AppState>) -> Self {
        self.platform_routes = Some(routes);
        self
    }

    pub fn dev_status(mut self, tx: tokio::sync::watch::Sender<()>) -> Self {
        self.dev_status_tx = Some(tx);
        self
    }

    /// Provide a custom log buffer. If not set, a new empty one is created.
    pub fn log_buffer(mut self, buffer: Arc<crate::dev::LogBuffer>) -> Self {
        self.log_buffer = Some(buffer);
        self
    }

    /// Skip the default `/v1/initialize` route so a custom one can be provided via `extra_routes`.
    pub fn skip_initialize(mut self) -> Self {
        self.skip_initialize = true;
        self
    }

    /// Skip the install script (`/v1/install`) route.
    /// Use this when binaries are distributed through a separate packages service.
    pub fn skip_install(mut self) -> Self {
        self.skip_install = true;
        self
    }

    /// Registers the embedder's importers. The manager layers them over Alien's built-in
    /// importers, and a stack's extensions over both, each time it imports a stack's setup.
    ///
    /// ```ignore
    /// builder.host_importers(my_controllers::register_importers);
    /// ```
    pub fn host_importers(mut self, register: fn(&mut alien_infra::ImporterRegistry)) -> Self {
        self.host_importers = register;
        self
    }

    /// Set up SQLite-backed standalone providers from a TOML config.
    ///
    /// This is the primary way to configure a standalone manager. It creates
    /// SQLite stores, wires credential resolution, telemetry, auth, and
    /// server bindings from the typed `ManagerTomlConfig` fields.
    ///
    /// Already-set providers are NOT overridden — explicit `.deployment_store(...)`
    /// etc. calls always win.
    #[cfg(feature = "sqlite")]
    pub async fn with_standalone_defaults(
        mut self,
        toml_config: &crate::standalone_config::ManagerTomlConfig,
    ) -> crate::error::Result<Self> {
        use alien_bindings::providers::{kv::local::LocalKv, storage::local::LocalStorage};
        use alien_bindings::{BindingsProvider, BindingsProviderApi};
        use alien_client_config::ClientConfigExt;
        use alien_core::Platform;
        use alien_error::{Context, IntoAlienError};
        use std::collections::HashMap;

        // --- SQLite database (shared by all default stores) ---
        let state_dir_for_db = self
            .config
            .state_dir
            .as_ref()
            .cloned()
            .unwrap_or_else(|| std::path::PathBuf::from("alien-data"));
        let db_path = self
            .config
            .db_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                state_dir_for_db
                    .join("manager.db")
                    .to_string_lossy()
                    .into_owned()
            });
        let db = Arc::new(
            crate::stores::sqlite::SqliteDatabase::new_with_key(
                &db_path,
                toml_config.database.encryption_key.as_deref(),
            )
            .await
            .context(ErrorData::ServerInitFailed {
                reason: format!("Failed to initialize database at '{}'", db_path),
            })?,
        );

        // --- Stores (only set if not already provided) ---
        // Channel routing joins the deployments table, so it comes with the
        // SQLite deployment store.
        // Routing is in the deployment store's database only when this builder
        // creates both; a channel store supplied by the embedder keeps its own.
        let routing_in_db = self.deployment_store.is_none() && self.release_channels.is_none();
        if routing_in_db {
            self.release_channels = Some(Arc::new(
                crate::stores::sqlite::SqliteReleaseChannelStore::new(db.clone()),
            ));
        }
        if self.signing.is_none() {
            self.signing = Some(Arc::new(crate::stores::sqlite::SqliteSigningStore::new(
                db.clone(),
            )));
        }
        if self.deployment_store.is_none() {
            let store = crate::stores::sqlite::SqliteDeploymentStore::new(db.clone());
            self.deployment_store = Some(Arc::new(if routing_in_db {
                store.with_routing_in_db()
            } else {
                store
            }));
        }
        if self.release_store.is_none() {
            self.release_store = Some(Arc::new(crate::stores::sqlite::SqliteReleaseStore::new(
                db.clone(),
            )));
        }
        if self.token_store.is_none() {
            self.token_store = Some(Arc::new(crate::stores::sqlite::SqliteTokenStore::new(
                db.clone(),
            )));
        }

        // --- Target bindings providers (artifact registry + impersonation) ---
        // Built early because the credential resolver needs to know whether
        // cross-account impersonation bindings exist.
        let mut target_bindings: HashMap<Platform, Arc<dyn BindingsProviderApi>> = self
            .target_bindings_providers_override
            .take()
            .unwrap_or_default();

        {
            // Collect per-platform bindings from TOML config (artifact registry +
            // impersonation). Each platform gets a single BindingsProvider with
            // all its bindings merged into one provider.
            let ar = &toml_config.artifact_registry;
            let imp = &toml_config.impersonation;

            for (platform, ar_binding) in [
                (Platform::Aws, &ar.aws),
                (Platform::Gcp, &ar.gcp),
                (Platform::Azure, &ar.azure),
            ] {
                if target_bindings.contains_key(&platform) {
                    continue; // explicit override wins
                }

                let mut bindings = HashMap::new();

                if let Some(ref ar_val) = ar_binding {
                    bindings.insert(
                        "artifacts".to_string(),
                        serde_json::to_value(ar_val).into_alien_error().context(
                            ErrorData::ServerInitFailed {
                                reason: format!("Failed to serialize {} AR binding", platform),
                            },
                        )?,
                    );
                }

                for (name, binding) in imp.target_bindings(platform) {
                    bindings.insert(
                        name.to_string(),
                        serde_json::to_value(binding).into_alien_error().context(
                            ErrorData::ServerInitFailed {
                                reason: format!(
                                    "Failed to serialize {} impersonation binding",
                                    platform
                                ),
                            },
                        )?,
                    );
                }

                if bindings.is_empty() {
                    continue;
                }

                let config = alien_core::ClientConfig::from_std_env(platform)
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: format!(
                            "{platform} artifact registry is configured in alien-manager.toml but {platform} credentials are not available. \
                             Either provide valid {platform} credentials or remove the [artifact-registry.{platform_lower}] section from the config.",
                            platform = platform,
                            platform_lower = format!("{}", platform).to_lowercase(),
                        ),
                    })?;
                let provider = BindingsProvider::new(config, bindings).context(
                    ErrorData::ServerInitFailed {
                        reason: format!("Failed to create {} target bindings provider", platform),
                    },
                )?;
                info!(platform = %platform, "Target bindings provider configured from TOML");
                target_bindings
                    .insert(platform, Arc::new(provider) as Arc<dyn BindingsProviderApi>);
            }
        }

        // --- Credential resolver ---
        // When impersonation bindings exist, use ImpersonationCredentialResolver
        // for cross-account SA impersonation. Otherwise fall back to
        // EnvironmentCredentialResolver (direct env creds — for single-account setups
        // where only artifact registry is configured, no impersonation).
        if self.credential_resolver.is_none() {
            self.credential_resolver = Some(credential_resolver_from_config(
                &toml_config.impersonation,
                &target_bindings,
                std::env::vars().collect(),
            ));
        }

        // --- Telemetry backend ---
        // Forward to the configured OTLP endpoint, and keep recent logs
        // readable through the manager (`alien logs`).
        if self.telemetry_backend.is_none() {
            let forward = if let Some(ref endpoint) = toml_config.telemetry.otlp_endpoint {
                Arc::new(
                    crate::providers::otlp_forwarding::OtlpForwardingBackend::new(
                        endpoint.clone(),
                        toml_config.telemetry.headers.clone(),
                    ),
                ) as Arc<dyn TelemetryBackend>
            } else {
                Arc::new(crate::providers::NullTelemetryBackend) as Arc<dyn TelemetryBackend>
            };
            let buffer = self
                .log_buffer
                .get_or_insert_with(|| Arc::new(crate::dev::LogBuffer::new()))
                .clone();
            self.telemetry_backend = Some(Arc::new(
                crate::providers::recent_logs::RecentLogsBackend::new(forward, buffer),
            ));
        }

        // --- Auth validator ---
        if self.auth_validator.is_none() {
            self.auth_validator = Some(Arc::new(
                crate::providers::token_db_validator::TokenDbValidator::new(
                    self.token_store.clone().unwrap(),
                ),
            ));
        }

        // --- ServerBindings (command server, registry, bindings providers) ---
        if self.server_bindings.is_none() {
            let state_dir = self
                .config
                .state_dir
                .as_ref()
                .cloned()
                .unwrap_or_else(|| std::path::PathBuf::from("alien-data"));

            // -- Commands KV: from TOML config or local filesystem --
            let kv: Arc<dyn alien_bindings::traits::Kv> = if let Some(ref kv_binding) =
                toml_config.commands.kv
            {
                let mut bindings = HashMap::new();
                bindings.insert(
                    "kv".to_string(),
                    serde_json::to_value(kv_binding)
                        .into_alien_error()
                        .context(ErrorData::ServerInitFailed {
                            reason: "Failed to serialize KV binding".to_string(),
                        })?,
                );
                // Need a ClientConfig for the platform the KV binding targets
                let platform = kv_binding_platform(kv_binding);
                let config = alien_core::ClientConfig::from_std_env(platform)
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: format!("Failed to load {} credentials for commands KV", platform),
                    })?;
                let provider = BindingsProvider::new(config, bindings).context(
                    ErrorData::ServerInitFailed {
                        reason: "Failed to create KV bindings provider".to_string(),
                    },
                )?;
                let kv = provider
                    .load_kv("kv")
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to load KV binding".to_string(),
                    })?;
                let values_key = match &toml_config.commands.values_key {
                    Some(binding) => Some(load_values_key(binding).await?),
                    None => None,
                };
                if self.value_store.is_none() {
                    if let Some(key) = &values_key {
                        let cipher =
                            Arc::new(crate::values::EnvelopeCipher::new(key.clone(), kv.clone()));
                        self.value_store = Some(Arc::new(crate::values::ValueStore::new(
                            Arc::new(crate::values::KvValueBackend::new(kv.clone(), cipher)),
                        )));
                    }
                }
                // The vault-sync digest and the environment hash are keyed with a
                // secret that every process of this manager must share and that
                // survives a restart, so it lives in the same store. An embedder
                // that keeps the key elsewhere sets it before building.
                if !alien_deployment::secrets_digest_key_is_set() {
                    let digest_key = crate::values::load_or_create_digest_key(
                        kv.as_ref(),
                        values_key.as_deref(),
                    )
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to load the secrets digest key".to_string(),
                    })?;
                    alien_deployment::set_secrets_digest_key_if_unset(digest_key);
                }
                kv
            } else {
                if toml_config.commands.values_key.is_some() {
                    return Err(AlienError::new(ErrorData::ServerInitFailed {
                        reason: "commands.values-key protects values kept in commands.kv; \
                                 set commands.kv as well"
                            .to_string(),
                    }));
                }
                // Only the manager opens this store, so it doesn't need
                // cross-process coordination, and it works when the state
                // directory is a network volume (EFS, NFS).
                let kv_path = state_dir.join("commands_kv");
                Arc::new(LocalKv::single_process(kv_path).await.context(
                    ErrorData::ServerInitFailed {
                        reason: "Failed to create local KV store".to_string(),
                    },
                )?)
            };

            // -- Commands storage: from TOML config or local filesystem --
            let command_storage: Arc<dyn alien_bindings::traits::Storage> =
                if let Some(ref storage_binding) = toml_config.commands.storage {
                    let mut bindings = HashMap::new();
                    bindings.insert(
                        "storage".to_string(),
                        serde_json::to_value(storage_binding)
                            .into_alien_error()
                            .context(ErrorData::ServerInitFailed {
                                reason: "Failed to serialize storage binding".to_string(),
                            })?,
                    );
                    let platform = storage_binding_platform(storage_binding);
                    let config = alien_core::ClientConfig::from_std_env(platform)
                        .await
                        .context(ErrorData::ServerInitFailed {
                            reason: format!(
                                "Failed to load {} credentials for commands storage",
                                platform
                            ),
                        })?;
                    let provider = BindingsProvider::new(config, bindings).context(
                        ErrorData::ServerInitFailed {
                            reason: "Failed to create storage bindings provider".to_string(),
                        },
                    )?;
                    provider
                        .load_storage("storage")
                        .await
                        .context(ErrorData::ServerInitFailed {
                            reason: "Failed to load storage binding".to_string(),
                        })?
                } else {
                    let storage_path = state_dir.join("commands_storage");
                    Arc::new(
                        LocalStorage::new(
                            storage_path
                                .to_str()
                                .unwrap_or("commands_storage")
                                .to_string(),
                        )
                        .into_alien_error()
                        .context(ErrorData::ServerInitFailed {
                            reason: "Failed to create local command storage".to_string(),
                        })?,
                    )
                };

            let command_registry: Arc<dyn alien_commands::server::CommandRegistry> =
                Arc::new(crate::stores::sqlite::SqliteCommandRegistry::new(
                    db.clone(),
                    self.deployment_store.clone().unwrap(),
                    self.release_store.clone().unwrap(),
                ));

            let command_dispatcher: Arc<dyn alien_commands::server::CommandDispatcher> = Arc::new(
                crate::commands::DefaultCommandDispatcher::new(
                    self.deployment_store.clone().unwrap(),
                    self.credential_resolver.clone().unwrap(),
                )
                .context(ErrorData::ServerInitFailed {
                    reason: "Failed to create bounded command dispatcher".to_string(),
                })?,
            );

            // -- Primary bindings provider (embedded local registry) --
            // Always start the embedded local registry. It serves as the fallback
            // for local platform deployments and pull-mode image delivery.
            // Cloud registries (ECR/GAR/ACR) are in target_bindings for their
            // respective platforms — the routing table picks the right one.
            let bindings_provider = if self.bindings_provider_override.is_some() {
                self.bindings_provider_override.take()
            } else {
                let local_provider = alien_local::LocalBindingsProvider::new(&state_dir).context(
                    ErrorData::ServerInitFailed {
                        reason: "Failed to create local bindings provider".to_string(),
                    },
                )?;
                let registry_url = local_provider
                    .artifact_registry_manager()
                    .start_registry("artifact-registry")
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to start embedded artifact registry".to_string(),
                    })?;

                // Create the default "artifacts" repository so pushes work immediately.
                let ar = local_provider
                    .load_artifact_registry("artifact-registry")
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to load embedded artifact registry".to_string(),
                    })?;
                // Pre-create a default repository so pushes work immediately.
                // The container-registry crate expects two-level names (repo/image).
                let _ = ar.create_repository("artifacts/default").await;
                info!(registry_url = %registry_url, "Embedded local artifact registry started");
                Some(local_provider as Arc<dyn BindingsProviderApi>)
            };

            // Build registry routing table from configured providers.
            let mut routes = Vec::new();
            let mut sandbox_prefixes = Vec::new();
            let mut legacy_prefixes = Vec::new();

            // Add target platform registries (ECR/GAR/ACR).
            for (platform, provider) in &target_bindings {
                for binding_name in ["artifacts", "artifact-registry"] {
                    if let Ok(ar) = provider.load_artifact_registry(binding_name).await {
                        let prefix = ar.upstream_repository_prefix();
                        info!(
                            platform = %platform,
                            binding_name = %binding_name,
                            prefix = %prefix,
                            "Registered artifact registry route"
                        );
                        if let Some(sandbox_prefix) = ar.sandbox_repository_prefix() {
                            sandbox_prefixes.push(sandbox_prefix.clone());
                            routes.push(crate::routes::registry_proxy::RegistryRoute {
                                prefix: sandbox_prefix,
                                platform: *platform,
                                provider: provider.clone(),
                                binding_name: binding_name.to_string(),
                            });
                        }
                        routes.push(crate::routes::registry_proxy::RegistryRoute {
                            prefix,
                            platform: *platform,
                            provider: provider.clone(),
                            binding_name: binding_name.to_string(),
                        });
                        for legacy in ar.legacy_sandbox_repository_prefixes() {
                            sandbox_prefixes.push(legacy.clone());
                            push_legacy_route(
                                &mut routes,
                                &mut legacy_prefixes,
                                legacy,
                                *platform,
                                provider,
                                binding_name,
                            );
                        }
                        for legacy in ar.legacy_repository_prefixes() {
                            push_legacy_route(
                                &mut routes,
                                &mut legacy_prefixes,
                                legacy,
                                *platform,
                                provider,
                                binding_name,
                            );
                        }
                        break;
                    }
                }
            }

            // Primary registry: stores images for pull-delivered platforms
            // (Kubernetes, Machines, Local). `[artifact-registry.default]`
            // selects a cloud registry for it; otherwise the embedded registry
            // started above is used.
            let default_registry = match &toml_config.artifact_registry.default {
                None | Some(alien_core::ArtifactRegistryBinding::Local(_)) => None,
                Some(binding) => Some(default_registry_provider(binding).await?),
            };
            if let Some(default_provider) = default_registry {
                let ar = default_provider
                    .load_artifact_registry("artifacts")
                    .await
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to load [artifact-registry.default] registry".to_string(),
                    })?;
                let prefix = ar.upstream_repository_prefix();
                info!(prefix = %prefix, "Registered default artifact registry route");
                for legacy in ar.legacy_repository_prefixes() {
                    push_legacy_route(
                        &mut routes,
                        &mut legacy_prefixes,
                        legacy,
                        Platform::Local,
                        &default_provider,
                        "artifacts",
                    );
                }
                routes.push(crate::routes::registry_proxy::RegistryRoute {
                    prefix,
                    platform: Platform::Local,
                    provider: default_provider,
                    binding_name: "artifacts".to_string(),
                });
            } else if let Some(ref primary) = bindings_provider {
                if let Ok(ar) = primary.load_artifact_registry("artifact-registry").await {
                    let prefix = ar.upstream_repository_prefix();
                    info!(prefix = %prefix, "Registered local artifact registry route (fallback)");
                    routes.push(crate::routes::registry_proxy::RegistryRoute {
                        prefix,
                        platform: Platform::Local,
                        provider: primary.clone(),
                        binding_name: "artifact-registry".to_string(),
                    });
                }
            }

            let routing_table = Arc::new(
                crate::routes::registry_proxy::RegistryRoutingTable::with_legacy_routes(
                    routes,
                    sandbox_prefixes,
                    legacy_prefixes,
                )
                .map_err(|e| {
                    AlienError::new(ErrorData::ServerInitFailed {
                        reason: format!("Artifact registry configuration error: {}", e),
                    })
                })?,
            );

            self.server_bindings = Some(ServerBindings {
                local_queues: Arc::new(alien_local::LocalQueueService::default()),
                kv,
                command_storage,
                command_dispatcher,
                command_registry,
                artifact_registry: None,
                bindings_provider,
                target_bindings_providers: target_bindings,
                registry_routing_table: routing_table,
            });
        }

        // --- Identity exchange: cloud proofs and enrolled operator keys ---
        if self.runtime_credentials.is_none() && self.runtime_identity_verifier.is_none() {
            let key = crate::bootstrap::runtime_capability_key(&state_dir_for_db)?;
            self.runtime_credentials = Some(Arc::new(
                crate::auth::runtime_capability::RuntimeCredentials::new(
                    self.config.base_url(),
                    key,
                )?,
            ));
            self.runtime_identity_verifier = Some(Arc::new(
                crate::auth::standalone_identity::StandaloneRuntimeIdentity::new(
                    Arc::new(crate::stores::sqlite::SqliteRuntimeIdentityStore::new(
                        db.clone(),
                    )),
                    self.deployment_store.clone().unwrap(),
                    self.credential_resolver.clone().unwrap(),
                )
                .context(ErrorData::ServerInitFailed {
                    reason: "Failed to initialize identity exchange".to_string(),
                })?
                .with_token_store(self.token_store.clone().expect("token store set above")),
            ));
        }

        // A manager with no cloud key-value store keeps the digest key next to its
        // state, in a file that appears complete or not at all.
        if !alien_deployment::secrets_digest_key_is_set() {
            let digest_key =
                load_or_create_secrets_digest_key(&state_dir_for_db.join("secrets-digest.key"))
                    .context(ErrorData::ServerInitFailed {
                        reason: "Failed to load the secrets digest key".to_string(),
                    })?;
            alien_deployment::set_secrets_digest_key_if_unset(digest_key);
        }

        // Without a cloud key-value binding, values stay in the encrypted
        // database; the local key-value file is not encrypted.
        if self.value_store.is_none() {
            let store = crate::values::ValueStore::new(Arc::new(
                crate::stores::sqlite::SqliteValueBackend::new(db.clone()),
            ));
            self.value_store = Some(Arc::new(if self.ephemeral_state_dir {
                store.refusing_writes()
            } else {
                store
            }));
        }

        Ok(self)
    }

    /// Build the `AlienManager` from explicitly-provided providers.
    ///
    /// All required providers must be set (either directly via builder methods
    /// or via a convenience method like `with_standalone_defaults()`). Missing
    /// providers produce a clear error.
    pub async fn build(self) -> crate::error::Result<AlienManager> {
        macro_rules! require_provider {
            ($field:expr, $name:literal) => {
                $field.ok_or_else(|| {
                    AlienError::new(ErrorData::ServerInitFailed {
                        reason: format!(
                            "{} must be provided (set it explicitly or call with_standalone_defaults())",
                            $name
                        ),
                    })
                })?
            };
        }

        let deployment_store = require_provider!(self.deployment_store, "deployment_store");
        let release_store = require_provider!(self.release_store, "release_store");
        let token_store = require_provider!(self.token_store, "token_store");
        let credential_resolver =
            require_provider!(self.credential_resolver, "credential_resolver");
        let telemetry_backend = require_provider!(self.telemetry_backend, "telemetry_backend");
        let auth_validator = require_provider!(self.auth_validator, "auth_validator");
        // Before it enrolls, an operator pulls its own image with its code.
        let charts = match (self.charts, &self.runtime_identity_verifier) {
            (Some(charts), Some(verifier)) => {
                let mut charts = (*charts).clone();
                charts.enrollment_codes = Some(verifier.clone());
                Some(Arc::new(charts))
            }
            (charts, _) => charts,
        };
        let runtime_identity = self.runtime_identity_verifier.clone();
        let extra_routes = if let Some(verifier) = self.runtime_identity_verifier {
            let credentials = self.runtime_credentials.clone().ok_or_else(|| {
                ErrorData::bad_request("Identity exchange requires runtime credentials")
            })?;
            let routes = crate::auth::identity_exchange::router(credentials, verifier);
            Some(match self.extra_routes {
                Some(existing) => existing.merge(routes),
                None => routes,
            })
        } else {
            self.extra_routes
        };
        let runtime_credentials = self.runtime_credentials.clone();
        let auth_validator: Arc<dyn AuthValidator> = match self.runtime_credentials {
            Some(credentials) => {
                Arc::new(crate::auth::runtime_capability::RuntimeAuthValidator::new(
                    credentials,
                    auth_validator,
                ))
            }
            None => auth_validator,
        };
        let authz: Arc<dyn Authz> = self
            .authz
            .unwrap_or_else(|| Arc::new(crate::providers::OssAuthz));
        let project_store: Arc<dyn ProjectStore> = self
            .project_store
            .unwrap_or_else(|| Arc::new(crate::providers::SingleWorkspaceProjects));
        let server_bindings = Arc::new(require_provider!(self.server_bindings, "server_bindings"));
        let log_buffer = self
            .log_buffer
            .unwrap_or_else(|| Arc::new(crate::dev::LogBuffer::new()));

        let extension_bundles = self
            .extension_bundle_store
            .or_else(|| {
                self.config.state_dir.as_ref().map(|dir| {
                    Arc::new(crate::providers::StateDirExtensionBundles::new(dir))
                        as Arc<dyn crate::traits::ExtensionBundleStore>
                })
            })
            .map(|store| {
                let bundles = crate::extension_bundles::ExtensionBundles::new(store);
                Arc::new(match self.local_extension_controllers {
                    Some(local) => bundles.with_local_controllers(local),
                    None => bundles,
                })
            });
        let config = Arc::new(self.config);
        let value_access = self.value_store.as_ref().map(|_| {
            self.value_access.clone().unwrap_or_else(|| {
                Arc::new(crate::values::StandaloneValueAccess::new(
                    auth_validator.clone(),
                    authz.clone(),
                    deployment_store.clone(),
                )) as Arc<dyn crate::values::ValueAccessAuthorizer>
            })
        });

        finalize(
            config,
            deployment_store,
            release_store,
            project_store,
            token_store,
            auth_validator,
            authz,
            telemetry_backend,
            credential_resolver,
            server_bindings,
            log_buffer,
            crate::routes::RouterOptions {
                include_initialize: !self.skip_initialize,
                include_install: !self.skip_install,
            },
            extra_routes,
            self.platform_routes,
            self.dev_status_tx,
            self.host_importers,
            charts,
            runtime_identity,
            self.release_channels,
            self.signing,
            self.bundle_signing_key,
            self.bundle_sources,
            extension_bundles,
            self.value_store,
            value_access,
        )
        .await
        .map(|mut manager| {
            manager.runtime_credentials = runtime_credentials;
            manager
        })
    }
}

// ---------------------------------------------------------------------------
// Binding → Platform helpers
// ---------------------------------------------------------------------------

/// The credential resolver for `impersonation`: cross-account impersonation when it has sections
/// and their target bindings exist, else the manager's own environment credentials.
///
/// An incomplete Azure management identity doesn't stop the manager: AWS, GCP and Kubernetes
/// deployments never use it, and each Azure render fails with the missing variables named.
fn credential_resolver_from_config(
    impersonation: &crate::standalone_config::ImpersonationSection,
    target_bindings: &HashMap<Platform, Arc<dyn BindingsProviderApi>>,
    environment: HashMap<String, String>,
) -> Arc<dyn CredentialResolver> {
    let management_binding_platforms: HashSet<Platform> = [
        (Platform::Aws, impersonation.aws.is_some()),
        (Platform::Gcp, impersonation.gcp.is_some()),
        (Platform::Azure, impersonation.azure.is_some()),
    ]
    .into_iter()
    .filter_map(|(platform, configured)| configured.then_some(platform))
    .collect();

    let primary_provider = target_bindings.values().next().cloned();
    let Some(primary_provider) =
        primary_provider.filter(|_| !management_binding_platforms.is_empty())
    else {
        info!("Single-account mode: using EnvironmentCredentialResolver");
        return Arc::new(
            crate::providers::environment_credentials::EnvironmentCredentialResolver::new(),
        );
    };

    if let Some(gap) = azure_management_gap(impersonation, &environment) {
        warn!(
            "Azure management is not fully configured; Azure deployments fail to render until it is: {}",
            gap.message
        );
    }

    info!("Cross-account mode: using ImpersonationCredentialResolver");
    Arc::new(
        crate::providers::impersonation_credentials::ImpersonationCredentialResolver::new(
            primary_provider,
            target_bindings.clone(),
            management_binding_platforms,
        )
        .with_environment(environment),
    )
}

/// Why the Azure management identity [impersonation.azure] asks for can't be derived from
/// `environment`, if it can't.
fn azure_management_gap(
    impersonation: &crate::standalone_config::ImpersonationSection,
    environment: &HashMap<String, String>,
) -> Option<AlienError> {
    impersonation.azure.as_ref()?;
    crate::providers::impersonation_credentials::azure_management_config_from_env(environment).err()
}

/// Loads the key that protects values kept in a cloud key-value store, with
/// the credentials of the process's own environment.
pub async fn load_values_key(
    binding: &alien_core::bindings::KeyBinding,
) -> crate::error::Result<Arc<dyn alien_bindings::traits::Key>> {
    use alien_bindings::{BindingsProvider, BindingsProviderApi};
    use alien_client_config::ClientConfigExt;
    use alien_core::bindings::KeyBinding;
    use alien_error::{Context, IntoAlienError};
    let platform = match binding {
        KeyBinding::AwsKms(_) => alien_core::Platform::Aws,
        KeyBinding::GcpCloudKms(_) => alien_core::Platform::Gcp,
        KeyBinding::AzureKeyVault(_) => alien_core::Platform::Azure,
    };
    let config = alien_core::ClientConfig::from_std_env(platform)
        .await
        .context(ErrorData::ServerInitFailed {
            reason: format!("Failed to load {platform} credentials for the values key"),
        })?;
    let bindings = HashMap::from([(
        "values-key".to_string(),
        serde_json::to_value(binding)
            .into_alien_error()
            .context(ErrorData::ServerInitFailed {
                reason: "Failed to serialize the values key binding".to_string(),
            })?,
    )]);
    BindingsProvider::new(config, bindings)
        .context(ErrorData::ServerInitFailed {
            reason: "Failed to create the values key provider".to_string(),
        })?
        .load_key("values-key")
        .await
        .context(ErrorData::ServerInitFailed {
            reason: "Failed to load the values key".to_string(),
        })
}

/// Determine which cloud platform a KV binding targets.
fn kv_binding_platform(binding: &alien_core::bindings::KvBinding) -> alien_core::Platform {
    use alien_core::bindings::KvBinding;
    match binding {
        KvBinding::Dynamodb(_) => alien_core::Platform::Aws,
        KvBinding::Firestore(_) => alien_core::Platform::Gcp,
        KvBinding::TableStorage(_) => alien_core::Platform::Azure,
        KvBinding::Redis(_) | KvBinding::Local(_) => alien_core::Platform::Local,
    }
}

/// Determine which cloud platform a storage binding targets.
fn storage_binding_platform(
    binding: &alien_core::bindings::StorageBinding,
) -> alien_core::Platform {
    use alien_core::bindings::StorageBinding;
    match binding {
        StorageBinding::S3(_) => alien_core::Platform::Aws,
        StorageBinding::Gcs(_) => alien_core::Platform::Gcp,
        StorageBinding::Blob(_) => alien_core::Platform::Azure,
        StorageBinding::Local(_) => alien_core::Platform::Local,
    }
}

/// Registers a read-only route for a prefix the registry used before its current one.
#[cfg(feature = "sqlite")]
fn push_legacy_route(
    routes: &mut Vec<crate::routes::registry_proxy::RegistryRoute>,
    legacy_prefixes: &mut Vec<String>,
    prefix: String,
    platform: alien_core::Platform,
    provider: &Arc<dyn alien_bindings::BindingsProviderApi>,
    binding_name: &str,
) {
    info!(platform = %platform, prefix = %prefix, "Registered legacy artifact registry route");
    legacy_prefixes.push(prefix.clone());
    routes.push(crate::routes::registry_proxy::RegistryRoute {
        prefix,
        platform,
        provider: provider.clone(),
        binding_name: binding_name.to_string(),
    });
}

/// Build the bindings provider for a cloud `[artifact-registry.default]`
/// registry, with credentials from the manager's environment.
#[cfg(feature = "sqlite")]
async fn default_registry_provider(
    binding: &alien_core::ArtifactRegistryBinding,
) -> crate::error::Result<std::sync::Arc<dyn alien_bindings::BindingsProviderApi>> {
    use alien_client_config::ClientConfigExt;
    use alien_core::{ArtifactRegistryBinding, Platform};
    use alien_error::{Context, IntoAlienError};

    let platform = match binding {
        ArtifactRegistryBinding::Ecr(_) => Platform::Aws,
        ArtifactRegistryBinding::Gar(_) => Platform::Gcp,
        ArtifactRegistryBinding::Acr(_) => Platform::Azure,
        ArtifactRegistryBinding::Local(_) => Platform::Local,
    };
    let binding_json =
        serde_json::to_value(binding)
            .into_alien_error()
            .context(ErrorData::ServerInitFailed {
                reason: "Failed to serialize [artifact-registry.default] binding".to_string(),
            })?;
    let config = alien_core::ClientConfig::from_std_env(platform)
        .await
        .context(ErrorData::ServerInitFailed {
            reason: format!(
                "[artifact-registry.default] uses a {platform} registry but {platform} credentials are not available"
            ),
        })?;
    let provider = alien_bindings::BindingsProvider::new(
        config,
        std::collections::HashMap::from([("artifacts".to_string(), binding_json)]),
    )
    .context(ErrorData::ServerInitFailed {
        reason: "Failed to create [artifact-registry.default] bindings provider".to_string(),
    })?;
    Ok(std::sync::Arc::new(provider))
}

// ---------------------------------------------------------------------------
// Finalization: shared assembly logic
// ---------------------------------------------------------------------------

/// Assembles an `AlienManager` from resolved providers.
async fn finalize(
    config: Arc<ManagerConfig>,
    deployment_store: Arc<dyn DeploymentStore>,
    release_store: Arc<dyn ReleaseStore>,
    project_store: Arc<dyn ProjectStore>,
    token_store: Arc<dyn TokenStore>,
    auth_validator: Arc<dyn AuthValidator>,
    authz: Arc<dyn Authz>,
    telemetry_backend: Arc<dyn TelemetryBackend>,
    credential_resolver: Arc<dyn CredentialResolver>,
    server_bindings: Arc<ServerBindings>,
    log_buffer: Arc<crate::dev::LogBuffer>,
    router_options: crate::routes::RouterOptions,
    extra_routes: Option<axum::Router<crate::routes::AppState>>,
    platform_routes: Option<axum::Router<crate::routes::AppState>>,
    dev_status_tx: Option<tokio::sync::watch::Sender<()>>,
    host_importers: fn(&mut alien_infra::ImporterRegistry),
    charts: Option<Arc<crate::routes::charts::ChartSettings>>,
    runtime_identity: Option<Arc<dyn crate::auth::identity_exchange::RuntimeIdentityVerifier>>,
    release_channels: Option<Arc<dyn crate::traits::ReleaseChannelStore>>,
    signing: Option<Arc<dyn crate::traits::SigningStore>>,
    bundle_signing_key: Option<Arc<alien_core::bundle_signature::BundleSigner>>,
    bundle_sources: Option<Arc<dyn crate::traits::BundleSourceResolver>>,
    extension_bundles: Option<Arc<crate::extension_bundles::ExtensionBundles>>,
    values: Option<Arc<crate::values::ValueStore>>,
    value_access: Option<Arc<dyn crate::values::ValueAccessAuthorizer>>,
) -> crate::error::Result<AlienManager> {
    use alien_commands::server::CommandServer;

    // --- CommandServer ---
    let command_server: Arc<CommandServer> = Arc::new(CommandServer::new(
        server_bindings.kv.clone(),
        server_bindings.command_storage.clone(),
        server_bindings.command_dispatcher.clone(),
        server_bindings.command_registry.clone(),
        config.commands_base_url(),
        config.response_signing_key.clone(),
    ));

    // --- AppState ---
    let app_state = crate::routes::AppState {
        deployment_store: deployment_store.clone(),
        release_store: release_store.clone(),
        project_store,
        token_store: token_store.clone(),
        auth_validator: auth_validator.clone(),
        authz: authz.clone(),
        telemetry_backend: telemetry_backend.clone(),
        credential_resolver: credential_resolver.clone(),
        command_server: command_server.clone(),
        config: config.clone(),
        bindings_provider: server_bindings.bindings_provider.clone(),
        target_bindings_providers: server_bindings.target_bindings_providers.clone(),
        kv: server_bindings.kv.clone(),
        http_client: reqwest::Client::new(),
        credential_cache: Arc::new(crate::routes::registry_proxy::CredentialCache::new()),
        pull_validation_cache: Arc::new(crate::routes::registry_proxy::PullValidationCache::new()),
        registry_routing_table: server_bindings.registry_routing_table.clone(),
        host_registrations: alien_infra::HostRegistrations {
            importers: host_importers,
            ..alien_infra::HostRegistrations::NONE
        },
        charts,
        runtime_identity,
        release_channels: release_channels.clone(),
        signing: signing.clone(),
        bundle_signing_key,
        bundle_sources,
        extension_bundles: extension_bundles.clone(),
        log_buffer: log_buffer.clone(),
        values: values.clone(),
        value_access,
        verify_limiter: Arc::new(crate::values::VerifyLimiter::default()),
    };

    // --- Router ---
    let mut router = crate::routes::create_router_inner(app_state.clone(), router_options);
    // Only a manager that reconciles Local deployments ever registers a queue owner. Elsewhere
    // the routes stay unmounted so they answer 404, not a retryable "owner not ready".
    if config.hosts_local_deployments() {
        router = router.merge(server_bindings.local_queues.clone().router());
    }
    let mut router = router.layer(crate::routes::cors_layer(&config));
    if let Some(platform) = platform_routes {
        router = router.merge(platform.with_state(app_state.clone()));
    }
    if let Some(extra) = extra_routes {
        router = router.merge(
            extra
                .with_state(app_state)
                .layer(crate::routes::cors_layer(&config)),
        );
    }

    info!(
        port = config.port,
        enable_local_log_ingest = config.enable_local_log_ingest(),
        "AlienManager built"
    );

    Ok(AlienManager {
        runtime_credentials: None,
        config,
        router,
        deployment_store,
        release_store,
        credential_resolver,
        server_bindings,
        dev_status_tx,
        log_buffer,
        token_store,
        command_server,
        extension_bundles,
        signing,
        values,
        release_channels,
    })
}

// ---------------------------------------------------------------------------
// Standalone provider bootstrapping helpers
// ---------------------------------------------------------------------------

pub async fn build_standalone_providers(
    primary_platform: alien_core::Platform,
    env: &std::collections::HashMap<String, String>,
) -> crate::error::Result<(
    std::sync::Arc<dyn alien_bindings::BindingsProviderApi>,
    std::collections::HashMap<
        alien_core::Platform,
        std::sync::Arc<dyn alien_bindings::BindingsProviderApi>,
    >,
)> {
    use alien_bindings::{BindingsProvider, BindingsProviderApi};
    use alien_client_config::ClientConfigExt;
    use alien_core::Platform;
    use alien_error::Context;
    use std::collections::HashMap;
    use tracing::warn;

    let primary_config = alien_core::ClientConfig::from_std_env(primary_platform)
        .await
        .context(ErrorData::ServerInitFailed {
            reason: format!(
                "Failed to load {} credentials for primary platform",
                primary_platform
            ),
        })?;

    let primary_bindings = parse_standard_bindings(env);
    info!(
        primary_platform = %primary_platform,
        bindings = ?primary_bindings.keys().collect::<Vec<_>>(),
        "Primary provider configured"
    );

    let primary_provider = Arc::new(
        BindingsProvider::new(primary_config, primary_bindings).context(
            ErrorData::ServerInitFailed {
                reason: "Failed to create primary bindings provider".to_string(),
            },
        )?,
    );

    let cloud_platforms = [Platform::Aws, Platform::Gcp, Platform::Azure];
    let mut target_providers: HashMap<Platform, Arc<dyn BindingsProviderApi>> = HashMap::new();

    for platform in &cloud_platforms {
        let target_bindings = parse_target_bindings(env, *platform);
        if target_bindings.is_empty() {
            continue;
        }

        let target_config = match alien_core::ClientConfig::from_std_env(*platform).await {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    platform = %platform,
                    error = %e,
                    "Target bindings found for {} but credentials not available, skipping",
                    platform
                );
                continue;
            }
        };

        info!(
            platform = %platform,
            bindings = ?target_bindings.keys().collect::<Vec<_>>(),
            "Target provider configured"
        );

        let provider = Arc::new(
            BindingsProvider::new(target_config, target_bindings).context(
                ErrorData::ServerInitFailed {
                    reason: format!("Failed to create {} target provider", platform),
                },
            )?,
        );
        target_providers.insert(*platform, provider as Arc<dyn BindingsProviderApi>);
    }

    if target_providers.is_empty() {
        warn!("No target providers configured — SA impersonation and AR will use primary provider");
    } else {
        info!(
            targets = ?target_providers.keys().collect::<Vec<_>>(),
            "Target providers ready"
        );
    }

    Ok((
        primary_provider as Arc<dyn BindingsProviderApi>,
        target_providers,
    ))
}

pub fn parse_standard_bindings(
    env: &std::collections::HashMap<String, String>,
) -> std::collections::HashMap<String, serde_json::Value> {
    let platform_prefixes = ["ALIEN_AWS_", "ALIEN_GCP_", "ALIEN_AZURE_"];
    let mut bindings = std::collections::HashMap::new();

    for (key, value) in env {
        if !key.starts_with("ALIEN_") || !key.ends_with("_BINDING") {
            continue;
        }
        if platform_prefixes.iter().any(|p| key.starts_with(p)) {
            continue;
        }
        let binding_name = key
            .strip_prefix("ALIEN_")
            .unwrap()
            .strip_suffix("_BINDING")
            .unwrap()
            .to_lowercase()
            .replace('_', "-");

        match serde_json::from_str(value) {
            Ok(parsed) => {
                bindings.insert(binding_name, parsed);
            }
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "Failed to parse binding JSON, skipping");
            }
        }
    }

    bindings
}

pub fn parse_target_bindings(
    env: &std::collections::HashMap<String, String>,
    platform: alien_core::Platform,
) -> std::collections::HashMap<String, serde_json::Value> {
    let prefix = format!("ALIEN_{}_", platform.as_str().to_uppercase());
    let mut bindings = std::collections::HashMap::new();

    for (key, value) in env {
        if !key.starts_with(&prefix) || !key.ends_with("_BINDING") {
            continue;
        }
        let binding_name = key
            .strip_prefix(&prefix)
            .unwrap()
            .strip_suffix("_BINDING")
            .unwrap()
            .to_lowercase()
            .replace('_', "-");

        match serde_json::from_str(value) {
            Ok(parsed) => {
                bindings.insert(binding_name, parsed);
            }
            Err(e) => {
                tracing::warn!(key = %key, error = %e, "Failed to parse target binding JSON, skipping");
            }
        }
    }

    bindings
}

#[cfg(test)]
mod tests {
    use alien_bindings::BindingsProvider;
    use alien_core::{
        AwsClientConfig, AwsCredentials, AzureClientConfig, AzureCredentials, ClientConfig,
        ManagementConfig,
    };

    use super::*;
    use crate::standalone_config::ManagerTomlConfig;

    const AZURE_MANAGEMENT: &str = r#"
[impersonation.azure]
service = "azuremanagedidentity"
clientId = "00000000-0000-0000-0000-000000000001"
resourceId = "/subscriptions/s/resourceGroups/g/providers/Microsoft.ManagedIdentity/userAssignedIdentities/management"
principalId = "00000000-0000-0000-0000-000000000002"
"#;

    const AWS_MANAGEMENT: &str = r#"
[impersonation.aws]
service = "awsiam"
roleName = "management"
roleArn = "arn:aws:iam::123456789012:role/management"
"#;

    fn complete_azure_environment() -> HashMap<String, String> {
        HashMap::from([
            ("AZURE_TENANT_ID".to_string(), "managing-tenant".to_string()),
            (
                "AZURE_MANAGEMENT_OIDC_ISSUER".to_string(),
                "https://issuer.example.com".to_string(),
            ),
            (
                "AZURE_MANAGEMENT_OIDC_SUBJECT".to_string(),
                "system:serviceaccount:manager:manager".to_string(),
            ),
        ])
    }

    /// Starts the manager's credential resolution from `toml` the way `with_standalone_defaults`
    /// does: one target bindings provider per cloud, holding its impersonation bindings. AWS
    /// always has a provider, as an artifact registry would give it one.
    fn resolver_for(
        toml: &str,
        environment: HashMap<String, String>,
    ) -> Arc<dyn CredentialResolver> {
        let config: ManagerTomlConfig = toml::from_str(toml).expect("config should parse");
        let client_configs = [
            (
                Platform::Aws,
                ClientConfig::Aws(Box::new(AwsClientConfig {
                    account_id: "123456789012".to_string(),
                    region: "us-east-2".to_string(),
                    credentials: AwsCredentials::AccessKeys {
                        access_key_id: "key".to_string(),
                        secret_access_key: "secret".to_string(),
                        session_token: None,
                    },
                    service_overrides: None,
                })),
            ),
            (
                Platform::Azure,
                ClientConfig::Azure(Box::new(AzureClientConfig {
                    subscription_id: "subscription".to_string(),
                    tenant_id: "managing-tenant".to_string(),
                    region: None,
                    credentials: AzureCredentials::AccessToken {
                        token: "token".to_string(),
                    },
                    service_overrides: None,
                })),
            ),
        ];
        let target_bindings = client_configs
            .into_iter()
            .filter_map(|(platform, client_config)| {
                let bindings: HashMap<String, serde_json::Value> = config
                    .impersonation
                    .target_bindings(platform)
                    .into_iter()
                    .map(|(name, binding)| {
                        (name.to_string(), serde_json::to_value(binding).unwrap())
                    })
                    .collect();
                if bindings.is_empty() && platform != Platform::Aws {
                    return None;
                }
                let provider = BindingsProvider::new(client_config, bindings)
                    .expect("target bindings provider should be valid");
                Some((platform, Arc::new(provider) as Arc<dyn BindingsProviderApi>))
            })
            .collect();
        credential_resolver_from_config(&config.impersonation, &target_bindings, environment)
    }

    /// A self-hosted manager without [impersonation] keeps rendering every cloud without a
    /// management identity, whatever its Azure variables are.
    #[tokio::test]
    async fn manager_without_impersonation_renders_without_management_identity() {
        let resolver = resolver_for("", HashMap::new());
        for platform in [Platform::Aws, Platform::Gcp, Platform::Azure] {
            assert!(
                resolver
                    .resolve_management_config(platform)
                    .await
                    .expect("no management identity is not an error")
                    .is_none(),
                "{platform}"
            );
        }
        assert!(azure_management_gap(
            &crate::standalone_config::ImpersonationSection::default(),
            &HashMap::new()
        )
        .is_none());
    }

    /// [impersonation.aws] alone renders AWS with its management role and never looks at the
    /// Azure variables.
    #[tokio::test]
    async fn aws_only_impersonation_renders_aws_identity() {
        let config: ManagerTomlConfig = toml::from_str(AWS_MANAGEMENT).unwrap();
        assert!(azure_management_gap(&config.impersonation, &HashMap::new()).is_none());

        let resolver = resolver_for(AWS_MANAGEMENT, HashMap::new());
        let Some(ManagementConfig::Aws(aws)) = resolver
            .resolve_management_config(Platform::Aws)
            .await
            .expect("AWS management identity")
        else {
            panic!("expected an AWS management identity");
        };
        assert_eq!(
            aws.managing_role_arn,
            "arn:aws:iam::123456789012:role/management"
        );
    }

    /// Missing Azure variables don't stop the manager or touch AWS: only the Azure render fails,
    /// naming what is missing.
    #[tokio::test]
    async fn partial_azure_management_fails_only_azure_renders() {
        let toml = format!("{AWS_MANAGEMENT}{AZURE_MANAGEMENT}");
        let mut environment = complete_azure_environment();
        environment.remove("AZURE_MANAGEMENT_OIDC_ISSUER");

        let config: ManagerTomlConfig = toml::from_str(&toml).unwrap();
        let gap = azure_management_gap(&config.impersonation, &environment)
            .expect("the startup warning should name the gap");
        assert!(
            gap.message
                .starts_with("[impersonation.azure] needs AZURE_MANAGEMENT_OIDC_ISSUER in the manager's environment:"),
            "{}",
            gap.message
        );

        let resolver = resolver_for(&toml, environment);
        assert!(matches!(
            resolver.resolve_management_config(Platform::Aws).await,
            Ok(Some(ManagementConfig::Aws(_)))
        ));
        let error = resolver
            .resolve_management_config(Platform::Azure)
            .await
            .expect_err("the Azure render must fail instead of dropping the identity");
        assert_eq!(error.message, gap.message);
    }

    /// With every Azure variable set, Azure renders carry the identity setups trust.
    #[tokio::test]
    async fn complete_azure_management_renders_azure_identity() {
        let config: ManagerTomlConfig = toml::from_str(AZURE_MANAGEMENT).unwrap();
        assert!(
            azure_management_gap(&config.impersonation, &complete_azure_environment()).is_none()
        );

        let resolver = resolver_for(AZURE_MANAGEMENT, complete_azure_environment());
        let Some(ManagementConfig::Azure(azure)) = resolver
            .resolve_management_config(Platform::Azure)
            .await
            .expect("Azure management identity")
        else {
            panic!("expected an Azure management identity");
        };
        assert_eq!(azure.managing_tenant_id, "managing-tenant");
        assert_eq!(azure.oidc_issuer, "https://issuer.example.com");
        assert_eq!(azure.oidc_subject, "system:serviceaccount:manager:manager");
    }
}

/// Reads the manager's 32-byte secrets digest key, creating it (mode 0600) on
/// first start. The file appears complete or not at all, and when several
/// processes start together the first one's key wins.
fn load_or_create_secrets_digest_key(
    path: &std::path::Path,
) -> std::result::Result<[u8; 32], alien_error::AlienError> {
    use alien_error::{Context, IntoAlienError};
    use std::io::Write;

    let read = || -> std::result::Result<Option<[u8; 32]>, alien_error::AlienError> {
        match std::fs::read(path) {
            Ok(bytes) => bytes.try_into().map(Some).map_err(|_| {
                alien_error::AlienError::new(alien_error::GenericError {
                    message: format!("'{}' must hold exactly 32 bytes", path.display()),
                })
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).into_alien_error(),
        }
    };
    if let Some(key) = read()? {
        return Ok(key);
    }

    let mut key = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).into_alien_error()?;
    }
    let temp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options
        .open(&temp)
        .and_then(|mut file| file.write_all(&key).and_then(|()| file.sync_all()));
    let published = written.and_then(|()| {
        alien_deployment::persisted_digest_key::publish_key_file(&temp, path, |from, to| {
            std::fs::hard_link(from, to)
        })
    });
    let _ = std::fs::remove_file(&temp);
    match published {
        Ok(()) => Ok(key),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            read()?.ok_or_else(|| {
                alien_error::AlienError::new(alien_error::GenericError {
                    message: format!("'{}' disappeared while it was created", path.display()),
                })
            })
        }
        Err(error) => Err(error)
            .into_alien_error()
            .context(alien_error::GenericError {
                message: format!(
                    "Could not create the secrets digest key '{}'",
                    path.display()
                ),
            }),
    }
}

#[cfg(test)]
mod secrets_digest_key_tests {
    use super::load_or_create_secrets_digest_key;

    #[test]
    fn processes_starting_together_agree_on_one_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets-digest.key");
        let keys: Vec<[u8; 32]> = (0..16)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || load_or_create_secrets_digest_key(&path).unwrap())
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(keys.iter().all(|key| *key == keys[0]));
        assert_eq!(std::fs::read(&path).unwrap(), keys[0]);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_key_file_of_the_wrong_length_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secrets-digest.key");
        std::fs::write(&path, b"short").unwrap();
        assert!(load_or_create_secrets_digest_key(&path).is_err());
    }
}
