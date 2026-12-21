//! Turso database for Operator state
//!
//! Storage model:
//! - `state` table: Key-value for deployment_state (includes target_release)
//! - `deployment_config` table: Key-value for deployment configuration
//! - `approvals` table: Approval records (linked by release_id)
//! - `telemetry` table: Buffer for offline telemetry push
//!
//! Uses Turso with AEGIS-256 encryption for data at rest.

use alien_core::{
    sync::{SyncExecutionClaim, TargetDeployment},
    DeploymentConfig, DeploymentState, ObservedInventoryBatch, ReleaseInfo, ResourceHeartbeat,
};
use alien_error::{AlienError, Context, IntoAlienError};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use turso::{Builder, Connection, Database, EncryptionOpts};

use crate::error::{ErrorData, Result};
use crate::workload_observation::{is_settled, workload_identity};

mod airgap;
mod automatic_retry;
pub(crate) use airgap::AirgapReceipt;
pub(crate) use automatic_retry::{approved_target_hash, AutomaticRetry};

fn database_error(message: &str) -> ErrorData {
    ErrorData::DatabaseError {
        message: message.into(),
    }
}

async fn read_json<T: DeserializeOwned>(conn: &Connection, key: &str) -> Result<Option<T>> {
    let mut rows = conn
        .query("SELECT value FROM state WHERE key = ?", (key,))
        .await
        .into_alien_error()
        .context(database_error("Reading Operator state"))?;
    let Some(row) = rows
        .next()
        .await
        .into_alien_error()
        .context(database_error("Reading Operator state row"))?
    else {
        return Ok(None);
    };
    let value: String = row
        .get(0)
        .into_alien_error()
        .context(database_error("Reading Operator state value"))?;
    serde_json::from_str(&value)
        .map(Some)
        .into_alien_error()
        .context(database_error("Decoding Operator state"))
}

async fn write_json<T: Serialize>(conn: &Connection, key: &str, value: &T) -> Result<()> {
    let value = serde_json::to_string(value)
        .into_alien_error()
        .context(database_error("Encoding Operator state"))?;
    conn.execute("INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now')) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at", (key, value)).await
        .into_alien_error().context(database_error("Saving Operator state"))?;
    Ok(())
}

/// State key of a protected Operator's ledger.
const SIGNING_LEDGER_KEY: &str = "signing_ledger";

pub const MIN_SUPPORTED_OPERATOR_SCHEMA_VERSION: u32 = 1;
pub const CURRENT_OPERATOR_SCHEMA_VERSION: u32 = 1;
const MAX_QUEUED_POD_LOG_BYTES: i64 = 64 * 1024 * 1024;

/// Last Pod-log line durably queued for forwarding. The ordinal distinguishes
/// lines that share a Kubernetes log timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PodLogOffset {
    pub timestamp: String,
    pub ordinal: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DurableSyncExecution {
    pub session: String,
    pub claim: Option<SyncExecutionClaim>,
    pub target: Option<TargetDeployment>,
}

/// A target whose extension bundle failed its check. The Operator never accepts it, and reports
/// it to the manager as a failed update while the manager sends this target under this claim.
/// A new claim for the same target is a new attempt, which downloads the bundle again; a manager
/// that issues no claims gets the refusal until it sends another target.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusedTarget {
    /// The target's approved-target hash, as `approved_target_hash` computes it
    pub target_hash: String,
    /// The claim the target came with, if the manager issues claims
    pub claim: Option<SyncExecutionClaim>,
    /// The refusal
    pub error: alien_error::AlienError,
}

// =============================================================================
// Types
// =============================================================================

/// Approval status for a target release
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalStatus {
    /// Auto-approved (no manual approval required)
    #[default]
    Auto,
    /// Pending manual approval
    Pending,
    /// Approved by user
    Approved,
    /// Rejected by user
    Rejected,
}

impl ApprovalStatus {
    fn as_str(&self) -> &'static str {
        match self {
            ApprovalStatus::Auto => "auto",
            ApprovalStatus::Pending => "pending",
            ApprovalStatus::Approved => "approved",
            ApprovalStatus::Rejected => "rejected",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "pending" => ApprovalStatus::Pending,
            "approved" => ApprovalStatus::Approved,
            "rejected" => ApprovalStatus::Rejected,
            _ => ApprovalStatus::Auto,
        }
    }
}

/// Approval record
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: String,
    /// Release metadata
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release_info: Option<ReleaseInfo>,
    pub deployment_config: DeploymentConfig,
    pub status: ApprovalStatus,
    pub reason: Option<String>,
    pub created_at: String,
    pub decided_at: Option<String>,
    pub decided_by: Option<String>,
}

// =============================================================================
// Database
// =============================================================================

const POD_LOG_OFFSET_UPSERT: &str = "INSERT INTO pod_log_offsets (pod_uid, container, restart_count, timestamp, ordinal) VALUES (?, ?, ?, ?, ?) ON CONFLICT(pod_uid, container, restart_count) DO UPDATE SET timestamp = excluded.timestamp, ordinal = excluded.ordinal";

/// Operator database for persisting state across restarts
pub struct OperatorDb {
    conn: Arc<Mutex<Connection>>,
    sync_requested: tokio::sync::Notify,
    /// Wakes the deployment loop when something other than that loop changed
    /// what it has to do.
    deployment_requested: tokio::sync::Notify,
    pub(crate) daily_identity_operation: Arc<Mutex<()>>,
    pub(crate) published_runtime_credentials:
        Mutex<std::collections::HashMap<String, crate::daily_identity::PublishedCapability>>,
    pub(crate) runtime_credentials: Mutex<
        std::collections::HashMap<
            String,
            Arc<alien_client_core::runtime_credentials::RuntimeCredentials>,
        >,
    >,
    /// Whether the last pull Secret refresh of this process left the Secret
    /// holding the Operator's own credential. Kept in memory: the refresh
    /// runs again on the first sync after a restart.
    pull_secret_refreshed: std::sync::atomic::AtomicBool,
    /// Where the enrolled identity lives when it is not in this database.
    /// `None` keeps it here.
    identity_store: Option<Arc<dyn crate::identity_store::IdentityStore>>,
    /// Bytes of telemetry waiting to be sent, once measured. Inserts add to it;
    /// any deletion forgets it, and the next capped insert measures again, so
    /// the table is summed once per push cycle instead of once per insert.
    queued_telemetry_bytes: std::sync::Mutex<Option<i64>>,
    /// Most bytes of telemetry that may wait to be sent while connected; 0 means
    /// no limit, which is how every existing install behaves.
    telemetry_queue_cap: std::sync::atomic::AtomicI64,
    /// Telemetry setting of the installation, used until a deployment config
    /// has been synced from the manager.
    install_telemetry_enabled: std::sync::atomic::AtomicBool,
}

impl OperatorDb {
    /// Whether opening failed because the database was written with another
    /// key (its pages do not decrypt), not for a passing reason such as a busy
    /// file or a failed migration. Only then is the database unusable as it is.
    pub(crate) fn is_key_mismatch<E>(error: &alien_error::AlienError<E>) -> bool
    where
        E: alien_error::AlienErrorData + Clone + std::fmt::Debug + serde::Serialize,
    {
        let mut source = error.source.as_deref();
        while let Some(inner) = source {
            if inner.message.starts_with("Decryption failed") {
                return true;
            }
            source = inner.source.as_deref();
        }
        false
    }

    /// Keep the enrolled identity in `store` instead of this database, which
    /// is then a cache. Its canonical deployment ID is restored from the store.
    pub(crate) async fn use_identity_store(
        mut self,
        store: Arc<dyn crate::identity_store::IdentityStore>,
    ) -> Result<Self> {
        if let Some(identity) = store.read().await? {
            if !identity.deployment_id.is_empty() {
                self.set_deployment_id(&identity.deployment_id).await?;
            }
        }
        self.identity_store = Some(store);
        Ok(self)
    }

    /// Why the identity cannot be saved right now, when it is kept outside
    /// the database and that store is unavailable.
    pub(crate) fn rotation_blocked(&self) -> Option<String> {
        self.identity_store
            .as_ref()
            .and_then(|store| store.rotation_blocked())
    }

    /// The operator is stopping: the identity store writes nothing more.
    pub(crate) fn stop_identity_writes(&self) {
        if let Some(store) = &self.identity_store {
            store.stop_writing();
        }
    }

    pub(crate) fn pull_secret_refreshed(&self) -> bool {
        self.pull_secret_refreshed
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(crate) fn set_pull_secret_refreshed(&self, refreshed: bool) {
        self.pull_secret_refreshed
            .store(refreshed, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) async fn read_daily_identity(
        &self,
    ) -> Result<Option<crate::daily_identity::DailyIdentityState>> {
        if let Some(store) = &self.identity_store {
            return store.read().await;
        }
        let conn = self.conn.lock().await;
        read_json(&conn, "daily_identity").await
    }

    /// The daily identity, once its enrollment is confirmed. A candidate key
    /// saved before then (its enrollment answer was lost) is no identity to
    /// authenticate with, so every caller that asks "is this Operator enrolled"
    /// reads it through here and stays in token mode until it is confirmed.
    pub(crate) async fn read_enrolled_daily_identity(
        &self,
    ) -> Result<Option<crate::daily_identity::DailyIdentityState>> {
        let saved = match &self.identity_store {
            Some(store) => store.read_recent().await?,
            None => self.read_daily_identity().await?,
        };
        Ok(saved.filter(|identity| !identity.deployment_id.is_empty()))
    }

    pub(crate) async fn write_daily_identity(
        &self,
        state: &crate::daily_identity::DailyIdentityState,
    ) -> Result<()> {
        if let Some(store) = &self.identity_store {
            return store.write(state).await;
        }
        let conn = self.conn.lock().await;
        // A successful save must survive process loss before the server CAS.
        conn.execute("PRAGMA synchronous = FULL", ())
            .await
            .into_alien_error()
            .context(database_error("Enabling durable component identity writes"))?;
        write_json(&conn, "daily_identity", state).await
    }

    /// Drop a saved key that never finished enrolling. An enrolled identity
    /// is kept.
    pub(crate) async fn clear_unenrolled_daily_identity(&self) -> Result<()> {
        if let Some(store) = &self.identity_store {
            return store.clear_unenrolled().await;
        }
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM state WHERE key = 'daily_identity'
             AND COALESCE(json_extract(value, '$.deploymentId'), '') = ''",
            (),
        )
        .await
        .into_alien_error()
        .context(database_error("Clearing an unfinished enrollment"))?;
        Ok(())
    }

    /// Repair only the canonical ID for an already enrolled identity. A saved
    /// key may have advanced since enrollment was read; never write it back.
    pub(crate) async fn repair_enrolled_deployment_id(
        &self,
        state: &crate::daily_identity::DailyIdentityState,
    ) -> Result<()> {
        if let Some(store) = &self.identity_store {
            return store.check_enrolled(state).await;
        }
        let conn = self.conn.lock().await;
        conn.execute("PRAGMA synchronous = FULL", ())
            .await
            .into_alien_error()
            .context(database_error("Enabling durable enrollment repair"))?;
        let changed = conn
            .execute(
                "INSERT INTO state (key, value, updated_at)
             SELECT 'deployment_id', ?1, datetime('now')
             WHERE ?1 <> '' AND EXISTS (
                SELECT 1 FROM state WHERE key = 'daily_identity'
                AND json_extract(value, '$.deploymentId') = ?1
                AND json_extract(value, '$.managerUrl') = ?2
                AND json_extract(value, '$.audience') = ?3
             )
             ON CONFLICT(key) DO UPDATE SET updated_at = excluded.updated_at
             WHERE state.value = excluded.value",
                (
                    state.deployment_id.as_str(),
                    state.manager_url.as_str(),
                    state.audience.as_str(),
                ),
            )
            .await
            .into_alien_error()
            .context(database_error("Repairing canonical deployment identity"))?;
        if changed != 1 {
            return Err(alien_error::AlienError::new(
                ErrorData::ConfigurationError {
                    message: "Saved enrollment no longer matches the operator identity".into(),
                },
            ));
        }
        Ok(())
    }

    /// Commit the enrolled key and its canonical deployment ID together. The
    /// conditional write also repairs older partial enrollments without replacing
    /// an identity belonging to a different deployment.
    pub(crate) async fn persist_enrolled_identity(
        &self,
        state: &crate::daily_identity::DailyIdentityState,
    ) -> Result<()> {
        if state.deployment_id.is_empty() {
            return Err(alien_error::AlienError::new(
                ErrorData::ConfigurationError {
                    message: "Enrolled identity requires a deployment ID".into(),
                },
            ));
        }
        if let Some(store) = &self.identity_store {
            store.persist_enrolled(state).await?;
            return self.set_deployment_id(&state.deployment_id).await;
        }
        let serialized = serde_json::to_string(state)
            .into_alien_error()
            .context(database_error("Serializing enrolled identity"))?;
        let conn = self.conn.lock().await;
        conn.execute("PRAGMA synchronous = FULL", ())
            .await
            .into_alien_error()
            .context(database_error("Enabling durable enrollment writes"))?;
        let changed = conn
            .execute(
                "WITH enrolled(key, value) AS (
                VALUES ('daily_identity', ?1), ('deployment_id', ?2)
             )
             INSERT INTO state (key, value, updated_at)
             SELECT key, value, datetime('now') FROM enrolled
             WHERE NOT EXISTS (
                SELECT 1 FROM state WHERE key = 'deployment_id' AND value <> ?2
             )
             ON CONFLICT(key) DO UPDATE SET
                value = excluded.value, updated_at = excluded.updated_at",
                (serialized, state.deployment_id.as_str()),
            )
            .await
            .into_alien_error()
            .context(database_error("Persisting enrolled identity atomically"))?;
        if changed != 2 {
            return Err(alien_error::AlienError::new(
                ErrorData::ConfigurationError {
                    message: "Saved operator belongs to another deployment".into(),
                },
            ));
        }
        Ok(())
    }

