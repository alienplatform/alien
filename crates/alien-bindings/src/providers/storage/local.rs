use crate::providers::utils::{prefixed_path, relativize_path};
use crate::{
    error::{Error, ErrorData},
    presigned::{LocalOperation, PresignedOperation, PresignedRequest, PresignedRequestBackend},
    traits::{Binding, Storage},
};
use alien_error::{AlienError, Context, IntoAlienError};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::Utc;
use futures::stream::BoxStream;
use futures::TryStreamExt as _;
use object_store::{
    local::LocalFileSystem, path::Path, GetOptions, GetResult, ListResult, ObjectMeta, ObjectStore,
    ObjectStoreScheme, PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult,
    Result as ObjectStoreResult, UpdateVersion,
};
use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{ErrorKind, Write as _};
use std::path::{Path as StdPath, PathBuf as StdPathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

/// Every put, delete and copy through `LocalStorage` takes an exclusive lock on this file at the
/// bucket's root, so writers in other processes and containers sharing the directory are
/// serialized too; gets and heads take it shared while they open an object. It is created with
/// the bucket, before any write, so no key can take its name as a directory. object_store
/// reserves names ending in `#<digits>` for its staging files: listings and the notification
/// watcher skip it, and `LocalFileSystem` refuses it as a key's last segment.
const WRITE_LOCK_FILE: &str = ".alien-write-lock#0";

/// Longest pause between two attempts to take a bucket's lock.
const MAX_LOCK_POLL: Duration = Duration::from_millis(10);

/// Bound on how far [`BucketLock::stamp`] moves a time forward to get past a filesystem's
/// timestamp granularity.
const MAX_STAMP_STEP: Duration = Duration::from_secs(60);

/// Local storage implementation, backed by a `LocalFileSystem`. Puts, deletes and copies to a
/// bucket run one at a time across processes, and every `put` returns a new ETag; `FORMAT.md`
/// describes how.
#[derive(Debug)]
pub struct LocalStorage {
    // Store the URL for reference, even if using LocalFileSystem directly
    url: Url,
    base_dir: Path,
    inner: Arc<LocalFileSystem>,
    write_lock: StdPathBuf,
}

impl LocalStorage {
    /// Creates a new `LocalStorage` instance from a storage path.
    ///
    /// The path can be either:
    /// - A file:// URL (e.g., "file:///path/to/storage")
    /// - An absolute filesystem path (e.g., "/path/to/storage")
    pub fn new(storage_path: String) -> Result<Self, Error> {
        // Check if it's a file:// URL or an absolute path
        if storage_path.starts_with("file://") {
            Self::new_from_url(&storage_path)
        } else {
            // Treat as an absolute filesystem path
            Self::new_from_path(&storage_path)
        }
    }

    /// Creates a new `LocalStorage` instance from a `file://` URL string, creating the directory
    /// and its write lock if they do not exist.
    pub fn new_from_url(url_str: &str) -> Result<Self, Error> {
        let url =
            Url::parse(url_str)
                .into_alien_error()
                .context(ErrorData::InvalidConfigurationUrl {
                    url: url_str.to_string(),
                    reason: "Invalid storage URL for local storage".to_string(),
                })?;

        let (scheme, base_dir) = ObjectStoreScheme::parse(&url).into_alien_error().context(
            ErrorData::BindingSetupFailed {
                binding_type: "local storage".to_string(),
                reason: format!("Failed to initialize storage from URL '{}'", url_str),
            },
        )?;
        if scheme != ObjectStoreScheme::Local {
            return Err(AlienError::new(ErrorData::InvalidConfigurationUrl {
                url: url_str.to_string(),
                reason: "Local storage needs a file:// URL".to_string(),
            }));
        }
        let root = url.to_file_path().map_err(|()| {
            AlienError::new(ErrorData::InvalidConfigurationUrl {
                url: url_str.to_string(),
                reason: "The URL does not name a local directory".to_string(),
            })
        })?;
        let write_lock = create_bucket(&root)?;

        Ok(Self {
            url,
            base_dir,
            inner: Arc::new(LocalFileSystem::new()),
            write_lock,
        })
    }

    /// Creates a new `LocalStorage` instance from an absolute filesystem path, creating the
    /// directory and its write lock if they do not exist.
    pub fn new_from_path(path: &str) -> Result<Self, Error> {
        let path_buf = StdPathBuf::from(path);
        let write_lock = create_bucket(&path_buf)?;

        // Build the LocalFileSystem store
        let store = LocalFileSystem::new_with_prefix(&path_buf)
            .into_alien_error()
            .context(ErrorData::BindingSetupFailed {
                binding_type: "local storage".to_string(),
                reason: format!("Failed to initialize LocalFileSystem at: {:?}", path_buf),
            })?;

        // Construct a file:// URL for reference
        let url_string = if cfg!(windows) {
            format!("file:///{}?path={}", path_buf.display(), path_buf.display()).replace('\\', "/")
        } else {
            format!("file://{}", path_buf.display())
        };

        let url = Url::parse(&url_string).into_alien_error().context(
            ErrorData::InvalidConfigurationUrl {
                url: url_string.clone(),
                reason: format!("Failed to construct file URL for path: {:?}", path_buf),
            },
        )?;

        Ok(Self {
            url,
            base_dir: Path::default(),
            inner: Arc::new(store),
            write_lock,
        })
    }

    /// Writes `payload` at `location` the way `mode` asks, under the bucket's lock.
    async fn write(
        &self,
        location: &Path,
        payload: PutPayload,
        mode: PutMode,
    ) -> ObjectStoreResult<PutResult> {
        let expected = match &mode {
            PutMode::Update(UpdateVersion { e_tag: None, .. }) => {
                return Err(object_store::Error::Generic {
                    store: "LocalStorage",
                    source: "ETag required for conditional put".into(),
                })
            }
            // Accept the quoted form too, as HTTP If-Match carries it and S3 returns it.
            PutMode::Update(UpdateVersion {
                e_tag: Some(tag), ..
            }) => Some(
                tag.strip_prefix('"')
                    .and_then(|tag| tag.strip_suffix('"'))
                    .unwrap_or(tag)
                    .to_string(),
            ),
            PutMode::Overwrite | PutMode::Create => None,
        };
        let create_only = matches!(mode, PutMode::Create);
        let dst = prefixed_path(&self.base_dir, location);
        let path = self.inner.path_to_filesystem(&dst)?;
        // Staging creates directories, so with the lock file gone a key could create one in its
        // place. Fail first instead.
        let write_lock = tokio::fs::symlink_metadata(&self.write_lock)
            .await
            .map_err(|error| io_error(&self.write_lock, error))?;
        if !write_lock.is_file() {
            return Err(object_store::Error::Generic {
                store: "LocalStorage",
                source: Box::new(AlienError::new(lock_not_a_file(&self.write_lock))),
            });
        }
        // A stale update fails here, before staging creates any directory. The check under the
        // lock decides a race.
        if let Some(expected) = &expected {
            require_e_tag(&self.inner, &dst, expected).await?;
        }
        let (file, staged) = {
            let path = path.clone();
            tokio::task::spawn_blocking(move || Staged::write(&path, &payload))
                .await
                .map_err(|source| object_store::Error::JoinError { source })??
        };

        self.locked(move |inner, lock| async move {
            if let Some(expected) = &expected {
                require_e_tag(&inner, &dst, expected).await?;
            }
            tokio::task::spawn_blocking(move || -> ObjectStoreResult<()> {
                lock.stamp(&file, &staged.path)?;
                staged.place(file, &path, create_only)
            })
            .await
            .map_err(|source| object_store::Error::JoinError { source })??;
            let meta = inner.head(&dst).await?;
            Ok(PutResult {
                e_tag: meta.e_tag,
                version: meta.version,
            })
        })
        .await
    }

    /// Holds the bucket's lock shared, which keeps every put, delete and copy out while a read
    /// opens an object. Opening by name is a lookup then an open; a filesystem shared from
    /// another kernel, such as a macOS directory in an OrbStack container, cannot open a file
    /// that a rename replaced between the two, and reports the object missing. The open file
    /// keeps the version it found, so `get` reads it after releasing the lock; `head` and
    /// `get_range` hold it for their whole call.
    async fn read_lock(&self) -> ObjectStoreResult<File> {
        hold_lock_file(self.write_lock.clone(), Hold::Shared)
            .await
            .map_err(|error| io_error(&self.write_lock, error))
    }

    /// Runs `operation` under the bucket's lock. The lock moves into a spawned task with the
    /// operation, so a caller that stops waiting cannot release it while the operation's
    /// filesystem work still runs.
    async fn locked<T, F, Fut>(&self, operation: F) -> ObjectStoreResult<T>
    where
        F: FnOnce(Arc<LocalFileSystem>, Arc<BucketLock>) -> Fut,
        Fut: Future<Output = ObjectStoreResult<T>> + Send + 'static,
        T: Send + 'static,
    {
        let lock = Arc::new(
            BucketLock::acquire(self.write_lock.clone())
                .await
                .map_err(|error| io_error(&self.write_lock, error))?,
        );
        let work = operation(Arc::clone(&self.inner), Arc::clone(&lock));
        tokio::spawn(async move {
            let result = work.await;
            drop(lock);
            result
        })
        .await
        .map_err(|source| object_store::Error::JoinError { source })?
    }
}

impl LocalStorage {
    /// Applies the key rules `ObjectStore` calls get, so a presigned request cannot name the
    /// bucket's write lock or the staging file of a key without `#`.
    fn validate_presigned_key(&self, key: &Path, dst: &Path) -> crate::error::Result<()> {
        // object_store's error text carries the filesystem path; the caller gets the key only.
        match self.inner.path_to_filesystem(dst) {
            Ok(_) => Ok(()),
            Err(_) => Err(AlienError::new(ErrorData::InvalidInput {
                operation_context: "local storage presigned request".to_string(),
                details: if key.filename().is_none() {
                    "the key must name an object".to_string()
                } else {
                    format!(
                        "'{key}' is not a valid object key: its last segment must not end in \
                         '#' and digits, which local storage keeps for its own files"
                    )
                },
                field_name: Some("path".to_string()),
            })),
        }
    }
}

/// Fails with `Precondition` unless the object at `dst` exists with ETag `expected`.
async fn require_e_tag(
    inner: &LocalFileSystem,
    dst: &Path,
    expected: &str,
) -> ObjectStoreResult<()> {
    let current = match inner.head(dst).await {
        Ok(meta) => meta.e_tag,
        Err(object_store::Error::NotFound { .. }) => None,
        Err(error) => return Err(error),
    };
    if current.as_deref() != Some(expected) {
        return Err(object_store::Error::Precondition {
            path: dst.to_string(),
            source: format!("{expected} is not the object's current ETag").into(),
        });
    }
    Ok(())
}

/// Creates the bucket's directory and its write lock, and returns the lock's path.
fn create_bucket(root: &StdPath) -> Result<StdPathBuf, Error> {
    std::fs::create_dir_all(root)
        .into_alien_error()
        .context(ErrorData::LocalFilesystemError {
            path: root.to_string_lossy().to_string(),
            operation: "create_dir_all".to_string(),
        })?;
    let write_lock = root.join(WRITE_LOCK_FILE);
    // `create_new` never opens an existing lock, so once the lock exists a process without
    // write access to it can still construct a `LocalStorage`.
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&write_lock)
    {
        Ok(_) => Ok(write_lock),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let is_file = std::fs::symlink_metadata(&write_lock)
                .into_alien_error()
                .context(ErrorData::LocalFilesystemError {
                    path: write_lock.to_string_lossy().to_string(),
                    operation: "inspect write lock".to_string(),
                })?
                .is_file();
            if !is_file {
                return Err(AlienError::new(lock_not_a_file(&write_lock)));
            }
            Ok(write_lock)
        }
        Err(error) => Err(error)
            .into_alien_error()
            .context(ErrorData::LocalFilesystemError {
                path: write_lock.to_string_lossy().to_string(),
                operation: "create write lock".to_string(),
            }),
    }
}

