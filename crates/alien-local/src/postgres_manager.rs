//! Local Postgres manager.
//!
//! Runs Postgres as a native process from embedded binaries (via `postgresql_embedded`),
//! exactly like the other local service managers run native processes. State for each
//! database lives under `{state_dir}/postgres/{id}/`; the downloaded server binaries are
//! cached once in `{state_dir}/postgres/_dist` and shared across databases.
//!
//! pgvector is installed into each server at boot from Alien's own release host (see
//! [`install_pgvector`]), so `CREATE EXTENSION vector` works on Local without depending on
//! any third-party precompiled-extension repository.

use crate::{
    docker_network::bindable_docker_bridge_gateway,
    error::{ErrorData, Result},
    postgres_runtime::{native_postgres_runtime, previous_runtime_target},
};
use alien_core::bindings::PostgresBinding;
use alien_error::{AlienError, Context, IntoAlienError};
use async_trait::async_trait;
use postgresql_embedded::{PostgreSQL, Settings, Status, VersionReq, BOOTSTRAP_SUPERUSER};
use postgresql_extensions::repository::portal_corp::repository::PortalCorp;
use postgresql_extensions::repository::{registry, Repository};
use postgresql_extensions::{AvailableExtension, Version};
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{broadcast, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

/// Admin user advertised in the binding. `postgresql_embedded` always names the bootstrap superuser
/// `BOOTSTRAP_SUPERUSER` ("postgres") and ignores `Settings.username`, so the binding must report that
/// exact role — any other name is a role that does not exist, and Postgres reports a missing role as
/// "password authentication failed" under password auth, which looks like (but isn't) a bad password.
const ADMIN_USER: &str = BOOTSTRAP_SUPERUSER;
/// How often the monitor loop checks that each server is still up.
const MONITOR_INTERVAL: Duration = Duration::from_secs(30);

/// pgvector install namespace. Reuses `postgresql_extensions`' "portal-corp" namespace (its
/// precompiled-zip layout matches our artifacts) but overrides the repository via
/// [`register_pgvector_repository`] to fetch from Alien's release host.
const PGVECTOR_NAMESPACE: &str = "portal-corp";
/// Extension name passed to the installer; the published archives are named `pgvector_compiled`.
const PGVECTOR_EXTENSION: &str = "pgvector_compiled";
/// pgvector version shipped on Alien's release host. Pinned so a server always installs a
/// known-good build; bump this in lockstep with the published artifacts.
const PGVECTOR_VERSION: &str = "0.8.1";
/// Environment variable that retargets the pgvector download to a different host (CI, a staging
/// mirror, or a local fixture). Deliberately NOT `postgresql_embedded`'s `POSTGRESQL_RELEASES_URL`
/// (which mirrors the server binaries): sharing that var would retarget pgvector to a layout an
/// internal mirror won't have and 404 every Local create. When unset,
/// [`ALIEN_PGVECTOR_RELEASES_URL_DEFAULT`] is used.
const PGVECTOR_RELEASES_URL_ENV: &str = "ALIEN_PGVECTOR_RELEASES_URL";
/// Default base URL for pgvector archives (Alien's release host). The installer requests
/// `{base}/v{PGVECTOR_VERSION}/{os}-{arch}/pg{major}/{name}.zip` — a static per-(target × PG-major)
/// object, so the path selects the build.
const ALIEN_PGVECTOR_RELEASES_URL_DEFAULT: &str = "https://releases.alien.dev/pgvector";

/// Registers the Alien-hosted pgvector repository exactly once for the whole process. The
/// `postgresql_extensions` registry is a process-global singleton, so registering on every boot
/// would be wasteful. The cached registration outcome (`Ok`, or the error string) keeps the override
/// idempotent across servers and restarts.
static REGISTER_PGVECTOR_REPOSITORY: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// Persisted state for one local Postgres database. Port and password are written once
/// so a restart (crash or CLI relaunch) reattaches to the same DSN.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PostgresMetadata {
    resource_id: String,
    /// Major engine version, e.g. "17".
    version: String,
    port: u16,
    username: String,
    password: String,
    /// Database created for this resource (named after the id).
    database: String,
    data_dir: PathBuf,
    /// Runtime that initialized the cluster; changing libc can invalidate text indexes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime_target: Option<String>,
}

// Hand-written so the persisted password can never reach a `{:?}` log, matching the redacting `Debug`
// on the binding structs that carry the same secret.
impl std::fmt::Debug for PostgresMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresMetadata")
            .field("resource_id", &self.resource_id)
            .field("version", &self.version)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"<redacted>")
            .field("database", &self.database)
            .field("data_dir", &self.data_dir)
            .field("runtime_target", &self.runtime_target)
            .finish()
    }
}