    /// Create or open the operator database with encryption
    pub async fn new(data_dir: &str, encryption_key: &str) -> Result<Self> {
        if encryption_key.len() != 64 || !encryption_key.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(alien_error::AlienError::new(
                crate::error::ErrorData::ConfigurationError {
                    message:
                        "OPERATOR_ENCRYPTION_KEY or OPERATOR_ENCRYPTION_KEY must be exactly 64 hex characters (256 bits)"
                            .to_string(),
                },
            ));
        }

        std::fs::create_dir_all(data_dir)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to create data directory".to_string(),
            })?;

        let db_path = Path::new(data_dir).join("operator.db");
        let db_path_str = db_path.to_string_lossy();

        let encryption_opts = EncryptionOpts {
            cipher: "aegis256".to_string(),
            hexkey: encryption_key.to_string(),
        };

        let db: Database = Builder::new_local(&db_path_str)
            .experimental_encryption(true)
            .with_encryption(encryption_opts)
            .build()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to open encrypted database".to_string(),
            })?;

        let conn = db
            .connect()
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to connect to database".to_string(),
            })?;

        Self::run_migrations(&conn).await?;
        Self::ensure_schema_version(&conn).await?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            sync_requested: tokio::sync::Notify::new(),
            deployment_requested: tokio::sync::Notify::new(),
            daily_identity_operation: Arc::new(Mutex::new(())),
            published_runtime_credentials: Mutex::new(std::collections::HashMap::new()),
            runtime_credentials: Mutex::new(std::collections::HashMap::new()),
            pull_secret_refreshed: std::sync::atomic::AtomicBool::new(false),
            identity_store: None,
            queued_telemetry_bytes: std::sync::Mutex::new(None),
            telemetry_queue_cap: std::sync::atomic::AtomicI64::new(0),
            install_telemetry_enabled: std::sync::atomic::AtomicBool::new(true),
        })
    }

    async fn run_migrations(conn: &Connection) -> Result<()> {
        let schema = include_str!("schema.sql");
        for statement in schema.split(';') {
            let mut lines: Vec<&str> = statement.lines().collect();
            while !lines.is_empty() {
                let first = lines[0].trim();
                if first.is_empty() || first.starts_with("--") {
                    lines.remove(0);
                } else {
                    break;
                }
            }
            let stmt = lines.join("\n");
            let stmt = stmt.trim();
            if stmt.is_empty() {
                continue;
            }
            conn.execute(stmt, ())
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: format!("Failed to run migration: {}", &stmt[..stmt.len().min(50)]),
                })?;
        }
        Ok(())
    }

    async fn ensure_schema_version(conn: &Connection) -> Result<()> {
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'schema_version'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query operator schema_version".to_string(),
            })?;

        let stored_version = match rows.next().await.into_alien_error().context(
            ErrorData::DatabaseError {
                message: "Failed to fetch operator schema_version row".to_string(),
            },
        )? {
            Some(row) => {
                let value: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read operator schema_version value".to_string(),
                        })?;
                Some(value.parse::<u32>().map_err(|_| {
                        alien_error::AlienError::new(ErrorData::IncompatibleOperatorState {
                            found_version: 0,
                            min_supported_version: MIN_SUPPORTED_OPERATOR_SCHEMA_VERSION,
                            current_version: CURRENT_OPERATOR_SCHEMA_VERSION,
                            repair: "Operator state has an invalid schema_version; recreate its local state directory."
                                .to_string(),
                        })
                    })?)
            }
            None => None,
        };

        if stored_version.is_none() {
            let existing_state_rows = Self::count_existing_state_rows(conn).await?;
            if existing_state_rows > 0 {
                return Err(alien_error::AlienError::new(
                    ErrorData::IncompatibleOperatorState {
                        found_version: 0,
                        min_supported_version: MIN_SUPPORTED_OPERATOR_SCHEMA_VERSION,
                        current_version: CURRENT_OPERATOR_SCHEMA_VERSION,
                        repair:
                            "Operator state is missing schema_version; recreate its local state directory."
                                .to_string(),
                    },
                ));
            }
        }

        let version = stored_version.unwrap_or(CURRENT_OPERATOR_SCHEMA_VERSION);
        if version < MIN_SUPPORTED_OPERATOR_SCHEMA_VERSION
            || version > CURRENT_OPERATOR_SCHEMA_VERSION
        {
            return Err(alien_error::AlienError::new(
                ErrorData::IncompatibleOperatorState {
                    found_version: version,
                    min_supported_version: MIN_SUPPORTED_OPERATOR_SCHEMA_VERSION,
                    current_version: CURRENT_OPERATOR_SCHEMA_VERSION,
                    repair: "Upgrade the operator or recreate its local state directory."
                        .to_string(),
                },
            ));
        }

        if stored_version.is_none() {
            conn.execute(
                "INSERT INTO state (key, value, updated_at) VALUES ('schema_version', ?, datetime('now'))
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                (CURRENT_OPERATOR_SCHEMA_VERSION.to_string(),),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to initialize operator schema_version".to_string(),
            })?;
        }

        Ok(())
    }

    async fn count_existing_state_rows(conn: &Connection) -> Result<i64> {
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM state WHERE key != 'schema_version'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to count existing operator state rows".to_string(),
            })?;

        let row = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch existing operator state count".to_string(),
            })?
            .ok_or_else(|| {
                alien_error::AlienError::new(ErrorData::DatabaseError {
                    message: "Existing operator state count query returned no rows".to_string(),
                })
            })?;

        row.get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read existing operator state count".to_string(),
            })
    }

    // =========================================================================
    // Deployment State
    // =========================================================================

    /// Get the current deployment state
    pub async fn get_deployment_state(&self) -> Result<Option<DeploymentState>> {
        let conn = self.conn.lock().await;
        Self::get_deployment_state_locked(&conn).await
    }

    async fn get_deployment_state_locked(conn: &Connection) -> Result<Option<DeploymentState>> {
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'deployment_state'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query deployment_state".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch deployment_state row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read deployment_state value".to_string(),
                        })?;
                let state = serde_json::from_str(&json).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to parse deployment_state".to_string(),
                    },
                )?;
                Ok(Some(state))
            }
            None => Ok(None),
        }
    }

    /// Set the current deployment state
    pub async fn set_deployment_state(&self, state: &DeploymentState) -> Result<()> {
        let conn = self.conn.lock().await;

        let json =
            serde_json::to_string(state)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize deployment_state".to_string(),
                })?;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('deployment_state', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (json,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set deployment_state".to_string(),
        })?;

        Ok(())
    }

    /// Wake the existing sync loop after persisting a changed secret report.
    pub(crate) fn request_sync(&self) {
        self.sync_requested.notify_one();
    }

    pub(crate) async fn wait_for_sync(&self) {
        self.sync_requested.notified().await;
    }

    /// Wake the deployment loop: a target, an approval decision or a retry
    /// request arrived, so it must not wait out its hold interval.
    pub(crate) fn request_deployment(&self) {
        self.deployment_requested.notify_one();
    }

    pub(crate) async fn wait_for_deployment(&self) {
        self.deployment_requested.notified().await;
    }

    /// Save an observation only if no deployment step changed its source state.
    pub(crate) async fn compare_and_set_deployment_state(
        &self,
        expected: &DeploymentState,
        next: &DeploymentState,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        Self::compare_and_set_deployment_state_locked(&conn, expected, next).await
    }

    /// Finish a target the deployment loop consumed: save `next` and drop the
    /// target's config, only if nothing changed the state since `expected`.
    /// Both happen under one lock, so a target the sync loop accepts meanwhile
    /// keeps its config.
    pub(crate) async fn finish_target_if_unchanged(
        &self,
        expected: &DeploymentState,
        next: &DeploymentState,
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        if !Self::compare_and_set_deployment_state_locked(&conn, expected, next).await? {
            return Ok(false);
        }
        let config: Option<DeploymentConfig> =
            read_json(&conn, Self::KEY_DEPLOYMENT_CONFIG).await?;
        if config.is_none_or(|config| config.runtime_identity_audience.is_none()) {
            conn.execute(
                "DELETE FROM state WHERE key = ?",
                (Self::KEY_DEPLOYMENT_CONFIG,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to clear deployment_config".to_string(),
            })?;
        }
        Ok(true)
    }

    async fn compare_and_set_deployment_state_locked(
        conn: &Connection,
        expected: &DeploymentState,
        next: &DeploymentState,
    ) -> Result<bool> {
        let expected = serde_json::to_value(expected).into_alien_error().context(
            ErrorData::DatabaseError {
                message: "Failed to serialize expected deployment state".to_string(),
            },
        )?;
        let next =
            serde_json::to_string(next)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize observed deployment state".to_string(),
                })?;
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'deployment_state'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read observed deployment state".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch observed deployment state".to_string(),
            })?
        else {
            return Ok(false);
        };
        let original: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read observed deployment state value".to_string(),
            })?;
        let stored: DeploymentState = match serde_json::from_str(&original) {
            Ok(state) => state,
            Err(error) => {
                let deployment_id = Self::get_deployment_id_locked(conn).await;
                tracing::warn!(
                    ?deployment_id, %error,
                    "Skipping checkpoint replacement: stored deployment state is unreadable"
                );
                return Ok(false);
            }
        };
        let stored =
            serde_json::to_value(stored)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to normalize observed deployment state".to_string(),
                })?;
        // Read older checkpoints through the same defaults as the expected state.
        // Object key order is not state: resource HashMaps can reorder on read-back.
        if stored != expected {
            return Ok(false);
        }
        drop(rows);
        let changed = conn.execute(
            "UPDATE state SET value = ?, updated_at = datetime('now') WHERE key = 'deployment_state' AND value = ?",
            (next, original),
        ).await.into_alien_error().context(ErrorData::DatabaseError {
            message: "Failed to save observed deployment state".to_string(),
        })?;
        Ok(changed > 0)
    }

    /// Get the latest resource heartbeat snapshot emitted by deployment steps.
    pub async fn get_pending_heartbeats(&self) -> Result<Vec<ResourceHeartbeat>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'pending_heartbeats'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query pending_heartbeats".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch pending_heartbeats row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read pending_heartbeats value".to_string(),
                        })?;
                serde_json::from_str(&json)
                    .into_alien_error()
                    .context(ErrorData::DatabaseError {
                        message: "Failed to parse pending_heartbeats".to_string(),
                    })
            }
            None => Ok(Vec::new()),
        }
    }

    /// Merge step observations, preserving newer readings only for current resources.
    pub async fn set_pending_heartbeats(&self, heartbeats: &[ResourceHeartbeat]) -> Result<()> {
        let conn = self.conn.lock().await;
        let state = Self::get_deployment_state_locked(&conn).await?;
        Self::merge_pending_heartbeats_locked(&conn, heartbeats.iter(), state.as_ref()).await
    }

    /// Merge passive readings for unchanged workloads in the installed release.
    /// Maintenance checkpoints may change health metadata while collection runs.
    /// The connection lock protects the state check and heartbeat read/merge/write.
    pub async fn merge_pending_heartbeats_if_state_matches(
        &self,
        expected_state: &DeploymentState,
        heartbeats: &[ResourceHeartbeat],
    ) -> Result<bool> {
        let conn = self.conn.lock().await;
        let mut state_rows = conn
            .query("SELECT value FROM state WHERE key = 'deployment_state'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query deployment_state for heartbeat merge".to_string(),
            })?;
        let current_json: Option<String> =
            match state_rows
                .next()
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to fetch deployment_state for heartbeat merge".to_string(),
                })? {
                Some(row) => Some(row.get(0).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to read deployment_state for heartbeat merge".to_string(),
                    },
                )?),
                None => None,
            };
        drop(state_rows);
        let Some(current_json) = current_json else {
            return Ok(false);
        };
        let current: DeploymentState = match serde_json::from_str(&current_json) {
            Ok(state) => state,
            Err(error) => {
                let deployment_id = Self::get_deployment_id_locked(&conn).await;
                tracing::warn!(?deployment_id, %error, "Skipping heartbeat merge: stored deployment state is unreadable");
                return Ok(false);
            }
        };
        if !is_settled(expected_state)
            || !is_settled(&current)
            || current.current_release != expected_state.current_release
        {
            return Ok(false);
        }
        let (Some(expected_stack), Some(current_stack)) =
            (&expected_state.stack_state, &current.stack_state)
        else {
            return Ok(false);
        };
        if expected_stack.resource_prefix != current_stack.resource_prefix {
            return Ok(false);
        }
        let heartbeats: Vec<_> = heartbeats
            .iter()
            .filter(|heartbeat| {
                let (Some(expected), Some(current)) = (
                    expected_stack.resources.get(&heartbeat.resource_id),
                    current_stack.resources.get(&heartbeat.resource_id),
                ) else {
                    return false;
                };
                workload_identity(expected).is_some()
                    && workload_identity(expected) == workload_identity(current)
                    && expected.config == current.config
                    && expected
                        .internal_state
                        .as_ref()
                        .and_then(|state| state.get("updateGeneration"))
                        == current
                            .internal_state
                            .as_ref()
                            .and_then(|state| state.get("updateGeneration"))
            })
            .collect();
        if heartbeats.is_empty() {
            return Ok(false);
        }

        Self::merge_pending_heartbeats_locked(&conn, heartbeats.into_iter(), None).await?;
        Ok(true)
    }

    async fn merge_pending_heartbeats_locked<'a>(
        conn: &Connection,
        heartbeats: impl Iterator<Item = &'a ResourceHeartbeat>,
        current_state: Option<&DeploymentState>,
    ) -> Result<()> {
        let mut pending_rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'pending_heartbeats'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query pending_heartbeats for merge".to_string(),
            })?;
        let mut merged: Vec<ResourceHeartbeat> =
            match pending_rows.next().await.into_alien_error().context(
                ErrorData::DatabaseError {
                    message: "Failed to fetch pending_heartbeats for merge".to_string(),
                },
            )? {
                Some(row) => {
                    let json: String =
                        row.get(0)
                            .into_alien_error()
                            .context(ErrorData::DatabaseError {
                                message: "Failed to read pending_heartbeats for merge".to_string(),
                            })?;
                    serde_json::from_str(&json).into_alien_error().context(
                        ErrorData::DatabaseError {
                            message: "Failed to parse pending_heartbeats for merge".to_string(),
                        },
                    )?
                }
                None => Vec::new(),
            };
        drop(pending_rows);
        for heartbeat in heartbeats {
            if let Some(old) = merged.iter_mut().find(|old| {
                old.resource_id == heartbeat.resource_id
                    && old.resource_type == heartbeat.resource_type
            }) {
                if heartbeat.observed_at > old.observed_at {
                    *old = heartbeat.clone();
                }
            } else {
                merged.push(heartbeat.clone());
            }
        }
        if let Some(state) = current_state {
            // Step batches can be partial; absence from a batch is not removal.
            merged.retain(|heartbeat| {
                state
                    .stack_state
                    .as_ref()
                    .and_then(|stack| stack.resources.get(&heartbeat.resource_id))
                    .is_some_and(|resource| {
                        resource.resource_type == heartbeat.resource_type.as_ref()
                    })
            });
        }
        let json = serde_json::to_string(&merged).into_alien_error().context(
            ErrorData::DatabaseError {
                message: "Failed to serialize merged pending_heartbeats".to_string(),
            },
        )?;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('pending_heartbeats', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (json,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to save merged pending_heartbeats".to_string(),
        })?;
        Ok(())
    }

    /// Get the latest observed inventory snapshots emitted by deployment steps.
    pub async fn get_pending_observed_inventory_batches(
        &self,
    ) -> Result<Vec<ObservedInventoryBatch>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'pending_observed_inventory_batches'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query pending_observed_inventory_batches".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch pending_observed_inventory_batches row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read pending_observed_inventory_batches value"
                                .to_string(),
                        })?;
                serde_json::from_str(&json)
                    .into_alien_error()
                    .context(ErrorData::DatabaseError {
                        message: "Failed to parse pending_observed_inventory_batches".to_string(),
                    })
            }
            None => Ok(Vec::new()),
        }
    }

    /// Set the latest non-empty observed inventory snapshots emitted by deployment steps.
    pub async fn set_pending_observed_inventory_batches(
        &self,
        snapshots: &[ObservedInventoryBatch],
    ) -> Result<()> {
        let conn = self.conn.lock().await;

        let json = serde_json::to_string(snapshots)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to serialize pending_observed_inventory_batches".to_string(),
            })?;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('pending_observed_inventory_batches', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (json,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set pending_observed_inventory_batches".to_string(),
        })?;

        Ok(())
    }

    /// Read, change and write the pending inventory batches under one lock, so
    /// a report written by another loop in between is not lost.
    pub async fn update_pending_observed_inventory_batches(
        &self,
        update: impl FnOnce(Vec<ObservedInventoryBatch>) -> Vec<ObservedInventoryBatch>,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'pending_observed_inventory_batches'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query pending_observed_inventory_batches".to_string(),
            })?;
        let current: Vec<ObservedInventoryBatch> = match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch pending_observed_inventory_batches row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read pending_observed_inventory_batches value"
                                .to_string(),
                        })?;
                serde_json::from_str(&json).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to parse pending_observed_inventory_batches".to_string(),
                    },
                )?
            }
            None => Vec::new(),
        };
        drop(rows);
        let json = serde_json::to_string(&update(current))
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to serialize pending_observed_inventory_batches".to_string(),
            })?;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('pending_observed_inventory_batches', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (json,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set pending_observed_inventory_batches".to_string(),
        })?;
        Ok(())
    }

    /// Get the current release info (the release that's currently deployed)
    pub async fn get_current_release_info(&self) -> Result<Option<ReleaseInfo>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'current_release_info'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query current_release_info".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch current_release_info row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read current_release_info value".to_string(),
                        })?;
                let info = serde_json::from_str(&json).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to parse current_release_info".to_string(),
                    },
                )?;
                Ok(Some(info))
            }
            None => Ok(None),
        }
    }

    /// Set the current release info (called when deployment completes)
    pub async fn set_current_release_info(&self, info: &ReleaseInfo) -> Result<()> {
        let conn = self.conn.lock().await;

        let json =
            serde_json::to_string(info)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize current_release_info".to_string(),
                })?;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('current_release_info', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (json,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set current_release_info".to_string(),
        })?;

        Ok(())
    }

    // =========================================================================
    // Applied Operation
    // =========================================================================

    const KEY_APPLIED_OPERATION_ID: &str = "applied_operation_id";

    /// The operation whose apply this Operator last completed. Platform claims
    /// maintenance on exactly this operation, so a claim naming it observes the
    /// installed release instead of applying new work.
    pub async fn get_applied_operation_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = ?",
                (Self::KEY_APPLIED_OPERATION_ID,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query applied_operation_id".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch applied_operation_id row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let operation_id: String =
            row.get(0)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to read applied_operation_id value".to_string(),
                })?;
        Ok(Some(operation_id))
    }

    /// Record the operation whose apply just completed.
    pub async fn set_applied_operation_id(&self, operation_id: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (Self::KEY_APPLIED_OPERATION_ID, operation_id),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set applied_operation_id".to_string(),
        })?;
        Ok(())
    }

    // =========================================================================
    // Installed Target
    // =========================================================================

    const KEY_INSTALLED_TARGET_HASH: &str = "installed_target_hash";

    /// The approved-target hash (release and approved configuration) of the
    /// last apply this Operator completed. The deployment config itself is
    /// cleared after an online apply, so this is what tells a replayed
    /// claimless target that is already installed from one that is not.
    pub async fn get_installed_target_hash(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = ?",
                (Self::KEY_INSTALLED_TARGET_HASH,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query installed_target_hash".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch installed_target_hash row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let hash: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read installed_target_hash value".to_string(),
            })?;
        Ok(Some(hash))
    }

    /// Record the approved-target hash of the apply that just completed.
    pub async fn set_installed_target_hash(&self, hash: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (Self::KEY_INSTALLED_TARGET_HASH, hash),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set installed_target_hash".to_string(),
        })?;
        Ok(())
    }

    // =========================================================================
    // Refused Target
    // =========================================================================

    const KEY_REFUSED_TARGET: &str = "refused_target";

    /// The last target whose extension bundle failed its check.
    pub async fn get_refused_target(&self) -> Result<Option<RefusedTarget>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = ?",
                (Self::KEY_REFUSED_TARGET,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query refused_target".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch refused_target row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read refused_target value".to_string(),
            })?;
        serde_json::from_str(&value)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to parse refused_target".to_string(),
            })
            .map(Some)
    }

    /// Records `refused`, or forgets the last refused target when it is `None`.
    pub async fn set_refused_target(&self, refused: Option<&RefusedTarget>) -> Result<()> {
        let conn = self.conn.lock().await;
        let result = match refused {
            Some(refused) => {
                let value = serde_json::to_string(refused).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to serialize refused_target".to_string(),
                    },
                )?;
                conn.execute(
                    "INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now'))
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (Self::KEY_REFUSED_TARGET, value),
                )
                .await
            }
            None => {
                conn.execute(
                    "DELETE FROM state WHERE key = ?",
                    (Self::KEY_REFUSED_TARGET,),
                )
                .await
            }
        };
        result
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to set refused_target".to_string(),
            })?;
        Ok(())
    }

    // =========================================================================
    // Deployment Config
    // =========================================================================

    const KEY_DEPLOYMENT_CONFIG: &str = "deployment_config";

    /// Get the deployment configuration
    pub async fn get_deployment_config(&self) -> Result<Option<DeploymentConfig>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = ?",
                (Self::KEY_DEPLOYMENT_CONFIG,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query deployment_config".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch deployment_config row".to_string(),
            })? {
            Some(row) => {
                let json: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read deployment_config value".to_string(),
                        })?;
                let config = serde_json::from_str(&json).into_alien_error().context(
                    ErrorData::DatabaseError {
                        message: "Failed to parse deployment_config".to_string(),
                    },
                )?;
                Ok(Some(config))
            }
            None => Ok(None),
        }
    }

    /// Set the deployment configuration
    pub async fn set_deployment_config(&self, config: &DeploymentConfig) -> Result<()> {
        let conn = self.conn.lock().await;

        let json =
            serde_json::to_string(config)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize deployment_config".to_string(),
                })?;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (Self::KEY_DEPLOYMENT_CONFIG, json),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set deployment_config".to_string(),
        })?;

        Ok(())
    }

    /// Clear the deployment configuration
    pub async fn clear_deployment_config(&self) -> Result<()> {
        let conn = self.conn.lock().await;

        conn.execute(
            "DELETE FROM state WHERE key = ?",
            (Self::KEY_DEPLOYMENT_CONFIG,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to clear deployment_config".to_string(),
        })?;

        Ok(())
    }

    // =========================================================================
    // Approvals
    // =========================================================================

    /// Create a new approval record
    pub async fn create_approval(&self, approval: &Approval) -> Result<()> {
        let conn = self.conn.lock().await;

        let release_info_json = approval
            .release_info
            .as_ref()
            .map(|info| serde_json::to_string(info))
            .transpose()
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to serialize approval release_info".to_string(),
            })?;
        let config_json = serde_json::to_string(&approval.deployment_config)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to serialize approval deployment_config".to_string(),
            })?;

        conn.execute(
            "INSERT INTO approvals (id, release_info, deployment_config, status, reason, created_at, decided_at, decided_by) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            (
                approval.id.to_string(),
                release_info_json,
                config_json,
                approval.status.as_str().to_string(),
                approval.reason.clone(),
                approval.created_at.to_string(),
                approval.decided_at.clone(),
                approval.decided_by.clone(),
            ),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to create approval".to_string(),
        })?;

        Ok(())
    }

    /// Get pending approvals
    pub async fn get_pending_approvals(&self) -> Result<Vec<Approval>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT id, release_info, deployment_config, status, reason, created_at, decided_at, decided_by FROM approvals WHERE status = 'pending' ORDER BY created_at DESC",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query pending approvals".to_string(),
            })?;

        let mut approvals = Vec::new();
        while let Some(row) =
            rows.next()
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to fetch approval row".to_string(),
                })?
        {
            approvals.push(approval_from_row(&row)?);
        }

        Ok(approvals)
    }

    /// Number of approval records for a release, whatever their status.
    #[cfg(test)]
    pub(crate) async fn count_approvals_for_release(&self, release_id: &str) -> Result<usize> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT COUNT(*) FROM approvals WHERE json_extract(release_info, '$.releaseId') = ?",
                (release_id.to_string(),),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to count approvals".to_string(),
            })?;
        let row = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch approval count".to_string(),
            })?;
        let count: i64 = match row {
            Some(row) => row.get(0).unwrap_or(0),
            None => 0,
        };
        Ok(count as usize)
    }

    /// The newest approval record, whatever its release or status.
    pub async fn get_latest_approval(&self) -> Result<Option<Approval>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT id, release_info, deployment_config, status, reason, created_at, decided_at, decided_by FROM approvals ORDER BY created_at DESC, rowid DESC LIMIT 1",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query approval".to_string(),
            })?;
        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch approval row".to_string(),
            })? {
            Some(row) => Ok(Some(approval_from_row(&row)?)),
            None => Ok(None),
        }
    }

    /// Get approval status for a specific release
    pub async fn get_approval_status_for_release(
        &self,
        release_id: &str,
    ) -> Result<Option<ApprovalStatus>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT status FROM approvals WHERE json_extract(release_info, '$.releaseId') = ? ORDER BY created_at DESC LIMIT 1",
                (release_id.to_string(),),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query approval status".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch approval status row".to_string(),
            })? {
            Some(row) => {
                let status_str: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read approval status".to_string(),
                        })?;
                Ok(Some(ApprovalStatus::from_str(&status_str)))
            }
            None => Ok(None),
        }
    }

    /// Update an approval decision
    pub async fn decide_approval(
        &self,
        approval_id: &str,
        status: ApprovalStatus,
        reason: Option<&str>,
        decided_by: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().await;

        conn.execute(
            "UPDATE approvals SET status = ?, reason = ?, decided_at = datetime('now'), decided_by = ? WHERE id = ?",
            (
                status.as_str().to_string(),
                reason.map(|s| s.to_string()),
                decided_by.map(|s| s.to_string()),
                approval_id.to_string(),
            ),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to update approval".to_string(),
        })?;
        drop(conn);
        self.request_deployment();

        Ok(())
    }

    // =========================================================================
    // Telemetry Buffer
    // =========================================================================

    /// Store telemetry for later push
    pub async fn store_telemetry(&self, telemetry_type: &str, data: &[u8]) -> Result<()> {
        self.store_telemetry_capped(telemetry_type, data, None)
            .await
    }

    /// Queue a telemetry batch, refusing it when the queue would pass
    /// `max_queued_bytes`.
    pub(crate) async fn store_telemetry_capped(
        &self,
        telemetry_type: &str,
        data: &[u8],
        max_queued_bytes: Option<i64>,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        Self::ensure_telemetry_writable(&conn).await?;
        if !self.telemetry_enabled(&conn).await? {
            return Ok(());
        }
        if let Some(limit) = max_queued_bytes {
            let cached = *self.queued_telemetry_bytes.lock().expect("queue size");
            let queued = match cached {
                Some(queued) => queued,
                None => {
                    let mut rows = conn
                        .query("SELECT COALESCE(SUM(length(data)), 0) FROM telemetry", ())
                        .await
                        .into_alien_error()
                        .context(database_error("Measuring queued telemetry"))?;
                    match rows
                        .next()
                        .await
                        .into_alien_error()
                        .context(database_error("Reading queued telemetry size"))?
                    {
                        Some(row) => row
                            .get(0)
                            .into_alien_error()
                            .context(database_error("Decoding queued telemetry size"))?,
                        None => 0,
                    }
                }
            };
            *self.queued_telemetry_bytes.lock().expect("queue size") = Some(queued);
            if queued.saturating_add(data.len() as i64) > limit {
                return Err(alien_error::AlienError::new(
                    ErrorData::TelemetryBufferFull { limit_bytes: limit },
                ));
            }
        }

        conn.execute(
            "INSERT INTO telemetry (type, data, created_at) VALUES (?, ?, datetime('now'))",
            (telemetry_type.to_string(), data.to_vec()),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to store telemetry".to_string(),
        })?;
        self.queue_grew(data.len());

        Ok(())
    }

    /// Set the telemetry setting the installation was given. It applies until the
    /// manager has synced a deployment config.
    pub fn set_install_telemetry_enabled(&self, enabled: bool) {
        self.install_telemetry_enabled
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    /// Whether telemetry may be collected now: the telemetry setting of the
    /// latest deployment config synced from the manager, so a switch made while
    /// the deployment runs takes effect, or the installation's own setting before
    /// any config has been synced.
    async fn telemetry_enabled(&self, conn: &Connection) -> Result<bool> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SyncedSettings {
            stack_settings: Option<alien_core::StackSettings>,
        }
        let synced = read_json::<SyncedSettings>(conn, Self::KEY_DEPLOYMENT_CONFIG).await?;
        Ok(match synced.and_then(|config| config.stack_settings) {
            Some(settings) => settings.telemetry.is_enabled(),
            None => self
                .install_telemetry_enabled
                .load(std::sync::atomic::Ordering::Relaxed),
        })
    }

    /// Limit the telemetry that may wait to be sent while connected. `None`
    /// (the default) leaves the queue unbounded, as it always was.
    pub fn set_telemetry_queue_cap(&self, bytes: Option<i64>) {
        self.telemetry_queue_cap.store(
            bytes.unwrap_or(0).max(0),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    pub(crate) fn telemetry_queue_cap(&self) -> Option<i64> {
        match self
            .telemetry_queue_cap
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            0 => None,
            cap => Some(cap),
        }
    }

    fn queue_grew(&self, bytes: usize) {
        if let Some(queued) = self
            .queued_telemetry_bytes
            .lock()
            .expect("queue size")
            .as_mut()
        {
            *queued = queued.saturating_add(bytes as i64);
        }
    }

    fn queue_changed(&self) {
        *self.queued_telemetry_bytes.lock().expect("queue size") = None;
    }

    /// The Pods that have a saved log cursor.
    pub async fn pod_log_cursor_uids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query("SELECT DISTINCT pod_uid FROM pod_log_offsets", ())
            .await
            .into_alien_error()
            .context(database_error("Listing Pod log cursors"))?;
        let mut uids = std::collections::HashSet::new();
        while let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(database_error("Reading Pod log cursors"))?
        {
            uids.insert(
                row.get::<String>(0)
                    .into_alien_error()
                    .context(database_error("Decoding Pod log cursor"))?,
            );
        }
        Ok(uids)
    }

    /// Forget the log cursors of Pods that no longer exist, so the table does
    /// not grow with every Pod the cluster ever ran. Returns how many Pods'
    /// cursors were removed.
    pub async fn prune_pod_log_offsets(
        &self,
        live_pod_uids: &std::collections::HashSet<String>,
    ) -> Result<usize> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query("SELECT DISTINCT pod_uid FROM pod_log_offsets", ())
            .await
            .into_alien_error()
            .context(database_error("Listing Pod log cursors"))?;
        let mut gone = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(database_error("Reading Pod log cursors"))?
        {
            let uid: String = row
                .get(0)
                .into_alien_error()
                .context(database_error("Decoding Pod log cursor"))?;
            if !live_pod_uids.contains(&uid) {
                gone.push(uid);
            }
        }
        drop(rows);
        for uid in &gone {
            conn.execute(
                "DELETE FROM pod_log_offsets WHERE pod_uid = ?",
                (uid.clone(),),
            )
            .await
            .into_alien_error()
            .context(database_error("Removing Pod log cursors"))?;
        }
        Ok(gone.len())
    }

    /// Return the cursor for one container incarnation. Pod UID prevents a
    /// replacement Pod with the same name from inheriting an old cursor.
    pub async fn get_pod_log_offset(
        &self,
        pod_uid: &str,
        container: &str,
        restart_count: i32,
    ) -> Result<Option<PodLogOffset>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT timestamp, ordinal FROM pod_log_offsets WHERE pod_uid = ? AND container = ? AND restart_count = ?",
                (pod_uid.to_string(), container.to_string(), i64::from(restart_count)),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read Pod log cursor".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch Pod log cursor".to_string(),
            })?
        else {
            return Ok(None);
        };
        Ok(Some(PodLogOffset {
            timestamp: row
                .get(0)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to decode Pod log cursor timestamp".to_string(),
                })?,
            ordinal: row
                .get(1)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to decode Pod log cursor ordinal".to_string(),
                })?,
        }))
    }

    /// Save a cursor without queuing any records (a read that went through
    /// pages with nothing new).
    pub async fn save_pod_log_offset(
        &self,
        pod_uid: &str,
        container: &str,
        restart_count: i32,
        offset: &PodLogOffset,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO pod_log_offsets (pod_uid, container, restart_count, timestamp, ordinal) VALUES (?, ?, ?, ?, ?) ON CONFLICT(pod_uid, container, restart_count) DO UPDATE SET timestamp = excluded.timestamp, ordinal = excluded.ordinal",
            (
                pod_uid.to_string(),
                container.to_string(),
                i64::from(restart_count),
                offset.timestamp.clone(),
                offset.ordinal,
            ),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to save Pod log cursor".to_string(),
        })?;
        Ok(())
    }

    /// Forget one saved cursor (a journal cursor that the journal no longer accepts).
    pub async fn delete_pod_log_offset(
        &self,
        pod_uid: &str,
        container: &str,
        restart_count: i32,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "DELETE FROM pod_log_offsets WHERE pod_uid = ? AND container = ? AND restart_count = ?",
            (
                pod_uid.to_string(),
                container.to_string(),
                i64::from(restart_count),
            ),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to delete Pod log cursor".to_string(),
        })?;
        Ok(())
    }

    /// Return the durable lower bound for a Pod-log handoff. A new installation
    /// starts at Pod creation time; an observed legacy collector advances the
    /// lower bound before it disappears. The marker survives Operator restarts.
    pub async fn pod_log_cutover_at(&self, scope: &str, initial: &str) -> Result<String> {
        let conn = self.conn.lock().await;
        let key = format!("pod_log_cutover_at:{scope}");
        conn.execute(
            "INSERT OR IGNORE INTO state (key, value, updated_at) VALUES (?, ?, datetime('now'))",
            (key.clone(), initial),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to record Pod log collector handoff".to_string(),
        })?;
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = ?", (key,))
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read Pod log collector handoff".to_string(),
            })?;
        let row = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch Pod log collector handoff".to_string(),
            })?
            .ok_or_else(|| {
                alien_error::AlienError::new(ErrorData::DatabaseError {
                    message: "Pod log collector handoff row is missing".to_string(),
                })
            })?;
        row.get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to decode Pod log collector handoff".to_string(),
            })
    }

    /// Start a handoff at the first observation of a previous collector.
    /// Further discovery passes and Operator restarts retain that earlier
    /// timestamp, so shutdown latency cannot create a missing interval.
    pub async fn observe_legacy_pod_log_collector(
        &self,
        scope: &str,
        observed_at: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute("BEGIN IMMEDIATE", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to begin Pod log collector handoff".to_string(),
            })?;
        let result = async {
            let active_key = format!("pod_log_legacy_active:{scope}");
            let mut rows = conn
                .query("SELECT value FROM state WHERE key = ?", (active_key.clone(),))
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to read previous Pod log collector state".to_string(),
                })?;
            let already_active = match rows.next().await.into_alien_error().context(
                ErrorData::DatabaseError {
                    message: "Failed to fetch previous Pod log collector state".to_string(),
                },
            )? {
                Some(row) => {
                    let value: String = row.get(0).into_alien_error().context(
                        ErrorData::DatabaseError {
                            message: "Failed to decode previous Pod log collector state".to_string(),
                        },
                    )?;
                    value == "true"
                }
                None => false,
            };
            if !already_active {
                let cutover_key = format!("pod_log_cutover_at:{scope}");
                conn.execute(
                    "INSERT INTO state (key, value, updated_at) VALUES (?, ?, datetime('now')) ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (cutover_key, observed_at),
                )
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to record Pod log collector handoff start".to_string(),
                })?;
                conn.execute(
                    "INSERT INTO state (key, value, updated_at) VALUES (?, 'true', datetime('now')) ON CONFLICT(key) DO UPDATE SET value = 'true', updated_at = excluded.updated_at",
                    (active_key,),
                )
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to mark previous Pod log collector active".to_string(),
                })?;
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let _ = conn.execute("ROLLBACK", ()).await;
            return Err(error);
        }
        conn.execute("COMMIT", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to commit Pod log collector handoff".to_string(),
            })?;
        Ok(())
    }

    /// Allow a later rollback to start a new handoff when its old collector
    /// returns. If this write is interrupted, replay starts earlier rather
    /// than dropping lines.
    pub async fn mark_legacy_pod_log_collector_gone(&self, scope: &str) -> Result<()> {
        let conn = self.conn.lock().await;
        let key = format!("pod_log_legacy_active:{scope}");
        conn.execute(
            "UPDATE state SET value = 'false', updated_at = datetime('now') WHERE key = ? AND value = 'true'",
            (key,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to finish Pod log collector handoff".to_string(),
        })?;
        Ok(())
    }

    /// Commit a telemetry batch and its cursor together. If the local queue is
    /// full, the reader closes its API stream and resumes from this cursor
    /// after forwarding drains the queue.
    pub async fn store_pod_log_batch(
        &self,
        pod_uid: &str,
        container: &str,
        restart_count: i32,
        offset: &PodLogOffset,
        data: &[u8],
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        Self::ensure_telemetry_writable(&conn).await?;
        if !self.telemetry_enabled(&conn).await? {
            // Telemetry is off: the batch is dropped, and the cursor moves past it so
            // logs written while it was off are not collected when it is turned on.
            conn.execute(
                POD_LOG_OFFSET_UPSERT,
                (
                    pod_uid.to_string(),
                    container.to_string(),
                    i64::from(restart_count),
                    offset.timestamp.clone(),
                    offset.ordinal,
                ),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to save Pod log cursor".to_string(),
            })?;
            return Ok(());
        }
        conn.execute("BEGIN IMMEDIATE", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to begin Pod log batch".to_string(),
            })?;
        let result = async {
            let mut rows = conn
                .query("SELECT COALESCE(SUM(length(data)), 0) FROM telemetry WHERE type = 'logs'", ())
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to measure queued logs".to_string(),
                })?;
            let row = rows.next().await.into_alien_error().context(ErrorData::DatabaseError {
                message: "Failed to fetch queued log size".to_string(),
            })?.ok_or_else(|| alien_error::AlienError::new(ErrorData::DatabaseError {
                message: "Queued log size query returned no row".to_string(),
            }))?;
            let queued_bytes: i64 = row.get(0).into_alien_error().context(ErrorData::DatabaseError {
                message: "Failed to decode queued log size".to_string(),
            })?;
            if queued_bytes.saturating_add(data.len() as i64) > MAX_QUEUED_POD_LOG_BYTES {
                return Err(alien_error::AlienError::new(ErrorData::PodLogBufferFull {
                    limit_bytes: MAX_QUEUED_POD_LOG_BYTES,
                }));
            }
            conn.execute(
                "INSERT INTO telemetry (type, data, created_at) VALUES ('logs', ?, datetime('now'))",
                (data.to_vec(),),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to queue Pod logs".to_string(),
            })?;
                        conn.execute(
                POD_LOG_OFFSET_UPSERT,
                (
                    pod_uid.to_string(),
                    container.to_string(),
                    i64::from(restart_count),
                    offset.timestamp.clone(),
                    offset.ordinal,
                ),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to save Pod log cursor".to_string(),
            })?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let _ = conn.execute("ROLLBACK", ()).await;
            return Err(error);
        }
        conn.execute("COMMIT", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to commit Pod log batch".to_string(),
            })?;
        // Only a committed batch changes the queue; the measured size grows by it
        // instead of being forgotten, so the table is not summed again per insert.
        self.queue_grew(data.len());
        Ok(())
    }

    /// Get pending telemetry to push
    pub async fn get_pending_telemetry(&self, limit: u32) -> Result<Vec<(i64, String, Vec<u8>)>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT id, type, data FROM telemetry ORDER BY created_at LIMIT ?",
                (limit as i64,),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query telemetry".to_string(),
            })?;

        let mut results = Vec::new();
        while let Some(row) =
            rows.next()
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to fetch telemetry row".to_string(),
                })?
        {
            let id: i64 = row
                .get(0)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to read telemetry id".to_string(),
                })?;
            let telemetry_type: String =
                row.get(1)
                    .into_alien_error()
                    .context(ErrorData::DatabaseError {
                        message: "Failed to read telemetry type".to_string(),
                    })?;
            let data: Vec<u8> =
                row.get(2)
                    .into_alien_error()
                    .context(ErrorData::DatabaseError {
                        message: "Failed to read telemetry data".to_string(),
                    })?;

            results.push((id, telemetry_type, data));
        }

        Ok(results)
    }

    /// Delete telemetry after successful push
    pub async fn delete_telemetry(&self, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        let conn = self.conn.lock().await;
        self.queue_changed();

        for id in ids {
            conn.execute("DELETE FROM telemetry WHERE id = ?", (*id,))
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to delete telemetry".to_string(),
                })?;
        }

        Ok(())
    }

    // =========================================================================
    // Initialization Data
    // =========================================================================

    /// Get deployment ID from initialization
    pub async fn get_deployment_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().await;
        Self::get_deployment_id_locked(&conn).await
    }

    async fn get_deployment_id_locked(conn: &Connection) -> Result<Option<String>> {
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'deployment_id'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query deployment_id".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch deployment_id row".to_string(),
            })? {
            Some(row) => {
                let deployment_id: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read deployment_id value".to_string(),
                        })?;
                Ok(Some(deployment_id))
            }
            None => Ok(None),
        }
    }

    /// Set deployment ID from initialization
    pub async fn set_deployment_id(&self, deployment_id: &str) -> Result<()> {
        let conn = self.conn.lock().await;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('deployment_id', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (deployment_id.to_string(),),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set deployment_id".to_string(),
        })?;

        Ok(())
    }

    /// Persist every durable value returned by first-time initialization in one
    /// SQLite statement. When the manager returns a replacement credential, a
    /// restart must never observe its deployment ID without that credential.
    /// Admin-token initialization returns no replacement and keeps using the
    /// externally configured credential, so only its ID and optional state are
    /// written here.
    pub async fn persist_initialized_identity(
        &self,
        deployment_id: &str,
        deployment_state: Option<&DeploymentState>,
        sync_token: Option<&str>,
    ) -> Result<()> {
        let deployment_state = deployment_state
            .map(serde_json::to_string)
            .transpose()
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to serialize initialized deployment_state".to_string(),
            })?;
        let conn = self.conn.lock().await;
        let result = match (deployment_state, sync_token) {
            (Some(deployment_state), Some(sync_token)) => conn
                .execute(
                    "INSERT INTO state (key, value, updated_at) VALUES
                     ('deployment_id', ?1, datetime('now')),
                     ('deployment_state', ?2, datetime('now')),
                     ('sync_token', ?3, datetime('now'))
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (
                        deployment_id.to_string(),
                        deployment_state,
                        sync_token.to_string(),
                    ),
                )
                .await,
            (Some(deployment_state), None) => conn
                .execute(
                    "INSERT INTO state (key, value, updated_at) VALUES
                     ('deployment_id', ?1, datetime('now')),
                     ('deployment_state', ?2, datetime('now'))
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (deployment_id.to_string(), deployment_state),
                )
                .await,
            (None, Some(sync_token)) => conn
                .execute(
                    "INSERT INTO state (key, value, updated_at) VALUES
                     ('deployment_id', ?1, datetime('now')),
                     ('sync_token', ?2, datetime('now'))
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (deployment_id.to_string(), sync_token.to_string()),
                )
                .await,
            (None, None) => conn
                .execute(
                    "INSERT INTO state (key, value, updated_at) VALUES
                     ('deployment_id', ?1, datetime('now'))
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
                    (deployment_id.to_string(),),
                )
                .await,
        };
        result
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to atomically persist initialized identity".to_string(),
            })?;
        Ok(())
    }

    /// Load the durable pull-executor session and its current operation claim.
    pub async fn get_sync_execution(&self) -> Result<Option<DurableSyncExecution>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'sync_execution'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query sync_execution".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch sync_execution row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read sync_execution value".to_string(),
            })?;
        if let Ok(execution) = serde_json::from_str::<DurableSyncExecution>(&value) {
            return Ok(Some(execution));
        }
        // Upgrade the tuple written by claim-aware Operators before targets
        // were persisted atomically with their claim.
        let (session, claim): (String, Option<SyncExecutionClaim>) = serde_json::from_str(&value)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to parse sync_execution".to_string(),
            })?;
        Ok(Some(DurableSyncExecution {
            session,
            claim,
            target: None,
        }))
    }

    /// Persist the pull-executor claim before accepting its associated target.
    pub async fn set_sync_execution(
        &self,
        session: &str,
        claim: Option<&SyncExecutionClaim>,
        target: Option<&TargetDeployment>,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        let value = serde_json::to_string(&DurableSyncExecution {
            session: session.to_string(),
            claim: claim.cloned(),
            target: target.cloned(),
        })
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to serialize sync_execution".to_string(),
        })?;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('sync_execution', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (value,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set sync_execution".to_string(),
        })?;
        Ok(())
    }

    /// Get the deployment-scoped sync token returned by initialization.
    pub async fn get_sync_token(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'sync_token'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query sync_token".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch sync_token row".to_string(),
            })? {
            Some(row) => {
                let sync_token: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read sync_token value".to_string(),
                        })?;
                Ok(Some(sync_token))
            }
            None => Ok(None),
        }
    }

    /// The secret an enrolled Operator gives its command-enabled Workers as
    /// `ALIEN_COMMANDS_TOKEN`. Worker runtimes that predate capability files
    /// accept a command push only with this bearer. It is random, kept here,
    /// and grants nothing at the manager. Created once and then reused, so a
    /// rollout does not change it.
    pub async fn worker_push_secret(&self) -> Result<String> {
        let mut random = [0u8; 32];
        getrandom::fill(&mut random).map_err(|_| {
            AlienError::new(ErrorData::DatabaseError {
                message: "Cannot generate the Worker push secret".to_string(),
            })
        })?;
        let candidate = format!(
            "ax_push_v1_{}",
            random
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('worker_push_secret', ?, datetime('now'))
             ON CONFLICT(key) DO NOTHING",
            (candidate,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to store worker_push_secret".to_string(),
        })?;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'worker_push_secret'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query worker_push_secret".to_string(),
            })?;
        let row = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch worker_push_secret row".to_string(),
            })?
            .ok_or_else(|| {
                AlienError::new(ErrorData::DatabaseError {
                    message: "worker_push_secret was not stored".to_string(),
                })
            })?;
        row.get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read worker_push_secret value".to_string(),
            })
    }

    /// Persist the deployment-scoped sync token returned by initialization.
    pub async fn set_sync_token(&self, token: &str) -> Result<()> {
        let conn = self.conn.lock().await;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('sync_token', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (token.to_string(),),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set sync_token".to_string(),
        })?;

        Ok(())
    }

    /// Monotonic credential revision. Older manifests must not restore a revoked token.
    pub async fn get_sync_token_revision(&self) -> Result<u64> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'sync_token_revision'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query sync token revision".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read sync token revision".to_string(),
            })?
        else {
            return Ok(0);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Invalid sync token revision value".to_string(),
            })?;
        value
            .parse()
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Invalid stored sync token revision".to_string(),
            })
    }

    /// One statement replaces the credential and its revision atomically in the encrypted DB.
    pub async fn rotate_sync_token(&self, token: &str, revision: u64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES
             ('sync_token', ?, datetime('now')), ('sync_token_revision', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (token.to_string(), revision.to_string()),
        ).await.into_alien_error().context(ErrorData::DatabaseError {
            message: "Failed to persist rotated sync token".to_string(),
        })?;
        Ok(())
    }

    /// The key that digests of secret values are computed with.
    ///
    /// Created on the first start and never rotated, so the checksums kept in
    /// the deployment's saved state still match after a restart. It lives in
    /// the encrypted database and is never logged.
    pub async fn load_or_create_digest_key(&self) -> Result<[u8; 32]> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('secrets_digest_key', ?, datetime('now'))
             ON CONFLICT(key) DO NOTHING",
            (alien_deployment::persisted_digest_key::encode_digest_key(
                &alien_deployment::persisted_digest_key::generate_digest_key(),
            ),),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to create the secrets digest key".to_string(),
        })?;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'secrets_digest_key'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query the secrets digest key".to_string(),
            })?;
        let row = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch the secrets digest key row".to_string(),
            })?
            .ok_or_else(|| {
                alien_error::AlienError::new(ErrorData::DatabaseError {
                    message: "The secrets digest key was not stored".to_string(),
                })
            })?;
        let stored: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read the secrets digest key".to_string(),
            })?;
        alien_deployment::persisted_digest_key::decode_digest_key(&stored).map_err(|_| {
            alien_error::AlienError::new(ErrorData::DatabaseError {
                message: "The stored secrets digest key is damaged".to_string(),
            })
        })
    }

    /// Uses the stored digest key for this process, unless the embedder
    /// already set one.
    pub async fn install_digest_key(&self) -> Result<()> {
        alien_deployment::set_secrets_digest_key_if_unset(self.load_or_create_digest_key().await?);
        Ok(())
    }

    /// Get the commands URL used by the operator relay and app-owned receivers.
    pub async fn get_commands_url(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'commands_url'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query commands_url".to_string(),
            })?;

        match rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch commands_url row".to_string(),
            })? {
            Some(row) => {
                let url: String =
                    row.get(0)
                        .into_alien_error()
                        .context(ErrorData::DatabaseError {
                            message: "Failed to read commands_url value".to_string(),
                        })?;
                Ok(Some(url))
            }
            None => Ok(None),
        }
    }

    /// Sequence of the last air-gapped bundle target applied.
    pub async fn get_airgap_sequence(&self) -> Result<Option<u64>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query("SELECT value FROM state WHERE key = 'airgap_sequence'", ())
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query airgap_sequence".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch airgap_sequence row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read airgap_sequence".to_string(),
            })?;
        value
            .parse()
            .map(Some)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: format!("Stored airgap_sequence '{value}' is not a number"),
            })
    }

    /// Buffered telemetry with an ID above `after`, oldest first. Air-gapped
    /// deployments export it for the vendor instead of pushing it.
    pub async fn telemetry_after(
        &self,
        after: i64,
        limit: u32,
    ) -> Result<Vec<(i64, String, Vec<u8>)>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT id, type, data FROM telemetry WHERE id > ? ORDER BY id LIMIT ?",
                (after, limit as i64),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query telemetry".to_string(),
            })?;
        let mut results = Vec::new();
        while let Some(row) =
            rows.next()
                .await
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to fetch telemetry row".to_string(),
                })?
        {
            let read_failed = || ErrorData::DatabaseError {
                message: "Failed to read a telemetry row".to_string(),
            };
            let id: i64 = row.get(0).into_alien_error().context(read_failed())?;
            let telemetry_type: String = row.get(1).into_alien_error().context(read_failed())?;
            let data: Vec<u8> = row.get(2).into_alien_error().context(read_failed())?;
            results.push((id, telemetry_type, data));
        }
        Ok(results)
    }

    /// Delete buffered telemetry up to and including `through`, once the
    /// vendor has acknowledged receiving it.
    pub async fn delete_telemetry_through(&self, through: i64) -> Result<u64> {
        let conn = self.conn.lock().await;
        self.queue_changed();
        conn.execute("DELETE FROM telemetry WHERE id <= ?", (through,))
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to delete acknowledged telemetry".to_string(),
            })
    }

    /// Keep the telemetry buffer under `max_bytes` by dropping the oldest
    /// batches. Returns how many were dropped; the total is recorded so the
    /// vendor learns about the gap.
    pub async fn prune_telemetry(&self, max_bytes: u64) -> Result<u64> {
        let conn = self.conn.lock().await;
        let db_failed = |message: &str| ErrorData::DatabaseError {
            message: message.to_string(),
        };
        // Oldest first: drop just enough to get under the limit.
        let mut rows = conn
            .query("SELECT id, LENGTH(data) FROM telemetry ORDER BY id", ())
            .await
            .into_alien_error()
            .context(db_failed("Failed to size the telemetry buffer"))?;
        let mut sizes: Vec<(i64, u64)> = Vec::new();
        while let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(db_failed("Failed to size the telemetry buffer"))?
        {
            let id: i64 = row
                .get(0)
                .into_alien_error()
                .context(db_failed("Failed to read a telemetry id"))?;
            let size: i64 = row
                .get(1)
                .into_alien_error()
                .context(db_failed("Failed to read a telemetry size"))?;
            sizes.push((id, size as u64));
        }
        drop(rows);
        let mut total: u64 = sizes.iter().map(|(_, size)| size).sum();
        let mut through = None;
        let mut dropped = 0u64;
        for (id, size) in &sizes {
            if total <= max_bytes {
                break;
            }
            total -= size;
            through = Some(*id);
            dropped += 1;
        }
        if let Some(through) = through {
            self.queue_changed();
            conn.execute("DELETE FROM telemetry WHERE id <= ?", (through,))
                .await
                .into_alien_error()
                .context(db_failed("Failed to drop old telemetry"))?;
        }
        if dropped > 0 {
            conn.execute(
                "INSERT INTO state (key, value, updated_at) VALUES ('airgap_telemetry_dropped', ?, datetime('now'))
                 ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(state.value AS INTEGER) + CAST(excluded.value AS INTEGER) AS TEXT), updated_at = excluded.updated_at",
                (dropped.to_string(),),
            )
            .await
            .into_alien_error()
            .context(db_failed("Failed to record dropped telemetry"))?;
        }
        Ok(dropped)
    }

    /// Telemetry batches dropped to stay under the buffer limit, in total.
    pub async fn airgap_telemetry_dropped(&self) -> Result<u64> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'airgap_telemetry_dropped'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read dropped telemetry".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read dropped telemetry".to_string(),
            })?
        else {
            return Ok(0);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read dropped telemetry".to_string(),
            })?;
        value
            .parse()
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: format!("Stored dropped telemetry count '{value}' is not a number"),
            })
    }

    /// Record the sequence of the air-gapped bundle target just applied.
    pub async fn set_airgap_sequence(&self, sequence: u64) -> Result<()> {
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('airgap_sequence', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (sequence.to_string(),),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set airgap_sequence".to_string(),
        })?;
        Ok(())
    }

    /// What this protected Operator accepted: the install's ledger and the
    /// signer chain. `None` before it accepted anything.
    pub async fn get_signing_trust(&self) -> Result<Option<crate::protected::OperatorTrust>> {
        let conn = self.conn.lock().await;
        read_json(&conn, SIGNING_LEDGER_KEY).await
    }

    /// Store `accepted`. The stored ledger only rises: each entry keeps the
    /// higher of what was stored and `accepted`, and a fork is an error.
    pub async fn set_signing_trust(
        &self,
        accepted: &crate::protected::OperatorTrust,
    ) -> Result<()> {
        let conn = self.conn.lock().await;
        let mut merged = accepted.clone();
        let stored: Option<crate::protected::OperatorTrust> =
            read_json(&conn, SIGNING_LEDGER_KEY).await?;
        if let Some(stored) = stored {
            merged.ledger.merge(&stored.ledger).context(database_error(
                "the stored ledger forks from the one being written",
            ))?;
            if stored.signer_lists.len() > merged.signer_lists.len() {
                merged.signer_lists = stored.signer_lists;
            }
        }
        write_json(&conn, SIGNING_LEDGER_KEY, &merged).await
    }

    /// Set the commands URL from the manager's sync response.
    pub async fn set_commands_url(&self, url: &str) -> Result<()> {
        let conn = self.conn.lock().await;

        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('commands_url', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (url.to_string(),),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set commands_url".to_string(),
        })?;

        Ok(())
    }

    /// Get the target operations-bundle set from the manager's last sync
    /// response, so a restart doesn't lose it for a full extra tick.
    pub async fn get_target_operations_bundle_set(
        &self,
    ) -> Result<Option<alien_core::sync::TargetOperationsBundleSet>> {
        let conn = self.conn.lock().await;

        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'target_operations_bundle_set'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to query target_operations_bundle_set".to_string(),
            })?;

        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch target_operations_bundle_set row".to_string(),
            })?
        else {
            return Ok(None);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read target_operations_bundle_set value".to_string(),
            })?;
        let target =
            serde_json::from_str(&value)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to parse target_operations_bundle_set".to_string(),
                })?;
        Ok(Some(target))
    }

    /// Set the target operations-bundle set from the manager's sync response.
    pub async fn set_target_operations_bundle_set(
        &self,
        target: &alien_core::sync::TargetOperationsBundleSet,
    ) -> Result<()> {
        let conn = self.conn.lock().await;

        let value =
            serde_json::to_string(target)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize target_operations_bundle_set".to_string(),
                })?;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('target_operations_bundle_set', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (value,),
        )
        .await
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to set target_operations_bundle_set".to_string(),
        })?;

        Ok(())
    }

    /// Persist desired containers in the encrypted Operator database. `None`
    /// means an older manager; an empty set is an authoritative deletion.
    pub async fn get_target_dynamic_containers(
        &self,
    ) -> Result<Option<Vec<alien_core::sync::TargetDynamicContainer>>> {
        let conn = self.conn.lock().await;
        let mut rows = conn
            .query(
                "SELECT value FROM state WHERE key = 'target_dynamic_containers'",
                (),
            )
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to read dynamic container target".to_string(),
            })?;
        let Some(row) = rows
            .next()
            .await
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to fetch dynamic container target".to_string(),
            })?
        else {
            return Ok(None);
        };
        let value: String = row
            .get(0)
            .into_alien_error()
            .context(ErrorData::DatabaseError {
                message: "Failed to decode dynamic container target".to_string(),
            })?;
        let target =
            serde_json::from_str(&value)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to parse dynamic container target".to_string(),
                })?;
        Ok(Some(target))
    }

    pub async fn set_target_dynamic_containers(
        &self,
        target: &[alien_core::sync::TargetDynamicContainer],
    ) -> Result<()> {
        let value =
            serde_json::to_string(target)
                .into_alien_error()
                .context(ErrorData::DatabaseError {
                    message: "Failed to serialize dynamic container target".to_string(),
                })?;
        let conn = self.conn.lock().await;
        conn.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('target_dynamic_containers', ?, datetime('now'))
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
            (value,),
        ).await.into_alien_error().context(ErrorData::DatabaseError {
            message: "Failed to persist dynamic container target".to_string(),
        })?;
        Ok(())
    }
}

