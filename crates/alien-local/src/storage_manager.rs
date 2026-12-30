use crate::{
    error::{ErrorData, Result},
    storage_notifications::NotificationServices,
    LocalQueueManager,
};
use alien_bindings::providers::storage::LocalStorage;
use alien_core::{
    bindings::{BindingValue, StorageBinding},
    Storage,
};
use alien_error::{AlienError, Context, ContextError, IntoAlienError, IntoAlienErrorDirect};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::Mutex;
use tracing::{debug, info};

/// Manager for local storage resources.
///
/// Creates and manages filesystem directories for storage resources.
/// Directories and notification cursors persist on disk; tasks belong to this manager.
///
/// # State Scoping
/// All storage directories are created under `{state_dir}/storage/{resource_id}/`.
/// The `state_dir` should be scoped by agent ID (e.g., `~/.alien-cli/<agent_id>`)
/// to avoid conflicts between agents.
#[derive(Debug, Clone)]
pub struct LocalStorageManager {
    state_dir: PathBuf,
    notifications: Arc<Mutex<NotificationServices>>,
}

impl LocalStorageManager {
    /// Creates a new storage manager.
    ///
    /// # Arguments
    /// * `state_dir` - Base directory for all local platform state
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            notifications: Arc::new(Mutex::new(NotificationServices::default())),
        }
    }

    /// Restore or update Storage-owned queue delivery, including after manager restart.
    pub async fn ensure_notifications(
        &self,
        storage: &Storage,
        queues: &LocalQueueManager,
    ) -> Result<()> {
        let root = self.get_storage_path(&storage.id)?;
        self.notifications
            .lock()
            .await
            .ensure(
                storage,
                &root,
                &self
                    .state_dir
                    .join("storage-notifications")
                    .join(&storage.id),
                queues,
            )
            .await
    }

    /// Stop delivery before deleting or retaining the bucket. Cursors remain for recovery.
    pub async fn stop_notifications(&self, id: &str) -> Result<()> {
        self.notifications.lock().await.stop(id).await
    }

    /// Stop delivery for a Storage that no longer declares notifications and forget its
    /// cursors, so a rule added later starts from the objects that exist then.
    pub async fn remove_notifications(&self, id: &str) -> Result<()> {
        self.stop_notifications(id).await?;
        self.remove_notification_cursors(id).await
    }

    async fn remove_notification_cursors(&self, id: &str) -> Result<()> {
        let cursor_dir = self.state_dir.join("storage-notifications").join(id);
        match tokio::fs::remove_dir_all(&cursor_dir).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error)
                .into_alien_error()
                .context(ErrorData::LocalDirectoryError {
                    path: cursor_dir.display().to_string(),
                    operation: "delete".into(),
                    reason: "Failed to remove storage notification cursors".into(),
                }),
        }
    }

    /// Drain delivery tasks before closing queue owners during manager shutdown.
    pub async fn shutdown_notifications(&self) -> Result<()> {
        self.notifications.lock().await.close().await
    }

    /// Creates a storage directory for a resource.
    ///
    /// # Arguments
    /// * `id` - Resource identifier
    ///
    /// # Returns
    /// Path to the created storage directory
    ///
    /// # Note
    /// This is idempotent - can be called multiple times (e.g., during reconciliation).
    /// It succeeds when the directory and its write lock already exist.
    pub async fn create_storage(&self, id: &str) -> Result<PathBuf> {
        let storage_dir = self.state_dir.join("storage").join(id);

        // LocalStorage creates the directory with its write lock, before any process or
        // container that shares the directory writes to it.
        LocalStorage::new_from_path(&storage_dir.to_string_lossy()).context(
            ErrorData::LocalDirectoryError {
                path: storage_dir.display().to_string(),
                operation: "create".to_string(),
                reason: "Failed to create storage directory".to_string(),
            },
        )?;

        info!(
            resource_id = %id,
            path = %storage_dir.display(),
            "Storage directory created"
        );

        Ok(storage_dir)
    }

    /// Gets the path to a storage directory.
    ///
    /// Returns an error if the storage doesn't exist.
    pub fn get_storage_path(&self, id: &str) -> Result<PathBuf> {
        let storage_path = self.state_dir.join("storage").join(id);

        if !storage_path.exists() {
            return Err(AlienError::new(ErrorData::ServiceResourceNotFound {
                resource_id: id.to_string(),
                resource_type: "storage".to_string(),
            }));
        }

        Ok(storage_path)
    }

    /// Deletes a storage directory and all its contents.
    ///
    /// # Arguments
    /// * `id` - Resource identifier
    ///
    /// # Note
    /// This is idempotent - succeeds even if the storage doesn't exist.
    pub async fn delete_storage(&self, id: &str) -> Result<()> {
        self.remove_notifications(id).await?;
        let storage_dir = self.state_dir.join("storage").join(id);

        if storage_dir.exists() {
            tokio::fs::remove_dir_all(&storage_dir)
                .await
                .into_alien_error()
                .context(ErrorData::LocalDirectoryError {
                    path: storage_dir.display().to_string(),
                    operation: "delete".to_string(),
                    reason: "Failed to delete storage directory".to_string(),
                })?;

            debug!(
                resource_id = %id,
                path = %storage_dir.display(),
                "Storage directory deleted"
            );
        } else {
            debug!(
                resource_id = %id,
                path = %storage_dir.display(),
                "Storage directory does not exist (already deleted)"
            );
        }

        Ok(())
    }

    /// Checks if a storage directory exists.
    pub fn storage_exists(&self, id: &str) -> bool {
        self.state_dir.join("storage").join(id).exists()
    }

    /// Verifies that a storage resource exists and is reachable.
    ///
    /// This checks directory metadata and opens the directory handle without reading file
    /// names or file contents.
    ///
    /// # Arguments
    /// * `id` - Resource identifier
    ///
    /// # Returns
    /// Ok(()) if storage exists and is healthy, error otherwise
    pub async fn check_health(&self, id: &str) -> Result<()> {
        let storage_path = self.state_dir.join("storage").join(id);

        let metadata = tokio::fs::metadata(&storage_path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AlienError::new(ErrorData::ServiceResourceNotFound {
                    resource_id: id.to_string(),
                    resource_type: "storage".to_string(),
                })
            } else {
                error
                    .into_alien_error()
                    .context(ErrorData::LocalDirectoryError {
                        path: storage_path.display().to_string(),
                        operation: "metadata".to_string(),
                        reason: "Failed to read storage directory metadata".to_string(),
                    })
            }
        })?;

        if !metadata.is_dir() {
            return Err(AlienError::new(ErrorData::LocalDirectoryError {
                path: storage_path.display().to_string(),
                operation: "health_check".to_string(),
                reason: "Expected directory but found file".to_string(),
            }));
        }

        // Open the directory to verify reachability without enumerating customer files.
        let _entries = tokio::fs::read_dir(&storage_path)
            .await
            .into_alien_error()
            .context(ErrorData::LocalDirectoryError {
                path: storage_path.display().to_string(),
                operation: "open".to_string(),
                reason: "Failed to open storage directory".to_string(),
            })?;

        Ok(())
    }

    /// Gets the binding configuration for a storage resource.
    ///
    /// # Arguments
    /// * `id` - Resource identifier
    ///
    /// # Returns
    /// StorageBinding configured for this storage directory, or error if storage doesn't exist
    pub fn get_binding(&self, id: &str) -> Result<alien_core::bindings::StorageBinding> {
        let storage_path = self.get_storage_path(id)?;

        // Use file:// URL for consistency and to support object_store's parse_url
        let storage_url = format!("file://{}/", storage_path.display());

        Ok(StorageBinding::local(BindingValue::value(storage_url)))
    }
}