/// Manages local Postgres databases as native processes. Running servers are keyed by
/// resource id; their durable state lives on disk in `metadata.json`.
#[derive(Clone)]
pub struct LocalPostgresManager {
    state_dir: PathBuf,
    runtimes: Arc<Mutex<HashMap<String, PostgreSQL>>>,
}

impl std::fmt::Debug for LocalPostgresManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalPostgresManager")
            .field("state_dir", &self.state_dir)
            .finish()
    }
}

impl LocalPostgresManager {
    /// Creates a manager without a background monitor (tests).
    #[cfg(test)]
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            runtimes: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a manager and spawns the monitor-and-recover loop: it restarts databases
    /// recorded on disk at startup and restarts any that exit while running.
    pub fn new_with_shutdown(
        state_dir: PathBuf,
        mut shutdown_rx: broadcast::Receiver<()>,
    ) -> (Self, JoinHandle<()>) {
        let manager = Self {
            state_dir,
            runtimes: Arc::new(Mutex::new(HashMap::new())),
        };

        let monitor = manager.clone();
        let handle = tokio::spawn(async move {
            monitor.recover_all().await;
            let mut interval = tokio::time::interval(MONITOR_INTERVAL);
            loop {
                tokio::select! {
                    _ = shutdown_rx.recv() => {
                        monitor.stop_all().await;
                        break;
                    }
                    _ = interval.tick() => {
                        monitor.restart_exited().await;
                    }
                }
            }
        });

        (manager, handle)
    }

    fn resource_dir(&self, id: &str) -> PathBuf {
        self.state_dir.join("postgres").join(id)
    }

    fn metadata_path(&self, id: &str) -> PathBuf {
        self.resource_dir(id).join("metadata.json")
    }

    fn install_cache_dir(&self) -> PathBuf {
        self.state_dir.join("postgres").join("_dist")
    }

    /// Starts (or, if already running, returns) the database for `id`. Idempotent:
    /// `initdb` runs once, and the password and port are generated once and reused.
    ///
    /// The lock is held across the whole boot so check-and-insert is atomic: the startup
    /// monitor's `recover_all` and a controller's `create_start` can call this for the same id
    /// concurrently, and a check-then-release-then-boot would let both pass the guard and boot two
    /// servers on one data dir and port. Holding it serialises per-id starts; the only contention
    /// is other lifecycle ops — never the SQL data path, which bypasses the manager — so the cost
    /// is cold-start latency, not throughput.
    pub async fn start_postgres(&self, id: &str, version: &str) -> Result<()> {
        let mut runtimes = self.runtimes.lock().await;
        if runtimes.contains_key(id) {
            return Ok(());
        }

        let metadata = self.load_or_init_metadata(id, version).await?;
        let postgres = self.boot(&metadata).await?;

        runtimes.insert(id.to_string(), postgres);
        info!(postgres_id = %id, "Local Postgres started");
        Ok(())
    }

    /// Stops the server but keeps its data and metadata so it can be recovered.
    ///
    /// Keep the handle tracked when a stop fails, so health checks and later stop/delete calls
    /// can still manage it. Dropping a `PostgreSQL` handle attempts its own stop without reporting
    /// errors; a deletion must not remove the data directory until the explicit stop succeeds.
    pub async fn stop_postgres(&self, id: &str) -> Result<()> {
        let mut runtimes = self.runtimes.lock().await;
        let Some(postgres) = runtimes.remove(id) else {
            return Ok(());
        };
        match postgres.stop().await {
            Ok(()) => Ok(()),
            Err(error) => {
                runtimes.insert(id.to_string(), postgres);
                Err(error)
                    .into_alien_error()
                    .context(ErrorData::LocalProcessError {
                        process_id: id.to_string(),
                        operation: "stop".to_string(),
                        reason: "Failed to stop local Postgres".to_string(),
                    })
            }
        }
    }

    /// Stops the server and removes its data directory and metadata. Tolerates an already-gone
    /// database — `stop_postgres` is a no-op when the id isn't tracked (never created / already
    /// stopped), and the `dir.exists()` guard tolerates a missing data dir. But a genuine stop
    /// failure propagates: we must never delete the data directory out from under a live server.
    pub async fn delete_postgres(&self, id: &str) -> Result<()> {
        self.stop_postgres(id).await?;

        let dir = self.resource_dir(id);
        if dir.exists() {
            tokio::fs::remove_dir_all(&dir)
                .await
                .into_alien_error()
                .context(ErrorData::LocalDirectoryError {
                    path: dir.display().to_string(),
                    operation: "delete".to_string(),
                    reason: "Failed to delete Postgres data directory".to_string(),
                })?;
        }
        debug!(postgres_id = %id, "Local Postgres deleted");
        Ok(())
    }