fn approval_from_row(row: &turso::Row) -> Result<Approval> {
    let id: String = row
        .get(0)
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to read approval id".to_string(),
        })?;
    let release_info_json: Option<String> = row.get(1).ok();
    let config_json: String = row
        .get(2)
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to read approval deployment_config".to_string(),
        })?;
    let status_str: String = row.get(3).unwrap_or_else(|_| "pending".to_string());
    let reason: Option<String> = row.get(4).ok();
    let created_at: String = row
        .get(5)
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to read approval created_at".to_string(),
        })?;
    let decided_at: Option<String> = row.get(6).ok();
    let decided_by: Option<String> = row.get(7).ok();

    let release_info = release_info_json
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to parse approval release_info".to_string(),
        })?;
    let deployment_config = serde_json::from_str(&config_json)
        .into_alien_error()
        .context(ErrorData::DatabaseError {
            message: "Failed to parse approval deployment_config".to_string(),
        })?;

    Ok(Approval {
        id,
        release_info,
        deployment_config,
        status: ApprovalStatus::from_str(&status_str),
        reason,
        created_at,
        decided_at,
        decided_by,
    })
}

#[cfg(test)]
mod tests {
    use super::{OperatorDb, PodLogOffset};
    use alien_core::{
        sync::{SyncExecutionClaim, TargetDeployment},
        Container, ContainerCode, Platform, ResourceSpec, ResourceStatus, StackResourceState,
        StackState,
    };