/// A payload written next to its object as `<path>#<n>`, the staging name object_store uses;
/// listings skip it unless the key itself contains `#`. Dropping it removes the file unless it was
/// moved into place, so a write that fails or is cancelled leaves no staged file behind;
/// directories it created remain.
struct Staged {
    path: StdPathBuf,
    placed: bool,
}

impl Staged {
    fn write(path: &StdPath, payload: &PutPayload) -> ObjectStoreResult<(File, Self)> {
        let mut suffix = 1;
        loop {
            let mut staged_path = path.as_os_str().to_owned();
            staged_path.push(format!("#{suffix}"));
            let staged_path = StdPathBuf::from(staged_path);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged_path)
            {
                Ok(mut file) => {
                    let staged = Self {
                        path: staged_path,
                        placed: false,
                    };
                    payload
                        .iter()
                        .try_for_each(|chunk| file.write_all(chunk))
                        .map_err(|error| io_error(&staged.path, error))?;
                    return Ok((file, staged));
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => suffix += 1,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    let directory = parent_directory(path)?;
                    std::fs::create_dir_all(directory)
                        .map_err(|error| io_error(directory, error))?;
                }
                Err(error) => return Err(io_error(&staged_path, error)),
            }
        }
    }

    /// Moves the payload to `path`. With `create_only` it is hard-linked instead, so an object
    /// already at `path` fails the write.
    fn place(mut self, file: File, path: &StdPath, create_only: bool) -> ObjectStoreResult<()> {
        // Some FUSE filesystems (Blobfuse) upload a file only when it is closed.
        drop(file);
        if create_only {
            // The staged name is removed on drop; the link keeps the payload.
            return std::fs::hard_link(&self.path, path).map_err(|source| match source.kind() {
                ErrorKind::AlreadyExists => object_store::Error::AlreadyExists {
                    path: path.display().to_string(),
                    source: Box::new(source),
                },
                _ => io_error(path, source),
            });
        }
        std::fs::rename(&self.path, path).map_err(|error| io_error(path, error))?;
        self.placed = true;
        Ok(())
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if !self.placed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Something other than a file at the write lock's path never goes away on its own, so this is
/// not retryable.
fn lock_not_a_file(write_lock: &StdPath) -> ErrorData {
    ErrorData::BindingSetupFailed {
        binding_type: "local storage".to_string(),
        reason: format!(
            "write lock '{}' is not a regular file",
            write_lock.display()
        ),
    }
}

fn parent_directory(path: &StdPath) -> ObjectStoreResult<&StdPath> {
    path.parent().ok_or_else(|| object_store::Error::Generic {
        store: "LocalStorage",
        source: format!("{} has no parent directory", path.display()).into(),
    })
}

// Never `NotFound`: a missing lock or staging directory must not read as a missing object, which
// delete callers treat as done.
fn io_error(path: &StdPath, error: std::io::Error) -> object_store::Error {
    let source = Box::new(std::io::Error::new(
        error.kind(),
        format!("{}: {error}", path.display()),
    ));
    match error.kind() {
        ErrorKind::PermissionDenied => object_store::Error::PermissionDenied {
            path: path.display().to_string(),
            source,
        },
        _ => object_store::Error::Generic {
            store: "LocalStorage",
            source,
        },
    }
}

/// An exclusive lock on a bucket's [`WRITE_LOCK_FILE`], released on drop. The lock file's
/// modification time is the latest one stamped on an object in the bucket, so it outlives
/// deleted objects.
#[derive(Debug)]
struct BucketLock {
    file: File,
    path: StdPathBuf,
}

impl BucketLock {
    async fn acquire(path: StdPathBuf) -> std::io::Result<Self> {
        let file = hold_lock_file(path.clone(), Hold::Exclusive).await?;
        Ok(Self { file, path })
    }

    /// Gives `staged` a modification time later than every one stamped before in this bucket.
    fn stamp(&self, staged: &File, staged_path: &StdPath) -> ObjectStoreResult<()> {
        let lock_error = |error| io_error(&self.path, error);
        let staged_error = |error| io_error(staged_path, error);
        let latest = micros(
            self.file
                .metadata()
                .and_then(|meta| meta.modified())
                .map_err(lock_error)?,
        );
        let mut target = micros(SystemTime::now()).max(latest + 1);
        loop {
            staged
                .set_modified(UNIX_EPOCH + Duration::from_micros(target))
                .map_err(staged_error)?;
            let stamped = staged
                .metadata()
                .and_then(|meta| meta.modified())
                .map_err(staged_error)?;
            if micros(stamped) > latest {
                return self.file.set_modified(stamped).map_err(lock_error);
            }
            // The filesystem rounded the time down to its granularity; step past it.
            let step = (target - latest) * 2;
            if step > MAX_STAMP_STEP.as_micros() as u64 {
                return Err(staged_error(std::io::Error::other(
                    "the filesystem does not keep a later modification time",
                )));
            }
            target = latest + step;
        }
    }
}

/// How a process holds a bucket's [`WRITE_LOCK_FILE`]: writers alone, readers together.
#[derive(Clone, Copy, PartialEq)]
enum Hold {
    Shared,
    Exclusive,
}

/// Opens the bucket's lock file at `path` and waits until it is held as `hold` asks; closing the
/// file releases it. Each call opens the file anew, because `flock` does not exclude holders of
/// the same open file. Waiters poll with `try_lock` and an async sleep instead of blocking a
/// thread: a holder needs a blocking-pool thread to finish its work, so waiters parked on every
/// pool thread would never be released.
async fn hold_lock_file(path: StdPathBuf, hold: Hold) -> std::io::Result<File> {
    // Never created here: a lock file made after another holder's would not exclude it, and its
    // time would not hold the bucket's latest stamp. Only a writer sets that time, so a reader
    // opens it read-only and needs no write access to it.
    let file = tokio::task::spawn_blocking(move || {
        OpenOptions::new()
            .read(true)
            .write(hold == Hold::Exclusive)
            .open(path)
    })
    .await
    .map_err(std::io::Error::other)??;
    let mut wait = Duration::from_micros(100);
    loop {
        let attempt = match hold {
            Hold::Shared => file.try_lock_shared(),
            Hold::Exclusive => file.try_lock(),
        };
        match attempt {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(MAX_LOCK_POLL);
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// Microseconds since the Unix epoch, the time resolution of object_store's local ETag.
fn micros(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

impl Binding for LocalStorage {}

#[async_trait]
impl Storage for LocalStorage {
    fn get_base_dir(&self) -> Path {
        // Note: When using LocalFileSystem::new_with_prefix, the prefix
        // is handled internally by the store. So the base_dir passed
        // to the ObjectStore methods should be relative to that prefix.
        // If created from a file:// URL, base_dir is the URL's path.
        self.base_dir.clone()
    }

    fn get_url(&self) -> Url {
        self.url.clone()
    }

    async fn presigned_put(
        &self,
        path: &Path,
        expires_in: Duration,
    ) -> crate::error::Result<PresignedRequest> {
        let dst = prefixed_path(&self.base_dir, path);
        self.validate_presigned_key(path, &dst)?;

        // For local storage, we need to convert the logical path to a filesystem path
        // This is a bit tricky since we need to map from the object store path to the actual file path
        let file_path = if let Some(url_path) = self.url.to_file_path().ok() {
            // URL-based local storage (file://)
            url_path.join(dst.to_string()).to_string_lossy().to_string()
        } else {
            // Direct LocalFileSystem usage - we need to infer the base directory
            // This is a simplification - in practice you might want to store the actual base path
            format!("{}/{}", self.url.path().trim_start_matches('/'), dst)
        };

        Ok(PresignedRequest {
            backend: PresignedRequestBackend::Local {
                file_path,
                operation: LocalOperation::Put,
            },
            expiration: Utc::now()
                + chrono::Duration::from_std(expires_in)
                    .into_alien_error()
                    .context(ErrorData::Other {
                        message: "Invalid duration".to_string(),
                    })?,
            operation: PresignedOperation::Put,
            path: path.to_string(),
        })
    }

    async fn presigned_get(
        &self,
        path: &Path,
        expires_in: Duration,
    ) -> crate::error::Result<PresignedRequest> {
        let dst = prefixed_path(&self.base_dir, path);
        self.validate_presigned_key(path, &dst)?;

        let file_path = if let Some(url_path) = self.url.to_file_path().ok() {
            url_path.join(dst.to_string()).to_string_lossy().to_string()
        } else {
            format!("{}/{}", self.url.path().trim_start_matches('/'), dst)
        };

        Ok(PresignedRequest {
            backend: PresignedRequestBackend::Local {
                file_path,
                operation: LocalOperation::Get,
            },
            expiration: Utc::now()
                + chrono::Duration::from_std(expires_in)
                    .into_alien_error()
                    .context(ErrorData::Other {
                        message: "Invalid duration".to_string(),
                    })?,
            operation: PresignedOperation::Get,
            path: path.to_string(),
        })
    }

    async fn presigned_delete(
        &self,
        path: &Path,
        expires_in: Duration,
    ) -> crate::error::Result<PresignedRequest> {
        let dst = prefixed_path(&self.base_dir, path);
        self.validate_presigned_key(path, &dst)?;

        let file_path = if let Some(url_path) = self.url.to_file_path().ok() {
            url_path.join(dst.to_string()).to_string_lossy().to_string()
        } else {
            format!("{}/{}", self.url.path().trim_start_matches('/'), dst)
        };

        Ok(PresignedRequest {
            backend: PresignedRequestBackend::Local {
                file_path,
                operation: LocalOperation::Delete,
            },
            expiration: Utc::now()
                + chrono::Duration::from_std(expires_in)
                    .into_alien_error()
                    .context(ErrorData::Other {
                        message: "Invalid duration".to_string(),
                    })?,
            operation: PresignedOperation::Delete,
            path: path.to_string(),
        })
    }
}

// Listings and multipart uploads go to the inner store; gets and heads take the bucket's lock
// shared, and puts, deletes and copies take it exclusive. When using
// LocalFileSystem::new_with_prefix, paths passed here are relative to the prefix directory.
// When created from a file:// URL, the base_dir adjustment handles the prefix.
#[async_trait]
impl ObjectStore for LocalStorage {
    async fn put(&self, location: &Path, payload: PutPayload) -> ObjectStoreResult<PutResult> {
        self.write(location, payload, PutMode::Overwrite).await
    }

    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> ObjectStoreResult<PutResult> {
        if !opts.attributes.is_empty() {
            return Err(object_store::Error::NotSupported {
                source: Box::new(AlienError::new(ErrorData::OperationNotSupported {
                    operation: "storage.put object attributes".to_string(),
                    reason: "the local filesystem backend cannot persist object attributes"
                        .to_string(),
                })),
            });
        }
        // LocalFileSystem doesn't support tags. Preserve the existing behavior
        // for Rust callers that use PutOptions only for conditional writes.
        self.write(location, payload, opts.mode).await
    }

    async fn put_multipart(
        &self,
        location: &Path,
    ) -> ObjectStoreResult<Box<dyn object_store::MultipartUpload>> {
        let dst = prefixed_path(&self.base_dir, location);
        self.inner.put_multipart(&dst).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> ObjectStoreResult<Box<dyn object_store::MultipartUpload>> {
        let dst = prefixed_path(&self.base_dir, location);
        self.inner.put_multipart_opts(&dst, opts).await
    }

    // `get` keeps the trait's default, which opens through `get_opts`.
    async fn get_opts(&self, location: &Path, options: GetOptions) -> ObjectStoreResult<GetResult> {
        let src = prefixed_path(&self.base_dir, location);
        let _read = self.read_lock().await?;
        self.inner.get_opts(&src, options).await
    }

    async fn get_range(
        &self,
        location: &Path,
        range: std::ops::Range<u64>,
    ) -> ObjectStoreResult<Bytes> {
        let src = prefixed_path(&self.base_dir, location);
        let _read = self.read_lock().await?;
        self.inner.get_range(&src, range).await
    }

    async fn head(&self, location: &Path) -> ObjectStoreResult<ObjectMeta> {
        let src = prefixed_path(&self.base_dir, location);
        let _read = self.read_lock().await?;
        let mut meta = self.inner.head(&src).await?;
        meta.location = relativize_path(&self.base_dir, meta.location, "LocalStorage")?;
        Ok(meta)
    }

    async fn delete(&self, location: &Path) -> ObjectStoreResult<()> {
        let src = prefixed_path(&self.base_dir, location);
        // Locked so a delete never lands between a conditional update's check and its write.
        self.locked(move |inner, _| async move { inner.delete(&src).await })
            .await
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, ObjectStoreResult<ObjectMeta>> {
        let list_prefix_for_inner = prefix
            .map(|p| prefixed_path(&self.base_dir, p))
            .unwrap_or_else(|| self.base_dir.clone());

        let base_dir_for_stream = self.base_dir.clone();

        Box::pin(
            self.inner
                .list(Some(&list_prefix_for_inner))
                .and_then(move |mut meta| {
                    let captured_base_dir = base_dir_for_stream.clone();
                    async move {
                        meta.location =
                            relativize_path(&captured_base_dir, meta.location, "LocalStorage")?;
                        Ok(meta)
                    }
                }),
        )
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, ObjectStoreResult<ObjectMeta>> {
        let list_prefix_for_inner = prefix
            .map(|p| prefixed_path(&self.base_dir, p))
            .unwrap_or_else(|| self.base_dir.clone());
        let offset_for_inner = prefixed_path(&self.base_dir, offset);

        let base_dir_for_stream = self.base_dir.clone();

        // Forward to the inner store so it can send a native start-after request
        // instead of listing the whole prefix and filtering on the client.
        Box::pin(
            self.inner
                .list_with_offset(Some(&list_prefix_for_inner), &offset_for_inner)
                .and_then(move |mut meta| {
                    let captured_base_dir = base_dir_for_stream.clone();
                    async move {
                        meta.location =
                            relativize_path(&captured_base_dir, meta.location, "LocalStorage")?;
                        Ok(meta)
                    }
                }),
        )
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> ObjectStoreResult<ListResult> {
        let list_prefix_for_inner = prefix
            .map(|p| prefixed_path(&self.base_dir, p))
            .unwrap_or_else(|| self.base_dir.clone());

        let mut result = self
            .inner
            .list_with_delimiter(Some(&list_prefix_for_inner))
            .await?;

        for meta in &mut result.objects {
            let original_location = std::mem::take(&mut meta.location);
            meta.location = relativize_path(&self.base_dir, original_location, "LocalStorage")?;
        }

        let mut new_common_prefixes = Vec::with_capacity(result.common_prefixes.len());
        for cp in result.common_prefixes {
            new_common_prefixes.push(relativize_path(&self.base_dir, cp, "LocalStorage")?);
        }
        result.common_prefixes = new_common_prefixes;

        Ok(result)
    }

    async fn copy(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
        let src = prefixed_path(&self.base_dir, from);
        let dst = prefixed_path(&self.base_dir, to);
        self.locked(move |inner, _| async move { inner.copy(&src, &dst).await })
            .await
    }

    async fn copy_if_not_exists(&self, from: &Path, to: &Path) -> ObjectStoreResult<()> {
        let src = prefixed_path(&self.base_dir, from);
        let dst = prefixed_path(&self.base_dir, to);
        self.locked(move |inner, _| async move { inner.copy_if_not_exists(&src, &dst).await })
            .await
    }
}

impl std::fmt::Display for LocalStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LocalStorage(url={})", self.url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::process::{Child, Command};
    use std::time::Instant;

    /// Set in a worker process of a cross-process test: the bucket's directory.
    const WORKER_DIR_ENV: &str = "ALIEN_LOCAL_STORAGE_TEST_WORKER_DIR";
    /// Set in a worker process of a cross-process test: what the worker does there.
    const WORKER_ROLE_ENV: &str = "ALIEN_LOCAL_STORAGE_TEST_WORKER_ROLE";
    const WORKERS: usize = 4;
    const INCREMENTS_PER_WORKER: u64 = 50;
    const REPLACEMENTS_PER_WRITER: u32 = 300;
    const WORKER_DEADLINE: Duration = Duration::from_secs(60);

    /// Kills and reaps the worker processes still running when the test ends, passed or not.
    struct Workers(Vec<Child>);

    impl Workers {
        /// Runs `test` again in a new process, as a worker on the bucket at `root`.
        fn spawn(&mut self, test: &str, root: &StdPath, role: &str) {
            let test = format!("{}::{test}", module_path!());
            let test = test.split_once("::").unwrap().1;
            self.0.push(
                Command::new(std::env::current_exe().unwrap())
                    .args([test, "--exact", "--nocapture"])
                    .env(WORKER_DIR_ENV, root)
                    .env(WORKER_ROLE_ENV, role)
                    .spawn()
                    .unwrap(),
            );
        }

        /// Waits for every worker from index `from` on to exit, and fails unless each succeeded.
        fn wait(&mut self, from: usize) {
            let deadline = Instant::now() + WORKER_DEADLINE;
            for worker in &mut self.0[from..] {
                let status = loop {
                    if let Some(status) = worker.try_wait().unwrap() {
                        break status;
                    }
                    assert!(Instant::now() < deadline, "a worker process hung");
                    std::thread::sleep(Duration::from_millis(10));
                };
                assert!(status.success(), "a worker process failed");
            }
        }
    }

    impl Drop for Workers {
        fn drop(&mut self) {
            for worker in &mut self.0 {
                let _ = worker.kill();
                let _ = worker.wait();
            }
        }
    }

    /// Waits until a test or one of its workers creates `name` in the bucket's directory.
    async fn wait_for_file(bucket: &str, name: &str) {
        let deadline = Instant::now() + WORKER_DEADLINE;
        while !StdPath::new(bucket).join(name).exists() {
            assert!(Instant::now() < deadline, "{name} was never created");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    fn update(e_tag: &str) -> PutOptions {
        PutMode::Update(UpdateVersion {
            e_tag: Some(e_tag.to_string()),
            version: None,
        })
        .into()
    }

    #[tokio::test]
    async fn conditional_update_takes_a_quoted_etag_and_rejects_a_missing_object() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let path = Path::from("new/dir/state.json");

        let missing = store
            .put_opts(&path, Bytes::from_static(b"v1").into(), update("anything"))
            .await
            .expect_err("an update of a missing object must fail");
        assert!(
            matches!(missing, object_store::Error::Precondition { .. }),
            "got {missing:?}"
        );
        let listed = store.list_with_delimiter(None).await.unwrap();
        assert!(
            listed.objects.is_empty() && listed.common_prefixes.is_empty(),
            "a rejected update leaves nothing behind: {listed:?}"
        );

        let first = store
            .put(&path, Bytes::from_static(b"v1").into())
            .await
            .unwrap();
        let quoted = format!("\"{}\"", first.e_tag.unwrap());
        store
            .put_opts(&path, Bytes::from_static(b"v2").into(), update(&quoted))
            .await
            .expect("an If-Match style quoted ETag names the same version");
        let current = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(current.as_ref(), b"v2");
    }

    /// The lock file's time is the latest stamp. Moving it ahead of the clock shows each put
    /// lands after it on any filesystem, not only where inodes are reused.
    #[tokio::test]
    async fn each_put_is_stamped_after_the_latest_stamp() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let ahead = SystemTime::now() + Duration::from_secs(3600);
        File::options()
            .write(true)
            .open(directory.path().join(WRITE_LOCK_FILE))
            .unwrap()
            .set_modified(ahead)
            .unwrap();
        let path = Path::from("object");

        store
            .put(&path, Bytes::from_static(b"v1").into())
            .await
            .unwrap();
        let first = store.head(&path).await.unwrap().last_modified;
        store
            .put(&path, Bytes::from_static(b"v2").into())
            .await
            .unwrap();
        let second = store.head(&path).await.unwrap().last_modified;

        assert!(
            first > chrono::DateTime::<Utc>::from(ahead),
            "{first} is not after {ahead:?}"
        );
        assert!(second > first, "{second} is not after {first}");
    }

    /// On a filesystem with coarse timestamps that reuses freed inodes (ext4 before Linux 6.13,
    /// or one with whole-second times), same-size rewrites and a delete followed by a create
    /// within one tick would otherwise get an ETag an earlier version had.
    #[tokio::test]
    async fn every_write_gets_an_etag_no_earlier_write_had() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let path = Path::from("dir/object");

        let mut seen = HashSet::new();
        let mut last = None;
        for write in 0..500u32 {
            if write % 5 == 0 && write > 0 {
                store.delete(&path).await.unwrap();
            }
            let result = store
                .put(&path, Bytes::from(format!("{write:08}")).into())
                .await
                .unwrap();
            let e_tag = result.e_tag.expect("local writes report an ETag");
            assert!(
                seen.insert(e_tag.clone()),
                "write {write} reissued ETag {e_tag}"
            );
            last = Some(e_tag);
        }

        let last = last.unwrap();
        assert_eq!(store.head(&path).await.unwrap().e_tag.as_ref(), Some(&last));
        assert_eq!(
            store.get(&path).await.unwrap().meta.e_tag.as_ref(),
            Some(&last)
        );
        let listed: Vec<ObjectMeta> = store.list(None).try_collect().await.unwrap();
        assert_eq!(listed.len(), 1, "only the object is listed: {listed:?}");
        assert_eq!(listed[0].location, path);
        assert_eq!(listed[0].e_tag.as_ref(), Some(&last));
    }

    /// The bucket's lock file exists before any write, so a key naming it as a directory only
    /// fails its own write at the root and is an ordinary key anywhere else.
    #[tokio::test]
    async fn a_key_naming_the_lock_file_breaks_no_other_write() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let nested = Path::parse(format!("dir/{WRITE_LOCK_FILE}/x")).unwrap();
        let at_root = Path::parse(format!("{WRITE_LOCK_FILE}/x")).unwrap();

        store
            .put(&nested, Bytes::from_static(b"v").into())
            .await
            .expect("below the root the lock file's name is an ordinary key segment");
        store
            .put(&at_root, Bytes::from_static(b"v").into())
            .await
            .expect_err("at the root the lock file is already a file");
        for key in ["dir/y", "y"] {
            store
                .put(&Path::from(key), Bytes::from_static(b"v").into())
                .await
                .unwrap_or_else(|error| panic!("{key} must still be writable: {error:?}"));
        }
        assert_eq!(
            store
                .get(&nested)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap()
                .as_ref(),
            b"v"
        );
    }

    #[tokio::test]
    async fn a_missing_write_lock_fails_reads_and_writes_instead_of_being_recreated() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let object = Path::from("object");
        store
            .put(&object, Bytes::from_static(b"v").into())
            .await
            .unwrap();
        let write_lock = directory.path().join(WRITE_LOCK_FILE);
        std::fs::remove_file(&write_lock).unwrap();

        for key in ["object", &format!("{WRITE_LOCK_FILE}/x")] {
            store
                .put(&Path::parse(key).unwrap(), Bytes::from_static(b"v").into())
                .await
                .expect_err("a write needs the bucket's lock file");
        }
        // Not NotFound: the object is there, only the lock is missing.
        let read = store
            .get(&object)
            .await
            .expect_err("a read needs the bucket's lock file");
        assert!(
            matches!(read, object_store::Error::Generic { .. }),
            "got {read:?}"
        );
        let head = store
            .head(&object)
            .await
            .expect_err("a head needs the bucket's lock file");
        assert!(
            matches!(head, object_store::Error::Generic { .. }),
            "got {head:?}"
        );
        assert!(
            !write_lock.exists(),
            "no read or write creates the lock or a directory in its place"
        );
        LocalStorage::new_from_path(directory.path().to_str().unwrap())
            .expect("reopening the bucket recreates its lock");
        store
            .put(&object, Bytes::from_static(b"v").into())
            .await
            .expect("the existing store writes again once the lock is back");
        store
            .get(&object)
            .await
            .expect("the existing store reads again once the lock is back");
    }

    #[test]
    fn a_directory_in_the_write_locks_place_fails_construction() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::create_dir(directory.path().join(WRITE_LOCK_FILE)).unwrap();

        let error = LocalStorage::new_from_path(directory.path().to_str().unwrap())
            .expect_err("a directory cannot serve as the write lock");
        assert_eq!(error.code, "BINDING_SETUP_FAILED");
        assert!(!error.retryable);
    }

    #[tokio::test]
    async fn a_presigned_request_cannot_name_the_write_lock() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let expires = Duration::from_secs(60);
        for key in [WRITE_LOCK_FILE, "object#1"] {
            let key = Path::parse(key).unwrap();
            for result in [
                store.presigned_put(&key, expires).await,
                store.presigned_get(&key, expires).await,
                store.presigned_delete(&key, expires).await,
            ] {
                let error = result.expect_err("a reserved local file is not an object key");
                assert_eq!(error.code, "INVALID_INPUT");
                assert!(!error
                    .to_string()
                    .contains(directory.path().to_str().unwrap()));
            }
        }
    }

    /// A write waiting for the bucket's lock is dropped, as a caller's timeout does.
    #[tokio::test]
    async fn a_cancelled_write_leaves_no_staged_file() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let held = BucketLock::acquire(directory.path().join(WRITE_LOCK_FILE))
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_millis(100),
            store.put(&Path::from("object"), Bytes::from_static(b"v1").into()),
        )
        .await
        .expect_err("the write waits for the held lock");
        drop(held);

        let mut names: Vec<String> = std::fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, [WRITE_LOCK_FILE]);
    }

    /// More writers to one directory than the runtime has blocking threads: the lock's holder
    /// still needs one to finish.
    #[test]
    fn writers_beyond_the_blocking_pool_all_finish() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .max_blocking_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
            let paths: Vec<Path> = (0..8)
                .map(|n| Path::from(format!("dir/object-{n}")))
                .collect();
            let writes = paths
                .iter()
                .map(|path| store.put(path, Bytes::from_static(b"v").into()));
            let results =
                tokio::time::timeout(Duration::from_secs(30), futures::future::join_all(writes))
                    .await
                    .expect("every write finishes");
            for result in results {
                result.unwrap();
            }
        });
    }

    /// Each worker process repeats read, increment, conditional update until its increments
    /// land. Two updates that both pass the ETag check would lose an increment. Half the workers
    /// reach the bucket through a symlink, as a container reaches a bind mount at another path.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_updates_from_separate_processes_lose_no_increment() {
        let path = Path::from("counter");
        if let Ok(worker_dir) = std::env::var(WORKER_DIR_ENV) {
            let store = LocalStorage::new_from_path(&worker_dir).unwrap();
            let deadline = Instant::now() + WORKER_DEADLINE;
            wait_for_file(&worker_dir, "start").await;
            let mut landed = 0;
            while landed < INCREMENTS_PER_WORKER {
                assert!(
                    Instant::now() < deadline,
                    "{landed} of {INCREMENTS_PER_WORKER} increments landed before the deadline"
                );
                let current = store.get(&path).await.unwrap();
                let e_tag = current.meta.e_tag.clone().unwrap();
                let value: u64 = String::from_utf8(current.bytes().await.unwrap().to_vec())
                    .unwrap()
                    .parse()
                    .unwrap();
                match store
                    .put_opts(
                        &path,
                        Bytes::from((value + 1).to_string()).into(),
                        update(&e_tag),
                    )
                    .await
                {
                    Ok(_) => landed += 1,
                    Err(object_store::Error::Precondition { .. }) => {}
                    Err(error) => panic!("conditional update failed: {error:?}"),
                }
            }
            return;
        }

        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        store
            .put(&path, Bytes::from_static(b"0").into())
            .await
            .unwrap();

        let elsewhere = tempfile::tempdir().unwrap();
        let link = elsewhere.path().join("bucket");
        std::os::unix::fs::symlink(directory.path(), &link).unwrap();
        let mut workers = Workers(Vec::new());
        for worker in 0..WORKERS {
            let root = if worker % 2 == 0 {
                directory.path()
            } else {
                link.as_path()
            };
            workers.spawn(
                "concurrent_updates_from_separate_processes_lose_no_increment",
                root,
                "updater",
            );
        }
        std::fs::write(directory.path().join("start"), b"").unwrap();
        workers.wait(0);

        let total = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(
            std::str::from_utf8(&total).unwrap(),
            (WORKERS as u64 * INCREMENTS_PER_WORKER).to_string()
        );
    }

    /// Reader processes head and get an object while writer processes replace it. The object
    /// exists throughout, so every read finds it. A read that opens the object while a rename
    /// replaces it fails with `NotFound` only on a filesystem shared from another kernel, such as
    /// a macOS directory in an OrbStack container (`TMPDIR` on that mount); elsewhere a rename is
    /// atomic to the reader and this test passes without the read lock.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn reads_find_an_object_that_other_processes_replace() {
        const TEST: &str = "reads_find_an_object_that_other_processes_replace";
        let path = Path::from("object");
        if let Ok(worker_dir) = std::env::var(WORKER_DIR_ENV) {
            let store = LocalStorage::new_from_path(&worker_dir).unwrap();
            let role = std::env::var(WORKER_ROLE_ENV).unwrap();
            if role == "writer" {
                wait_for_file(&worker_dir, "start").await;
                for write in 0..REPLACEMENTS_PER_WRITER {
                    store
                        .put(&path, Bytes::from(write.to_string()).into())
                        .await
                        .unwrap();
                }
                return;
            }
            let done = StdPath::new(&worker_dir).join("done");
            let deadline = Instant::now() + WORKER_DEADLINE;
            let mut reads = 0u64;
            loop {
                assert!(Instant::now() < deadline, "the test never finished");
                store
                    .head(&path)
                    .await
                    .unwrap_or_else(|error| panic!("head {reads} failed: {error:?}"));
                store
                    .get(&path)
                    .await
                    .unwrap_or_else(|error| panic!("get {reads} failed: {error:?}"))
                    .bytes()
                    .await
                    .unwrap_or_else(|error| panic!("reading get {reads} failed: {error:?}"));
                reads += 1;
                if reads == 1 {
                    std::fs::write(StdPath::new(&worker_dir).join(format!("ready-{role}")), b"")
                        .unwrap();
                }
                if done.exists() {
                    return;
                }
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        store
            .put(&path, Bytes::from_static(b"initial").into())
            .await
            .unwrap();
        let mut workers = Workers(Vec::new());
        let readers: Vec<String> = (0..WORKERS / 2).map(|n| format!("reader-{n}")).collect();
        for reader in &readers {
            workers.spawn(TEST, directory.path(), reader);
        }
        for _ in 0..WORKERS / 2 {
            workers.spawn(TEST, directory.path(), "writer");
        }
        // Writers start once every reader is reading, so the reads overlap the replaces.
        for reader in &readers {
            wait_for_file(
                directory.path().to_str().unwrap(),
                &format!("ready-{reader}"),
            )
            .await;
        }
        std::fs::write(directory.path().join("start"), b"").unwrap();
        workers.wait(WORKERS / 2);
        std::fs::write(directory.path().join("done"), b"").unwrap();
        workers.wait(0);
    }

    /// Reads wait while a writer holds the bucket's lock, so none opens an object while a write
    /// renames over it.
    #[tokio::test]
    async fn reads_wait_for_a_write_in_progress() {
        let directory = tempfile::tempdir().unwrap();
        let store = LocalStorage::new_from_path(directory.path().to_str().unwrap()).unwrap();
        let path = Path::from("object");
        store
            .put(&path, Bytes::from_static(b"v").into())
            .await
            .unwrap();
        let held = BucketLock::acquire(directory.path().join(WRITE_LOCK_FILE))
            .await
            .unwrap();
        let waiting = Duration::from_millis(50);

        tokio::time::timeout(waiting, store.head(&path))
            .await
            .expect_err("a head waits for the write");
        tokio::time::timeout(waiting, store.get(&path))
            .await
            .expect_err("a get waits for the write");
        tokio::time::timeout(waiting, store.get_range(&path, 0..1))
            .await
            .expect_err("a ranged get waits for the write");
        drop(held);

        store.head(&path).await.unwrap();
        let read = store.get(&path).await.unwrap().bytes().await.unwrap();
        assert_eq!(read.as_ref(), b"v");
        assert_eq!(store.get_range(&path, 0..1).await.unwrap().as_ref(), b"v");
    }

    #[tokio::test]
    async fn list_with_offset_returns_only_keys_after_offset_relative_to_base_dir() {
        let directory = tempfile::tempdir().unwrap();
        let store =
            LocalStorage::new_from_url(&format!("file://{}/base/", directory.path().display()))
                .unwrap();
        for key in ["items/a", "items/b", "items/c", "items/d", "other/z"] {
            store
                .put(&Path::from(key), Bytes::from_static(b"x").into())
                .await
                .unwrap();
        }

        let listed: Vec<String> = store
            .list_with_offset(Some(&Path::from("items")), &Path::from("items/b"))
            .map_ok(|meta| meta.location.to_string())
            .try_collect()
            .await
            .unwrap();

        let mut listed = listed;
        listed.sort();
        assert_eq!(listed, vec!["items/c", "items/d"]);
    }
}