    /// Verifies the server is up by checking process status — never connects to the database.
    /// Same-stack bindings are the only path that talks to the database, so the manager never
    /// speaks SQL; health is the process being up, not a query round-trip.
    pub async fn check_health(&self, id: &str) -> Result<()> {
        let runtimes = self.runtimes.lock().await;
        let postgres = runtimes.get(id).ok_or_else(|| {
            AlienError::new(ErrorData::ServiceResourceNotFound {
                resource_id: id.to_string(),
                resource_type: "postgres".to_string(),
            })
        })?;

        match postgres.status() {
            Status::Started => Ok(()),
            other => Err(AlienError::new(ErrorData::LocalProcessError {
                process_id: id.to_string(),
                operation: "health_check".to_string(),
                reason: format!("Postgres is not running (status: {:?})", other),
            })),
        }
    }

    /// Returns the binding for a running database. Reads persisted metadata so the
    /// caller always sees the current port and password.
    pub fn get_binding(&self, id: &str) -> Result<PostgresBinding> {
        let metadata = self.read_metadata(id)?;
        Ok(PostgresBinding::local(
            "127.0.0.1",
            metadata.port,
            metadata.database,
            metadata.username,
            metadata.password,
        ))
    }

    /// Like `get_binding`, but returns `Ok(None)` when no metadata exists for `id` — i.e. the link
    /// isn't a managed local Postgres, so the caller skips it. A present-but-unreadable file still
    /// errors: the existence check is the absent-vs-error boundary (fail-fast on a real read failure).
    pub fn try_get_binding(&self, id: &str) -> Result<Option<PostgresBinding>> {
        let path = self.metadata_path(id);
        if !path
            .try_exists()
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: path.display().to_string(),
                operation: "stat".to_string(),
                reason: "Failed to check Postgres metadata existence".to_string(),
            })?
        {
            return Ok(None);
        }
        Ok(Some(self.get_binding(id)?))
    }

    // ───────────────────────── internals ─────────────────────────

    /// Opens the persisted cluster, adopting a surviving server or starting a stopped one.
    async fn boot(&self, metadata: &PostgresMetadata) -> Result<PostgreSQL> {
        let version = VersionReq::parse(&format!("^{}", metadata.version))
            .into_alien_error()
            .context(ErrorData::LocalProcessError {
                process_id: metadata.resource_id.clone(),
                operation: "configure".to_string(),
                reason: format!("Invalid Postgres major version '{}'", metadata.version),
            })?;

        // Listen on loopback plus the docker bridge gateway when present, so a same-stack local
        // container can reach pg via `host.docker.internal` — never 0.0.0.0, so pg stays off every
        // public/LAN interface. Falls back to loopback-only when the bridge gateway can't be bound.
        let listen_addresses = match bindable_docker_bridge_gateway().await? {
            Some(gateway) => format!("127.0.0.1,{gateway}"),
            None => {
                debug!(
                    postgres_id = %metadata.resource_id,
                    "No bindable docker bridge gateway; local Postgres listening on loopback only (same-stack containers can't reach it)"
                );
                "127.0.0.1".to_string()
            }
        };
        let mut configuration = HashMap::new();
        configuration.insert("listen_addresses".to_string(), listen_addresses);

        let runtime = native_postgres_runtime().await?;
        self.pin_runtime_target(metadata, runtime.archive_target)
            .await?;
        // Keep binaries from different libc families separate; resource data stays in place.
        let installation_dir = if cfg!(target_os = "linux") {
            self.install_cache_dir().join(runtime.archive_target)
        } else {
            self.install_cache_dir()
        };

        let settings = Settings {
            version,
            // Connection host advertised to workloads; the server's actual bind is the
            // `listen_addresses` set in `configuration` above.
            host: "127.0.0.1".to_string(),
            port: metadata.port,
            username: metadata.username.clone(),
            password: metadata.password.clone(),
            // keep the data directory across drops; recovery reattaches to it.
            temporary: false,
            data_dir: metadata.data_dir.clone(),
            installation_dir,
            configuration,
            ..Default::default()
        };

        let mut postgres = PostgreSQL::new(settings);
        postgres
            .setup()
            .await
            .into_alien_error()
            .context(ErrorData::LocalProcessError {
                process_id: metadata.resource_id.clone(),
                operation: "setup".to_string(),
                reason: "Failed to download/initialise embedded Postgres".to_string(),
            })?;

        // initdb (run by setup()) has created pg_hba.conf; this must land before start() reads it.
        append_docker_bridge_hba_rule(&metadata.data_dir, &metadata.resource_id).await?;

        // pg_ctl detaches the server from its manager. After a manager crash it can still be
        // running; keep this handle as its new owner without starting or stopping that server.
        if postgres.status() != Status::Started {
            postgres
                .start()
                .await
                .into_alien_error()
                .context(ErrorData::LocalProcessError {
                    process_id: metadata.resource_id.clone(),
                    operation: "start".to_string(),
                    reason: "Failed to start embedded Postgres".to_string(),
                })?;
        }

        let exists = postgres
            .database_exists(&metadata.database)
            .await
            .into_alien_error()
            .context(ErrorData::LocalProcessError {
                process_id: metadata.resource_id.clone(),
                operation: "query".to_string(),
                reason: "Failed to check whether the database exists".to_string(),
            })?;
        if !exists {
            postgres
                .create_database(&metadata.database)
                .await
                .into_alien_error()
                .context(ErrorData::LocalProcessError {
                    process_id: metadata.resource_id.clone(),
                    operation: "create_database".to_string(),
                    reason: "Failed to create the database".to_string(),
                })?;
        }

        install_pgvector(postgres.settings().clone(), metadata.resource_id.clone()).await?;

        Ok(postgres)
    }

    /// Record the ABI before initdb; never silently reopen existing data with another libc.
    async fn pin_runtime_target(&self, metadata: &PostgresMetadata, target: &str) -> Result<()> {
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        let initialized = tokio::fs::try_exists(metadata.data_dir.join("PG_VERSION"))
            .await
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: metadata.data_dir.display().to_string(),
                operation: "stat".to_string(),
                reason: "Failed to check whether PostgreSQL is initialized".to_string(),
            })?;
        if initialized {
            let previous = match &metadata.runtime_target {
                Some(target) => target.clone(),
                None => previous_runtime_target(&metadata.data_dir).await?,
            };
            if previous != target {
                return Err(AlienError::new(ErrorData::LocalPostgresRuntimeChanged {
                    resource_id: metadata.resource_id.clone(),
                    data_dir: metadata.data_dir.display().to_string(),
                    previous_target: previous,
                    selected_target: target.to_string(),
                }));
            }
        }
        if metadata.runtime_target.as_deref() != Some(target) {
            let mut updated = metadata.clone();
            updated.runtime_target = Some(target.to_string());
            self.write_metadata(&updated).await?;
        }
        Ok(())
    }

    /// Reads metadata from disk, generating it (password, port, paths) on first start.
    async fn load_or_init_metadata(&self, id: &str, version: &str) -> Result<PostgresMetadata> {
        if self.metadata_path(id).exists() {
            return self.read_metadata(id);
        }

        let metadata = PostgresMetadata {
            resource_id: id.to_string(),
            version: version.to_string(),
            port: allocate_port(id)?,
            username: ADMIN_USER.to_string(),
            password: generate_password(),
            database: id.to_string(),
            data_dir: self.resource_dir(id).join("data"),
            runtime_target: None,
        };
        self.write_metadata(&metadata).await?;
        Ok(metadata)
    }

    fn read_metadata(&self, id: &str) -> Result<PostgresMetadata> {
        let path = self.metadata_path(id);
        let read = std::fs::read_to_string(&path);
        // A genuinely-absent file is "not found"; any other IO error (e.g. permissions)
        // must surface as such, not be mislabelled 404.
        if let Err(error) = &read {
            if error.kind() == std::io::ErrorKind::NotFound {
                return Err(AlienError::new(ErrorData::ServiceResourceNotFound {
                    resource_id: id.to_string(),
                    resource_type: "postgres".to_string(),
                }));
            }
        }
        let content = read
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: path.display().to_string(),
                operation: "read".to_string(),
                reason: "Failed to read Postgres metadata".to_string(),
            })?;
        serde_json::from_str(&content)
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: path.display().to_string(),
                operation: "read".to_string(),
                reason: "Failed to parse Postgres metadata".to_string(),
            })
    }

    /// Writes metadata 0600 — it holds the generated password, which must not be
    /// world-readable. (Local has no control-plane sync, so the password lives here;
    /// cloud controllers must keep only a secret identifier in their synced state.)
    async fn write_metadata(&self, metadata: &PostgresMetadata) -> Result<()> {
        let dir = self.resource_dir(&metadata.resource_id);
        tokio::fs::create_dir_all(&dir)
            .await
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: dir.display().to_string(),
                operation: "create".to_string(),
                reason: "Failed to create Postgres state directory".to_string(),
            })?;

        let path = self.metadata_path(&metadata.resource_id);
        let data = serde_json::to_vec_pretty(metadata)
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: path.display().to_string(),
                operation: "write".to_string(),
                reason: "Failed to serialize Postgres metadata".to_string(),
            })?;
        let write_path = path.clone();
        let temp_path = path.with_extension("json.tmp");
        // Existing metadata is rewritten (e.g. to record the runtime), so never truncate
        // it in place: a crash mid-write would lose the only copy of the credentials.
        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            alien_core::file_utils::write_secret_file(&temp_path, &data)?;
            // Windows flushes only through a handle with write access.
            std::fs::OpenOptions::new()
                .write(true)
                .open(&temp_path)?
                .sync_all()?;
            std::fs::rename(&temp_path, &write_path)
        })
        .await
        .into_alien_error()
        .context(ErrorData::LocalDirectoryError {
            path: path.display().to_string(),
            operation: "write".to_string(),
            reason: "Failed to spawn metadata write".to_string(),
        })?
        .into_alien_error()
        .context(ErrorData::LocalDirectoryError {
            path: path.display().to_string(),
            operation: "write".to_string(),
            reason: "Failed to write Postgres metadata".to_string(),
        })
    }

    /// Restarts every database recorded on disk (called once at startup).
    async fn recover_all(&self) {
        let root = self.state_dir.join("postgres");
        let Ok(mut entries) = tokio::fs::read_dir(&root).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            if id == "_dist" {
                continue;
            }
            let metadata = match self.read_metadata(&id) {
                Ok(metadata) => metadata,
                // No metadata.json in this dir: nothing recoverable, skip quietly.
                Err(error)
                    if matches!(error.error, Some(ErrorData::ServiceResourceNotFound { .. })) =>
                {
                    continue;
                }
                // Present but unreadable (permissions, corrupt JSON): a real DB would go dark
                // with no trace, so surface it instead of silently skipping.
                Err(error) => {
                    warn!(postgres_id = %id, ?error, "Skipping local Postgres: unreadable metadata");
                    continue;
                }
            };
            if let Err(error) = self.start_postgres(&id, &metadata.version).await {
                warn!(postgres_id = %id, ?error, "Failed to recover local Postgres");
            }
        }
    }

    /// Restarts any tracked server whose process has exited.
    async fn restart_exited(&self) {
        // Don't hold `runtimes` across `start().await`: that blocks health-check/delete/create for the
        // whole batch. Re-acquire per database and re-check, since one may have been removed or
        // restarted in the meantime.
        let exited: Vec<String> = {
            let runtimes = self.runtimes.lock().await;
            runtimes
                .iter()
                .filter(|(_, postgres)| postgres.status() != Status::Started)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in exited {
            let mut runtimes = self.runtimes.lock().await;
            let Some(postgres) = runtimes.get_mut(&id) else {
                continue;
            };
            if postgres.status() == Status::Started {
                continue;
            }
            warn!(postgres_id = %id, "Local Postgres exited; restarting");
            if let Err(error) = postgres.start().await {
                warn!(postgres_id = %id, ?error, "Failed to restart local Postgres");
            }
        }
    }

    async fn stop_all(&self) {
        let mut runtimes = self.runtimes.lock().await;
        for (id, postgres) in runtimes.iter_mut() {
            if let Err(error) = postgres.stop().await {
                warn!(postgres_id = %id, ?error, "Failed to stop local Postgres on shutdown");
            }
        }
        runtimes.clear();
    }
}