    const TEST_ENCRYPTION_KEY: &str =
        "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn settled_state(target: Option<&str>) -> alien_core::DeploymentState {
        let release = |id: &str| alien_core::ReleaseInfo {
            release_id: Some(id.to_string()),
            version: None,
            description: None,
            stack: alien_core::Stack::new("finish".to_string()).build(),
            signed: None,
            signer_lists: Vec::new(),
        };
        alien_core::DeploymentState {
            platform: alien_core::Platform::Test,
            status: alien_core::DeploymentStatus::Running,
            current_release: Some(release("rel_installed")),
            target_release: target.map(release),
            stack_state: None,
            error: None,
            environment_info: None,
            runtime_metadata: None,
            retry_requested: false,
            protocol_version: alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION,
        }
    }

    fn heartbeat_state() -> alien_core::DeploymentState {
        let mut state = settled_state(None);
        state.platform = Platform::Kubernetes;
        let mut stack = StackState::with_resource_prefix(Platform::Kubernetes, "site".to_string());
        for id in ["web", "worker"] {
            let container = Container::new(id.to_string())
                .code(ContainerCode::Image {
                    image: "example:latest".to_string(),
                })
                .permissions("container".to_string())
                .cpu(ResourceSpec {
                    min: "100m".to_string(),
                    desired: "100m".to_string(),
                })
                .memory(ResourceSpec {
                    min: "128Mi".to_string(),
                    desired: "128Mi".to_string(),
                })
                .build();
            let mut resource = StackResourceState::new_pending(
                "container".to_string(),
                alien_core::Resource::new(container),
                None,
                vec![],
            );
            resource.status = ResourceStatus::Running;
            resource.internal_state = Some(serde_json::json!({
                "type": "KubernetesContainerController", "namespace": "site",
                "workloadName": id, "isStateful": false
            }));
            stack.resources.insert(id.to_string(), resource);
        }
        state.stack_state = Some(stack);
        state
    }

    fn container_heartbeat(id: &str) -> alien_core::ResourceHeartbeat {
        serde_json::from_value(serde_json::json!({
            "deploymentId": "dep_1", "resourceId": id, "resourceType": "container",
            "controllerPlatform": "kubernetes", "backend": "kubernetes", "observedAt": "2026-01-01T00:00:00Z",
            "data": {"resourceType": "container", "data": {"backend": "kubernetes", "namespace": "site", "name": id,
            "workloadKind": "deployment", "status": {"health": "healthy", "lifecycle": "running", "stale": false, "partial": false, "collectionIssues": []},
            "replicas": {"desired": 7, "current": 7, "ready": 7, "available": 7, "updated": 7}, "pods": [], "events": []}}, "raw": []
        })).unwrap()
    }

    #[tokio::test]
    async fn maintenance_heartbeats_prune_removed_resources() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let mut state = heartbeat_state();
        db.set_deployment_state(&state).await.unwrap();
        let web = container_heartbeat("web");
        let worker = container_heartbeat("worker");
        db.set_pending_heartbeats(&[web.clone(), worker.clone()])
            .await
            .unwrap();

        db.set_pending_heartbeats(&[worker.clone()]).await.unwrap();
        assert_eq!(
            db.get_pending_heartbeats().await.unwrap(),
            vec![web.clone(), worker.clone()]
        );

        // A release removes web; the next step only observes worker.
        state.stack_state.as_mut().unwrap().resources.remove("web");
        db.set_deployment_state(&state).await.unwrap();
        db.set_pending_heartbeats(&[worker.clone()]).await.unwrap();
        assert_eq!(
            db.get_pending_heartbeats().await.unwrap(),
            vec![worker.clone()]
        );

        // An old collector cannot put the removed resource back.
        db.set_pending_heartbeats(&[web]).await.unwrap();
        assert_eq!(db.get_pending_heartbeats().await.unwrap(), vec![worker]);
        state.stack_state.as_mut().unwrap().resources.clear();
        db.set_deployment_state(&state).await.unwrap();
        db.set_pending_heartbeats(&[]).await.unwrap();
        assert!(db.get_pending_heartbeats().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn maintenance_heartbeats_preserve_newer_passive_observations() {
        let temp = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(
            &temp.path().to_string_lossy(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        )
        .await
        .unwrap();
        db.set_deployment_state(&heartbeat_state()).await.unwrap();
        let mut recent = container_heartbeat("web");
        recent.observed_at = chrono::Utc::now();
        let mut stale = recent.clone();
        stale.observed_at -= chrono::Duration::seconds(10);
        db.set_pending_heartbeats(&[recent.clone()]).await.unwrap();
        db.set_pending_heartbeats(&[stale, container_heartbeat("worker")])
            .await
            .unwrap();
        let pending = db.get_pending_heartbeats().await.unwrap();
        assert_eq!(pending.len(), 2);
        assert_eq!(
            pending
                .iter()
                .find(|h| h.resource_id == "web")
                .unwrap()
                .observed_at,
            recent.observed_at
        );
    }

    #[tokio::test]
    async fn passive_heartbeats_survive_repeated_maintenance_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let mut state = heartbeat_state();
        db.set_deployment_state(&state).await.unwrap();
        let mut accepted = 0;
        // Twenty collection intervals (ten minutes), with a checkpoint between
        // every snapshot and merge. No timing or scheduler luck is involved.
        for tick in 0..20 {
            let snapshot = db.get_deployment_state().await.unwrap().unwrap();
            state.target_release = if tick % 2 == 0 {
                state.current_release.clone()
            } else {
                None
            };
            state
                .stack_state
                .as_mut()
                .unwrap()
                .resources
                .get_mut("worker")
                .unwrap()
                .retry_attempt = tick;
            db.set_deployment_state(&state).await.unwrap();
            let mut heartbeat = container_heartbeat("web");
            heartbeat.observed_at += chrono::Duration::seconds(i64::from(tick) * 30);
            if db
                .merge_pending_heartbeats_if_state_matches(&snapshot, &[heartbeat.clone()])
                .await
                .unwrap()
            {
                accepted += 1;
                assert_eq!(db.get_pending_heartbeats().await.unwrap(), vec![heartbeat]);
            }
        }
        assert_eq!(
            accepted, 20,
            "maintenance must not starve passive heartbeats"
        );
    }

    #[tokio::test]
    async fn passive_heartbeats_ignore_serialized_object_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let state = heartbeat_state();
        // A JSON value orders object keys differently from the state struct.
        let json = serde_json::to_string(&serde_json::to_value(&state).unwrap()).unwrap();
        db.conn.lock().await.execute("INSERT INTO state (key, value, updated_at) VALUES ('deployment_state', ?, datetime('now'))", (json,)).await.unwrap();
        let snapshot = db.get_deployment_state().await.unwrap().unwrap();
        let heartbeat = container_heartbeat("web");
        assert!(db
            .merge_pending_heartbeats_if_state_matches(&snapshot, &[heartbeat.clone()])
            .await
            .unwrap());
        assert_eq!(db.get_pending_heartbeats().await.unwrap(), vec![heartbeat]);
    }

    /// Put the retired `tunnel` field on every container in a saved value.
    fn add_retired_tunnel(value: &mut serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(map) => {
                let mut added = 0;
                if map.contains_key("cpu") && map.contains_key("code") {
                    map.insert("tunnel".into(), serde_json::json!({"port": 8080}));
                    added += 1;
                }
                added + map.values_mut().map(add_retired_tunnel).sum::<usize>()
            }
            serde_json::Value::Array(items) => items.iter_mut().map(add_retired_tunnel).sum(),
            _ => 0,
        }
    }

    #[tokio::test]
    async fn a_checkpoint_saved_with_a_container_tunnel_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let mut saved = serde_json::to_value(heartbeat_state()).unwrap();
        assert_eq!(add_retired_tunnel(&mut saved), 2, "{saved}");
        db.conn
            .lock()
            .await
            .execute(
                "INSERT INTO state (key, value, updated_at) VALUES ('deployment_state', ?, datetime('now'))",
                (saved.to_string(),),
            )
            .await
            .unwrap();
        let loaded = db
            .get_deployment_state()
            .await
            .expect("the old checkpoint is readable")
            .expect("checkpoint present");
        assert_eq!(loaded.stack_state.unwrap().resources.len(), 2);
    }

    #[tokio::test]
    async fn passive_heartbeats_reject_replaced_releases_and_workloads() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let original = heartbeat_state();
        let web = container_heartbeat("web");
        let worker = container_heartbeat("worker");
        for change in [
            "target",
            "release",
            "deleting",
            "prefix",
            "missing",
            "name",
            "namespace",
            "kind",
            "platform",
            "updating",
            "generation",
            "config",
        ] {
            let mut current = original.clone();
            match change {
                "target" => current.target_release = settled_state(Some("rel_new")).target_release,
                "release" => {
                    current.current_release.as_mut().unwrap().release_id =
                        Some("rel_new".to_string())
                }
                "deleting" => current.status = alien_core::DeploymentStatus::Deleting,
                "prefix" => {
                    current.stack_state.as_mut().unwrap().resource_prefix = "other".to_string()
                }
                "missing" => {
                    current
                        .stack_state
                        .as_mut()
                        .unwrap()
                        .resources
                        .remove("web");
                }
                _ => {
                    let resource = current
                        .stack_state
                        .as_mut()
                        .unwrap()
                        .resources
                        .get_mut("web")
                        .unwrap();
                    match change {
                        "name" => {
                            resource.internal_state.as_mut().unwrap()["workloadName"] =
                                "replacement".into()
                        }
                        "namespace" => {
                            resource.internal_state.as_mut().unwrap()["namespace"] = "other".into()
                        }
                        "kind" => {
                            resource.internal_state.as_mut().unwrap()["isStateful"] = true.into()
                        }
                        "platform" => {
                            resource.controller_platform = Some(alien_core::Platform::Aws)
                        }
                        "config" => {
                            let mut config = serde_json::to_value(&resource.config).unwrap();
                            config["code"]["image"] = "example:v2".into();
                            resource.config = serde_json::from_value(config).unwrap();
                        }
                        "generation" => {
                            resource.internal_state.as_mut().unwrap()["updateGeneration"] = 2.into()
                        }
                        "updating" => resource.status = alien_core::ResourceStatus::Updating,
                        _ => unreachable!(),
                    }
                }
            }
            db.set_deployment_state(&current).await.unwrap();
            db.conn
                .lock()
                .await
                .execute("DELETE FROM state WHERE key = 'pending_heartbeats'", ())
                .await
                .unwrap();
            let merged = db
                .merge_pending_heartbeats_if_state_matches(
                    &original,
                    &[web.clone(), worker.clone()],
                )
                .await
                .unwrap();
            let pending = db.get_pending_heartbeats().await.unwrap();
            if matches!(change, "target" | "release" | "deleting" | "prefix") {
                assert!(!merged, "{change}");
                assert!(pending.is_empty(), "{change}");
            } else {
                assert!(merged, "unchanged worker must still report: {change}");
                assert_eq!(pending, vec![worker.clone()], "{change}");
            }
        }
    }

    #[tokio::test]
    async fn passive_heartbeats_keep_newer_step_observations() {
        let dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let snapshot = heartbeat_state();
        db.set_deployment_state(&snapshot).await.unwrap();
        let old = container_heartbeat("web");
        let mut latest = old.clone();
        latest.observed_at += chrono::Duration::seconds(10);
        let worker = container_heartbeat("worker");
        db.set_pending_heartbeats(&[latest.clone(), worker.clone()])
            .await
            .unwrap();
        assert!(db
            .merge_pending_heartbeats_if_state_matches(&snapshot, &[old])
            .await
            .unwrap());
        assert_eq!(
            db.get_pending_heartbeats().await.unwrap(),
            vec![latest, worker]
        );
    }

    fn empty_config() -> alien_core::DeploymentConfig {
        alien_core::DeploymentConfig::builder()
            .stack_settings(Default::default())
            .environment_variables(alien_core::EnvironmentVariablesSnapshot {
                variables: Vec::new(),
                hash: String::new(),
                created_at: String::new(),
            })
            .allow_frozen_changes(false)
            .external_bindings(Default::default())
            .build()
    }

    fn config_with_telemetry(telemetry: alien_core::TelemetryMode) -> alien_core::DeploymentConfig {
        let mut config = empty_config();
        config.stack_settings.telemetry = telemetry;
        config
    }

    /// The latest synced telemetry setting decides what is stored, not the
    /// installation's: turning it off while running stops logs and traces, and
    /// the log cursor still moves so nothing written meanwhile is collected later.
    #[tokio::test]
    async fn synced_telemetry_setting_gates_what_is_stored() {
        let data_dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let offset = |ordinal| PodLogOffset {
            timestamp: "2026-01-01T00:00:00Z".to_string(),
            ordinal,
        };

        // Nothing synced yet: the installation's own setting applies.
        db.set_install_telemetry_enabled(false);
        db.store_telemetry("logs", b"before sync").await.unwrap();
        assert!(db.get_pending_telemetry(10).await.unwrap().is_empty());

        // The manager says on: it wins over an installation that started off.
        db.set_deployment_config(&config_with_telemetry(alien_core::TelemetryMode::Auto))
            .await
            .unwrap();
        db.store_telemetry("logs", b"on").await.unwrap();
        db.store_pod_log_batch("pod", "app", 0, &offset(1), b"on")
            .await
            .unwrap();
        assert_eq!(db.get_pending_telemetry(10).await.unwrap().len(), 2);

        // Switched off while running.
        db.set_deployment_config(&config_with_telemetry(alien_core::TelemetryMode::Off))
            .await
            .unwrap();
        db.store_telemetry("traces", b"off").await.unwrap();
        db.store_pod_log_batch("pod", "app", 0, &offset(2), b"off")
            .await
            .unwrap();
        assert_eq!(db.get_pending_telemetry(10).await.unwrap().len(), 2);
        let saved = db.get_pod_log_offset("pod", "app", 0).await.unwrap();
        assert_eq!(saved.map(|saved| saved.ordinal), Some(2));

        // And on again.
        db.set_deployment_config(&config_with_telemetry(alien_core::TelemetryMode::Auto))
            .await
            .unwrap();
        db.store_telemetry("logs", b"on again").await.unwrap();
        assert_eq!(db.get_pending_telemetry(10).await.unwrap().len(), 3);
    }

    /// Finishing a consumed target must not delete the config of a target the
    /// sync loop accepted after the deployment loop read the state.
    #[tokio::test]
    async fn finishing_a_target_keeps_the_config_of_a_newer_target() {
        let data_dir = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        let refreshed = settled_state(Some("rel_installed"));
        let settled = settled_state(None);

        // Nothing changed: the target is consumed and its config dropped.
        db.set_deployment_state(&refreshed).await.unwrap();
        db.set_deployment_config(&empty_config()).await.unwrap();
        assert!(db
            .finish_target_if_unchanged(&refreshed, &settled)
            .await
            .unwrap());
        assert!(db
            .get_deployment_state()
            .await
            .unwrap()
            .unwrap()
            .target_release
            .is_none());
        assert!(db.get_deployment_config().await.unwrap().is_none());

        // A newer target arrived meanwhile: its state and config stay.
        let newer = settled_state(Some("rel_newer"));
        db.set_deployment_state(&newer).await.unwrap();
        db.set_deployment_config(&empty_config()).await.unwrap();
        assert!(!db
            .finish_target_if_unchanged(&refreshed, &settled)
            .await
            .unwrap());
        assert_eq!(
            db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .target_release
                .and_then(|release| release.release_id)
                .as_deref(),
            Some("rel_newer")
        );
        assert!(db.get_deployment_config().await.unwrap().is_some());
    }

    #[tokio::test]
    async fn pod_log_handoff_survives_operator_restart() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let path = data_dir.path().to_str().unwrap();
        let initial = "1970-01-01T00:00:00Z";
        let observed = "2026-09-27T09:00:00Z";
        let later = "2026-09-27T09:05:00Z";
        let db = OperatorDb::new(path, TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        assert_eq!(
            db.pod_log_cutover_at("app=release", initial).await.unwrap(),
            initial
        );
        db.observe_legacy_pod_log_collector("app=release", observed)
            .await
            .expect("record old collector observation");
        db.observe_legacy_pod_log_collector("app=release", later)
            .await
            .expect("repeat old collector observation");
        drop(db);
        let reopened = OperatorDb::new(path, TEST_ENCRYPTION_KEY)
            .await
            .expect("reopen encrypted operator db");
        assert_eq!(
            reopened
                .pod_log_cutover_at("app=release", initial)
                .await
                .unwrap(),
            observed
        );
        reopened
            .observe_legacy_pod_log_collector("app=release", later)
            .await
            .expect("observation after restart");
        assert_eq!(
            reopened
                .pod_log_cutover_at("app=release", initial)
                .await
                .unwrap(),
            observed
        );
        reopened
            .mark_legacy_pod_log_collector_gone("app=release")
            .await
            .expect("finish handoff");
        reopened
            .observe_legacy_pod_log_collector("app=release", later)
            .await
            .expect("new handoff after rollback");
        assert_eq!(
            reopened
                .pod_log_cutover_at("app=release", initial)
                .await
                .unwrap(),
            later
        );
    }

    #[tokio::test]
    async fn cursors_of_pods_that_no_longer_exist_are_pruned() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let db = OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        let offset = PodLogOffset {
            timestamp: "2026-09-27T00:00:00.000000001Z".to_string(),
            ordinal: 1,
        };
        for uid in ["live", "gone"] {
            db.store_pod_log_batch(uid, "api", 0, &offset, b"line")
                .await
                .unwrap();
        }
        let live = ["live".to_string()].into();
        assert_eq!(db.prune_pod_log_offsets(&live).await.unwrap(), 1);
        assert!(db
            .get_pod_log_offset("live", "api", 0)
            .await
            .unwrap()
            .is_some());
        assert!(db
            .get_pod_log_offset("gone", "api", 0)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn pod_log_batches_grow_the_measured_queue_size_instead_of_forgetting_it() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let db = OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        db.store_telemetry_capped("logs", b"first", Some(1 << 20))
            .await
            .unwrap();
        assert_eq!(*db.queued_telemetry_bytes.lock().unwrap(), Some(5));
        let offset = PodLogOffset {
            timestamp: "2026-09-27T00:00:00.000000001Z".to_string(),
            ordinal: 1,
        };
        db.store_pod_log_batch("pod-uid", "api", 0, &offset, b"pod-line")
            .await
            .unwrap();
        assert_eq!(*db.queued_telemetry_bytes.lock().unwrap(), Some(13));
    }

    #[tokio::test]
    async fn pod_log_cursor_and_queued_batch_commit_together() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let db = OperatorDb::new(data_dir.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        let offset = PodLogOffset {
            timestamp: "2026-09-27T00:00:00.000000001Z".to_string(),
            ordinal: 2,
        };
        {
            let conn = db.conn.lock().await;
            conn.execute(
                "CREATE TRIGGER reject_pod_log_cursor BEFORE INSERT ON pod_log_offsets BEGIN SELECT RAISE(ABORT, 'forced cursor failure'); END",
                (),
            )
            .await
            .expect("install forced failure trigger");
        }
        db.store_pod_log_batch("pod-uid", "api", 0, &offset, b"otlp")
            .await
            .expect_err("failed cursor write must abort queue transaction");
        assert!(db
            .get_pending_telemetry(10)
            .await
            .expect("read queue")
            .is_empty());
        assert!(db
            .get_pod_log_offset("pod-uid", "api", 0)
            .await
            .expect("read cursor")
            .is_none());
        {
            let conn = db.conn.lock().await;
            conn.execute("DROP TRIGGER reject_pod_log_cursor", ())
                .await
                .expect("remove forced failure trigger");
        }
        db.store_pod_log_batch("pod-uid", "api", 0, &offset, b"otlp")
            .await
            .expect("queue Pod logs and cursor");
        assert_eq!(
            db.get_pending_telemetry(10)
                .await
                .expect("read queue")
                .len(),
            1
        );
        assert_eq!(
            db.get_pod_log_offset("pod-uid", "api", 0)
                .await
                .expect("read cursor"),
            Some(offset)
        );
    }

    #[tokio::test]
    async fn initial_identity_write_never_leaves_a_deployment_id_without_its_token() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let data_dir = data_dir.path().to_str().expect("data dir path is utf-8");
        let db = OperatorDb::new(data_dir, TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        {
            let conn = db.conn.lock().await;
            conn.execute(
                "CREATE TRIGGER reject_initial_sync_token
                 BEFORE INSERT ON state
                 WHEN NEW.key = 'sync_token'
                 BEGIN
                   SELECT RAISE(ABORT, 'forced sync-token failure');
                 END",
                (),
            )
            .await
            .expect("install forced failure trigger");
        }

        db.persist_initialized_identity("dep_new", None, Some("ax_dep_new"))
            .await
            .expect_err("the forced token failure must abort initialization persistence");
        assert_eq!(
            db.get_deployment_id().await.expect("read deployment id"),
            None,
            "the deployment ID row must roll back with the token row"
        );
        assert_eq!(db.get_sync_token().await.expect("read sync token"), None);

        {
            let conn = db.conn.lock().await;
            conn.execute("DROP TRIGGER reject_initial_sync_token", ())
                .await
                .expect("remove forced failure trigger");
        }
        db.persist_initialized_identity("dep_new", None, Some("ax_dep_new"))
            .await
            .expect("persist complete initialized identity");
        assert_eq!(
            db.get_deployment_id().await.expect("read deployment id"),
            Some("dep_new".to_string())
        );
        assert_eq!(
            db.get_sync_token().await.expect("read sync token"),
            Some("ax_dep_new".to_string())
        );
    }

    #[tokio::test]
    async fn sync_token_persists_across_reopen() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let data_dir = data_dir.path().to_str().expect("data dir path is utf-8");

        {
            let db = OperatorDb::new(data_dir, TEST_ENCRYPTION_KEY)
                .await
                .expect("open encrypted operator db");

            assert_eq!(
                db.get_sync_token().await.expect("read missing sync token"),
                None
            );

            db.set_sync_token("deployment-token-1")
                .await
                .expect("store sync token");
            assert_eq!(
                db.get_sync_token().await.expect("read sync token"),
                Some("deployment-token-1".to_string())
            );
            assert_eq!(
                db.get_sync_token_revision()
                    .await
                    .expect("initial revision"),
                0
            );

            db.rotate_sync_token("deployment-token-2", 3)
                .await
                .expect("overwrite sync token");
        }

        let db = OperatorDb::new(data_dir, TEST_ENCRYPTION_KEY)
            .await
            .expect("reopen encrypted operator db");
        assert_eq!(
            db.get_sync_token()
                .await
                .expect("read persisted sync token"),
            Some("deployment-token-2".to_string())
        );
        assert_eq!(
            db.get_sync_token_revision()
                .await
                .expect("persisted revision"),
            3
        );
        assert!(
            OperatorDb::new(
                data_dir,
                "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
            )
            .await
            .is_err(),
            "rotation must retain encryption-key protection"
        );
    }

    #[tokio::test]
    async fn sync_claim_and_target_persist_as_one_receipt() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let db = OperatorDb::new(
            data_dir.path().to_str().expect("data dir path is utf-8"),
            TEST_ENCRYPTION_KEY,
        )
        .await
        .expect("open encrypted operator db");
        let claim = SyncExecutionClaim {
            operation_id: "duop_a".to_string(),
            attempt_id: "duat_a".to_string(),
        };
        let target: TargetDeployment = serde_json::from_value(serde_json::json!({
            "releaseInfo": {
                "releaseId": "rel_a",
                "stack": { "id": "test", "resources": {} }
            },
            "config": {
                "stackSettings": {},
                "environmentVariables": {
                    "variables": [],
                    "hash": "empty",
                    "createdAt": "2026-09-01T00:00:00Z"
                },
                "externalBindings": {}
            }
        }))
        .expect("build target");

        db.set_sync_execution("session-a", Some(&claim), Some(&target))
            .await
            .expect("persist receipt");
        let stored = db
            .get_sync_execution()
            .await
            .expect("read receipt")
            .expect("receipt exists");
        assert_eq!(stored.session, "session-a");
        assert_eq!(stored.claim, Some(claim));
        assert_eq!(
            stored
                .target
                .and_then(|target| target.release_info.release_id),
            Some("rel_a".to_string())
        );
    }

    #[tokio::test]
    async fn target_operations_bundle_set_persists_across_reopen() {
        use alien_core::sync::{OperationsBundleDownload, TargetOperationsBundleSet};

        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let data_dir = data_dir.path().to_str().expect("data dir path is utf-8");

        let target = TargetOperationsBundleSet {
            hash: "builtin:s3@1.0.0:key|".to_string(),
            bundles: vec![OperationsBundleDownload {
                plugin: "s3".to_string(),
                plugin_version: "1.0.0".to_string(),
                url: "https://storage.example.com/bundle.zip?sig=abc".to_string(),
                env: Default::default(),
            }],
        };

        {
            let db = OperatorDb::new(data_dir, TEST_ENCRYPTION_KEY)
                .await
                .expect("open encrypted operator db");

            assert_eq!(
                db.get_target_operations_bundle_set()
                    .await
                    .expect("read missing target"),
                None
            );

            db.set_target_operations_bundle_set(&target)
                .await
                .expect("store target");
        }

        let db = OperatorDb::new(data_dir, TEST_ENCRYPTION_KEY)
            .await
            .expect("reopen encrypted operator db");
        assert_eq!(
            db.get_target_operations_bundle_set()
                .await
                .expect("read target after reopen"),
            Some(target)
        );
    }

    #[tokio::test]
    async fn telemetry_churn_keeps_encrypted_wal_bounded() {
        let data_dir = tempfile::tempdir().expect("create temp data directory");
        let path = data_dir.path().to_str().unwrap();
        let db = OperatorDb::new(path, TEST_ENCRYPTION_KEY)
            .await
            .expect("open encrypted operator db");
        let entry = vec![7u8; 64 * 1024];

        for _ in 0..250 {
            db.store_telemetry("logs", &entry)
                .await
                .expect("queue telemetry");
            let pushed: Vec<i64> = db
                .get_pending_telemetry(100)
                .await
                .expect("read pending telemetry")
                .into_iter()
                .map(|(id, _, _)| id)
                .collect();
            assert_eq!(pushed.len(), 1);
            db.delete_telemetry(&pushed)
                .await
                .expect("delete pushed telemetry");
        }

        // About 16 MiB passes through the WAL. Auto-checkpoints must let it
        // restart, so it never holds much more than the 1000-frame threshold.
        let wal_bytes = std::fs::metadata(data_dir.path().join("operator.db-wal"))
            .expect("WAL file exists")
            .len();
        assert!(
            wal_bytes < 8 * 1024 * 1024,
            "WAL grew to {wal_bytes} bytes; checkpoints are not restarting it"
        );
    }
    #[tokio::test]
    async fn unreadable_checkpoint_does_not_replace_state_or_merge_heartbeats() {
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
            .finish();
        let _subscriber = tracing::subscriber::set_default(subscriber);
        let directory = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        db.set_deployment_id("dep_unreadable").await.unwrap();
        let expected = heartbeat_state();
        for saved in [
            "not-json",
            r#"{"platform":"kubernetes","status":"future-status"}"#,
        ] {
            db.conn.lock().await.execute(
                "INSERT OR REPLACE INTO state (key, value, updated_at) VALUES ('deployment_state', ?, datetime('now'))", (saved,),
            ).await.unwrap();
            assert!(!db
                .compare_and_set_deployment_state(&expected, &expected)
                .await
                .unwrap());
            assert!(!db
                .merge_pending_heartbeats_if_state_matches(&expected, &[container_heartbeat("web")])
                .await
                .unwrap());
            assert!(db.get_pending_heartbeats().await.unwrap().is_empty());
        }
        let logs = std::fs::read_to_string(log.path()).unwrap();
        for operation in [
            "Skipping checkpoint replacement",
            "Skipping heartbeat merge",
        ] {
            let entries: Vec<_> = logs
                .lines()
                .filter(|line| line.contains(operation))
                .collect();
            assert_eq!(entries.len(), 2);
            assert!(entries
                .iter()
                .all(|line| line.contains("dep_unreadable") && line.contains("error=")));
            assert!(entries[0].contains("expected ident"));
            assert!(entries[1].contains("unknown variant"));
        }
    }

    #[tokio::test]
    async fn concurrent_inventory_updates_keep_every_writers_batch() {
        let directory = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(
            OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
                .await
                .unwrap(),
        );
        let mut tasks = Vec::new();
        for index in 0..20 {
            let db = db.clone();
            tasks.push(tokio::spawn(async move {
                db.update_pending_observed_inventory_batches(|mut pending| {
                    pending.push(alien_core::ObservedInventoryBatch {
                        source_kind: "operator".into(),
                        inventory_scope: format!("scope-{index}"),
                        controller_platform: Platform::Local,
                        backend: alien_core::HeartbeatBackend::Local,
                        observed_at: chrono::Utc::now(),
                        complete: true,
                        resources: Vec::new(),
                    });
                    pending
                })
                .await
                .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            db.get_pending_observed_inventory_batches()
                .await
                .unwrap()
                .len(),
            20
        );
    }

    #[tokio::test]
    async fn legacy_state_defaults_do_not_prevent_checkpointing() {
        let directory = tempfile::tempdir().unwrap();
        let db = OperatorDb::new(directory.path().to_str().unwrap(), TEST_ENCRYPTION_KEY)
            .await
            .unwrap();
        // Older checkpoints predate the default retained-data policy.
        let legacy = serde_json::json!({
            "platform": "kubernetes", "status": "provisioning-failed",
            "runtimeMetadata": {},
            "protocolVersion": alien_core::CURRENT_DEPLOYMENT_PROTOCOL_VERSION
        });
        db.conn.lock().await.execute(
            "INSERT INTO state (key, value, updated_at) VALUES ('deployment_state', ?, datetime('now'))",
            (legacy.to_string(),),
        ).await.unwrap();
        let expected = db.get_deployment_state().await.unwrap().unwrap();
        let mut retry = expected.clone();
        retry.retry_requested = true;
        assert!(db
            .compare_and_set_deployment_state(&expected, &retry)
            .await
            .unwrap());
        assert!(
            !db.compare_and_set_deployment_state(&expected, &expected)
                .await
                .unwrap(),
            "a genuinely changed checkpoint must still reject a stale writer"
        );
        assert!(
            db.get_deployment_state()
                .await
                .unwrap()
                .unwrap()
                .retry_requested
        );
    }
}