/// Installs pgvector into the running server so `CREATE EXTENSION vector` succeeds. Runs after the
/// server is up and the database exists (so `pg_config` resolves real directories); a missing
/// artifact errors rather than silently lacking the extension.
///
/// `postgresql_extensions::install` holds a `&dyn Settings` across an `.await`, so its future is not
/// `Send` and can't live in the spawned monitor task. We run it on a dedicated current-thread runtime
/// on a blocking thread, with an owned `Settings` clone so the future borrows nothing across the spawn.
async fn install_pgvector(settings: Settings, resource_id: String) -> Result<()> {
    register_pgvector_repository(&resource_id)?;

    let version = VersionReq::parse(&format!("={PGVECTOR_VERSION}"))
        .into_alien_error()
        .context(ErrorData::LocalProcessError {
            process_id: resource_id.clone(),
            operation: "install_pgvector".to_string(),
            reason: format!("Invalid pinned pgvector version '{PGVECTOR_VERSION}'"),
        })?;

    let install_resource_id = resource_id.clone();
    let installed = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .into_alien_error()
            .context(ErrorData::LocalProcessError {
                process_id: install_resource_id.clone(),
                operation: "install_pgvector".to_string(),
                reason: "Failed to build runtime for pgvector install".to_string(),
            })?;
        runtime.block_on(async move {
            // pgvector's archive is fetched over the network on every install. Skip only when the
            // pinned version is already present, so recovery stays off the network while a version
            // bump still falls through and reinstalls the pin (the read is local, not networked).
            let already_current = postgresql_extensions::get_installed_extensions(&settings)
                .await
                .into_alien_error()
                .context(ErrorData::LocalProcessError {
                    process_id: install_resource_id.clone(),
                    operation: "install_pgvector".to_string(),
                    reason: "Failed to read installed extensions".to_string(),
                })?
                .iter()
                .any(|ext| {
                    ext.namespace() == PGVECTOR_NAMESPACE
                        && ext.name() == PGVECTOR_EXTENSION
                        && version.matches(ext.version())
                });
            if already_current {
                return Ok(false);
            }
            postgresql_extensions::install(&settings, PGVECTOR_NAMESPACE, PGVECTOR_EXTENSION, &version)
                .await
                .into_alien_error()
                .context(ErrorData::LocalProcessError {
                    process_id: install_resource_id,
                    operation: "install_pgvector".to_string(),
                    reason: format!(
                        "Failed to install pgvector {PGVECTOR_VERSION} from the configured release host"
                    ),
                })?;
            Ok(true)
        })
    })
    .await
    .into_alien_error()
    .context(ErrorData::LocalProcessError {
        process_id: resource_id.clone(),
        operation: "install_pgvector".to_string(),
        reason: "pgvector install task panicked".to_string(),
    })??;

    if installed {
        info!(postgres_id = %resource_id, version = PGVECTOR_VERSION, "pgvector installed");
    } else {
        debug!(postgres_id = %resource_id, version = PGVECTOR_VERSION, "pgvector already present; skipped download");
    }
    Ok(())
}

/// Resolves the base URL pgvector archives are fetched from: the env override if set,
/// otherwise Alien's release host.
fn pgvector_releases_url() -> String {
    std::env::var(PGVECTOR_RELEASES_URL_ENV)
        .unwrap_or_else(|_| ALIEN_PGVECTOR_RELEASES_URL_DEFAULT.to_string())
}

/// Uses the same host runtime selected for the embedded server.
async fn pgvector_target() -> postgresql_extensions::Result<(&'static str, &'static str)> {
    let runtime = native_postgres_runtime()
        .await
        .map_err(|error| postgresql_extensions::Error::IoError(error.to_string()))?;
    Ok((runtime.extension_os, std::env::consts::ARCH))
}

/// Overrides the `postgresql_extensions` "portal-corp" namespace to download pgvector from Alien's
/// release host. `get_or_init` registers at most once across concurrent first-boots. Failures are
/// propagated (not swallowed — keeping the upstream repository would fetch from the wrong host) and
/// cached, since registering the process-global registry is not transient.
fn register_pgvector_repository(resource_id: &str) -> Result<()> {
    REGISTER_PGVECTOR_REPOSITORY
        .get_or_init(|| {
            registry::register(
                PGVECTOR_NAMESPACE,
                Box::new(|| Ok(Box::new(AlienPgvectorRepository))),
            )
            .map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|reason| {
            AlienError::new(ErrorData::LocalProcessError {
                process_id: resource_id.to_string(),
                operation: "install_pgvector".to_string(),
                reason: format!("Failed to register Alien pgvector repository: {reason}"),
            })
        })
}

/// A `postgresql_extensions` repository that serves pgvector from Alien's release host.
///
/// It only customises *where the archive comes from*: [`AlienPgvectorRepository::get_archive`]
/// downloads the per-(target × PG-major) zip over HTTP, then extraction is delegated to the
/// upstream `PortalCorp` repository, whose zip layout our published artifacts mirror.
#[derive(Debug)]
struct AlienPgvectorRepository;

#[async_trait]
impl Repository for AlienPgvectorRepository {
    fn name(&self) -> &str {
        PGVECTOR_NAMESPACE
    }

    async fn get_available_extensions(
        &self,
    ) -> postgresql_extensions::Result<Vec<AvailableExtension>> {
        Ok(vec![AvailableExtension::new(
            self.name(),
            PGVECTOR_EXTENSION,
            "pgvector built and published by Alien",
        )])
    }

    async fn get_archive(
        &self,
        postgresql_version: &str,
        name: &str,
        _version: &VersionReq,
    ) -> postgresql_extensions::Result<(Version, Vec<u8>)> {
        let base = pgvector_releases_url();
        let (os, arch) = pgvector_target().await?;
        // The embedded server reports a full version (e.g. "17.2.0"); the artifacts are
        // keyed by major within the matching OS, CPU architecture and libc family.
        let major = postgresql_version
            .split('.')
            .next()
            .unwrap_or(postgresql_version);
        let url = format!("{base}/v{PGVECTOR_VERSION}/{os}-{arch}/pg{major}/{name}.zip");
        let response = reqwest::get(&url)
            .await
            .map_err(|error| postgresql_extensions::Error::IoError(error.to_string()))?
            .error_for_status()
            .map_err(|error| postgresql_extensions::Error::IoError(error.to_string()))?;
        let bytes = response
            .bytes()
            .await
            .map_err(|error| postgresql_extensions::Error::IoError(error.to_string()))?;

        let version = Version::parse(PGVECTOR_VERSION)
            .map_err(|error| postgresql_extensions::Error::IoError(error.to_string()))?;
        Ok((version, bytes.to_vec()))
    }

    async fn install(
        &self,
        name: &str,
        library_dir: PathBuf,
        extension_dir: PathBuf,
        archive: &[u8],
    ) -> postgresql_extensions::Result<Vec<PathBuf>> {
        // The published archive is a zip with the same layout as portal-corp's, so the
        // extraction logic is identical; delegate rather than duplicate it.
        let upstream = PortalCorp::new()?;
        upstream
            .install(name, library_dir, extension_dir, archive)
            .await
    }
}

/// Generates a 24-character alphanumeric password (URL-safe, so the connection string
/// needs no special handling for it).
fn generate_password() -> String {
    rand::rng()
        .sample_iter(rand::distr::Alphanumeric)
        .take(24)
        .map(char::from)
        .collect()
}

/// Claims a free localhost port by binding and releasing it. There is a small race
/// between release and Postgres binding; the port is persisted so recovery reuses it.
fn allocate_port(id: &str) -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")
        .into_alien_error()
        .context(ErrorData::NoFreePorts {
            service_name: format!("postgres/{}", id),
        })?;
    let port = listener
        .local_addr()
        .into_alien_error()
        .context(ErrorData::NoFreePorts {
            service_name: format!("postgres/{}", id),
        })?
        .port();
    Ok(port)
}

/// Marker that makes [`append_docker_bridge_hba_rule`] idempotent across recovery/restart.
const DOCKER_BRIDGE_HBA_MARKER: &str = "# alien-local: docker bridge access";

/// Adds a pg_hba rule allowing scram auth from the docker bridge subnet, so a same-stack container
/// can authenticate. `postgresql_embedded` exposes no pg_hba API, so we append to the file initdb
/// wrote. Unconditional: pg_hba only filters connections that actually arrive, so the rule is inert
/// unless `listen_addresses` also binds the bridge — it never widens reachability on its own.
async fn append_docker_bridge_hba_rule(data_dir: &Path, resource_id: &str) -> Result<()> {
    let hba_path = data_dir.join("pg_hba.conf");
    let existing = tokio::fs::read_to_string(&hba_path)
        .await
        .into_alien_error()
        .context(ErrorData::LocalProcessError {
            process_id: resource_id.to_string(),
            operation: "configure".to_string(),
            reason: "Failed to read pg_hba.conf".to_string(),
        })?;
    if existing.contains(DOCKER_BRIDGE_HBA_MARKER) {
        return Ok(());
    }
    let updated = format!(
        "{existing}\n{DOCKER_BRIDGE_HBA_MARKER}\nhost all all 172.16.0.0/12 scram-sha-256\n"
    );
    tokio::fs::write(&hba_path, updated)
        .await
        .into_alien_error()
        .context(ErrorData::LocalProcessError {
            process_id: resource_id.to_string(),
            operation: "configure".to_string(),
            reason: "Failed to write pg_hba.conf".to_string(),
        })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_get_binding_some_for_fixture_none_for_absent() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = LocalPostgresManager::new(tmp.path().to_path_buf());

        // No metadata for the id → not a managed local Postgres → None (caller skips it).
        assert!(manager.try_get_binding("absent").expect("ok").is_none());

        // Write a metadata fixture under the manager's layout; it then resolves with the password.
        let id = "pgdb";
        let meta = PostgresMetadata {
            resource_id: id.to_string(),
            version: "17".to_string(),
            port: 54321,
            username: "postgres".to_string(),
            password: "s3cr3t".to_string(),
            database: "pgdb".to_string(),
            data_dir: tmp.path().join("data"),
            runtime_target: None,
        };
        let dir = tmp.path().join("postgres").join(id);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("metadata.json"),
            serde_json::to_string(&meta).expect("serialize metadata"),
        )
        .expect("write metadata");

        let binding = manager
            .try_get_binding(id)
            .expect("ok")
            .expect("some binding");
        let env = alien_core::bindings::serialize_binding_as_env_var(id, &binding)
            .expect("serialize binding env");
        assert!(env.values().any(|v| v.contains("s3cr3t")));
    }

    #[cfg(target_os = "linux")]
    const GNU: &str = "x86_64-unknown-linux-gnu";
    #[cfg(target_os = "linux")]
    const MUSL: &str = "x86_64-unknown-linux-musl";

    #[cfg(target_os = "linux")]
    /// Writes metadata for an initialized cluster (`PG_VERSION` present) and returns
    /// the metadata file's contents, so tests can prove a refusal left it untouched.
    async fn initialized_cluster(
        manager: &LocalPostgresManager,
        data_dir: PathBuf,
        runtime_target: Option<&str>,
    ) -> (PostgresMetadata, String) {
        let metadata = PostgresMetadata {
            resource_id: "pgdb".to_string(),
            version: "17".to_string(),
            port: 54321,
            username: "postgres".to_string(),
            password: "s3cr3t".to_string(),
            database: "pgdb".to_string(),
            data_dir,
            runtime_target: runtime_target.map(str::to_string),
        };
        std::fs::create_dir_all(&metadata.data_dir).expect("mkdir data");
        std::fs::write(metadata.data_dir.join("PG_VERSION"), "17\n").expect("write PG_VERSION");
        manager
            .write_metadata(&metadata)
            .await
            .expect("write metadata");
        let saved = std::fs::read_to_string(manager.metadata_path("pgdb")).expect("read metadata");
        (metadata, saved)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn recorded_runtime_mismatch_refuses_before_changing_metadata() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = LocalPostgresManager::new(tmp.path().to_path_buf());
        let (metadata, saved) =
            initialized_cluster(&manager, tmp.path().join("data"), Some(MUSL)).await;

        let error = manager
            .pin_runtime_target(&metadata, GNU)
            .await
            .expect_err("a different recorded runtime must refuse");

        assert_eq!(error.code, "LOCAL_POSTGRES_RUNTIME_CHANGED");
        let message = error.to_string();
        assert!(message.contains(MUSL) && message.contains(GNU), "{message}");
        assert_eq!(
            std::fs::read_to_string(manager.metadata_path("pgdb")).expect("read metadata"),
            saved
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn legacy_cluster_without_saved_server_options_refuses() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = LocalPostgresManager::new(tmp.path().to_path_buf());
        let (metadata, saved) = initialized_cluster(&manager, tmp.path().join("data"), None).await;

        let error = manager
            .pin_runtime_target(&metadata, GNU)
            .await
            .expect_err("an unknown previous runtime must refuse");

        assert_eq!(error.code, "LOCAL_POSTGRES_RUNTIME_UNAVAILABLE");
        assert_eq!(
            std::fs::read_to_string(manager.metadata_path("pgdb")).expect("read metadata"),
            saved
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn legacy_cluster_runtime_is_read_from_previous_installation() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = LocalPostgresManager::new(tmp.path().to_path_buf());
        // A space in the installation path must survive parsing of postmaster.opts.
        let installation = tmp.path().join("old dist").join("17.2.0");
        let pgxs = installation.join("lib/pgxs/src");
        std::fs::create_dir_all(&pgxs).expect("mkdir pgxs");
        std::fs::write(
            pgxs.join("Makefile.global"),
            "host_os = linux-musl\nhost_cpu = x86_64\n",
        )
        .expect("write Makefile.global");
        let data_dir = tmp.path().join("data");
        let (metadata, saved) = initialized_cluster(&manager, data_dir.clone(), None).await;
        std::fs::write(
            data_dir.join("postmaster.opts"),
            format!(
                "{} \"-D\" \"{}\" \"-p\" \"54321\"\n",
                installation.join("bin/postgres").display(),
                data_dir.display()
            ),
        )
        .expect("write postmaster.opts");

        let error = manager
            .pin_runtime_target(&metadata, GNU)
            .await
            .expect_err("a MUSL-built cluster must not open under GNU");
        assert_eq!(error.code, "LOCAL_POSTGRES_RUNTIME_CHANGED");
        assert_eq!(
            std::fs::read_to_string(manager.metadata_path("pgdb")).expect("read metadata"),
            saved
        );

        manager
            .pin_runtime_target(&metadata, MUSL)
            .await
            .expect("the matching runtime adopts the legacy cluster");
        let adopted: PostgresMetadata = serde_json::from_str(
            &std::fs::read_to_string(manager.metadata_path("pgdb")).expect("read metadata"),
        )
        .expect("parse metadata");
        assert_eq!(adopted.runtime_target.as_deref(), Some(MUSL));
        assert_eq!(adopted.password, "s3cr3t");
        assert_eq!(adopted.port, 54321);
        assert_eq!(adopted.data_dir, data_dir);
    }
}
