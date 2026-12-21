//! Versioned operator binary storage.
//!
//! The service never runs a binary from a user-writable path. Every binary is
//! copied (or downloaded) into `<data dir>/bin/<sha256>/alien-operator`, which
//! is private to the service owner. A new sha256 is a new file, so a running
//! service is never overwritten ("text file busy"), and older versions are
//! removed once the service runs the new one.

use crate::error::{ErrorData, Result};
use alien_error::{AlienError, Context, IntoAlienError};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const BINARY_NAME: &str = "alien-operator";

/// Where the operator binary comes from, in priority order.
#[derive(Debug, PartialEq, Eq)]
pub enum OperatorSource {
    /// `ALIEN_OPERATOR_BINARY`: an explicit override that always wins.
    Override(PathBuf),
    /// The CLI carries a download URL for the exact operator it was built with.
    /// Nothing else is consulted: a binary found on PATH must never replace it.
    Embedded(String),
    /// A plain `alien` dev CLI: look at PATH, `./target` and the home directory.
    Dev,
}

pub fn select_source(override_path: Option<PathBuf>, embedded_url: Option<&str>) -> OperatorSource {
    match (override_path, embedded_url) {
        (Some(path), _) => OperatorSource::Override(path),
        (None, Some(url)) => OperatorSource::Embedded(url.to_string()),
        (None, None) => OperatorSource::Dev,
    }
}

/// The sha256 that the packaged download URL carries in its path
/// (`.../agents/<sha256>/<target>/alien-agent`).
pub fn sha256_from_url(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let path = path.split_once("://").map_or(path, |(_, rest)| rest);
    path.split('/')
        .skip(1)
        .find(|segment| segment.len() == 64 && segment.chars().all(|c| c.is_ascii_hexdigit()))
        .map(|segment| segment.to_ascii_lowercase())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Fail closed when the downloaded bytes are not the ones the URL names.
pub fn verify_sha256(expected: &str, bytes: &[u8]) -> Result<()> {
    let actual = sha256_hex(bytes);
    if actual.eq_ignore_ascii_case(expected) {
        return Ok(());
    }
    Err(AlienError::new(ErrorData::OperatorServiceError {
        message: format!(
            "The downloaded alien-operator does not match its checksum (expected sha256 {expected}, got {actual}). Refusing to install it."
        ),
    }))
}

pub fn bin_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("bin")
}

pub fn versioned_binary_path(data_dir: &Path, sha256: &str) -> PathBuf {
    bin_dir(data_dir).join(sha256).join(BINARY_NAME)
}

fn io_error(action: &str, path: &Path) -> ErrorData {
    ErrorData::OperatorServiceError {
        message: format!("Failed to {action} {}", path.display()),
    }
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .into_alien_error()
        .context(io_error("set permissions on", path))
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}

/// Create a directory that only its owner can enter.
pub fn create_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)
        .into_alien_error()
        .context(io_error("create", path))?;
    set_mode(path, 0o700)
}

/// Write `bytes` to `<data dir>/bin/<sha256>/alien-operator`: a temp file in the
/// same directory, chmod 0755, then an atomic rename. Returns the final path.
pub fn store_binary(data_dir: &Path, sha256: &str, bytes: &[u8]) -> Result<PathBuf> {
    let final_path = versioned_binary_path(data_dir, sha256);
    let dir = final_path
        .parent()
        .expect("versioned path always has a parent");
    create_private_dir(data_dir)?;
    create_private_dir(&bin_dir(data_dir))?;
    create_private_dir(dir)?;

    let temp_path = dir.join(format!(".{BINARY_NAME}.{}.tmp", std::process::id()));
    let result = (|| -> Result<()> {
        std::fs::write(&temp_path, bytes)
            .into_alien_error()
            .context(io_error("write", &temp_path))?;
        set_mode(&temp_path, 0o755)?;
        std::fs::rename(&temp_path, &final_path)
            .into_alien_error()
            .context(io_error("move into place", &final_path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    result?;
    Ok(final_path)
}

/// Copy a local binary (override or dev lookup) into the versioned store,
/// named by its own sha256.
pub fn store_binary_from_file(data_dir: &Path, source: &Path) -> Result<(PathBuf, String)> {
    let bytes = std::fs::read(source)
        .into_alien_error()
        .context(io_error("read", source))?;
    let sha256 = sha256_hex(&bytes);
    let path = store_binary(data_dir, &sha256, &bytes)?;
    Ok((path, sha256))
}

/// Remove every stored version except `keep_sha256`. Call it after the service
/// restarted on the new binary.
pub fn prune_old_binaries(data_dir: &Path, keep_sha256: &str) {
    let Ok(entries) = std::fs::read_dir(bin_dir(data_dir)) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() != keep_sha256 {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The sha256 directory name of a stored binary path, when it is one.
pub fn sha256_of_stored_path(data_dir: &Path, binary: &Path) -> Option<String> {
    let relative = binary.strip_prefix(bin_dir(data_dir)).ok()?;
    relative
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
}

/// Refuse a service program the installing user could replace: the binary must
/// be `<data dir>/bin/<sha256>/alien-operator`, and the binary and every
/// directory from the data dir down to it must be owned by `owner_uid` and not
/// group- or world-writable.
#[cfg(unix)]
pub fn verify_trusted_program(data_dir: &Path, program: &Path, owner_uid: u32) -> Result<()> {
    verify_trusted_program_with(data_dir, program, owner_uid, &[0])
}

/// As `verify_trusted_program`; every directory above the data dir up to `/`
/// must be owned by one of `ancestor_uids` (root) and not group- or
/// world-writable unless sticky, so nobody can rename a parent and swap in
/// their own tree.
#[cfg(unix)]
fn verify_trusted_program_with(
    data_dir: &Path,
    program: &Path,
    owner_uid: u32,
    ancestor_uids: &[u32],
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let sha = sha256_of_stored_path(data_dir, program).ok_or_else(|| {
        AlienError::new(ErrorData::OperatorServiceError {
            message: format!(
                "The service program {} is not inside {}",
                program.display(),
                bin_dir(data_dir).display()
            ),
        })
    })?;
    if program != versioned_binary_path(data_dir, &sha) {
        return Err(AlienError::new(ErrorData::OperatorServiceError {
            message: format!("Unexpected service program path {}", program.display()),
        }));
    }
    let mut checked = vec![program.to_path_buf()];
    let mut dir = program.parent();
    while let Some(d) = dir {
        checked.push(d.to_path_buf());
        if d == data_dir {
            break;
        }
        dir = d.parent();
    }
    for path in checked {
        let meta = std::fs::symlink_metadata(&path)
            .into_alien_error()
            .context(io_error("inspect", &path))?;
        if meta.uid() != owner_uid
            || meta.permissions().mode() & 0o022 != 0
            || meta.file_type().is_symlink()
        {
            return Err(AlienError::new(ErrorData::OperatorServiceError {
                message: format!(
                    "Refusing to run {} as a service: {} is not owned by the service user or is writable by others",
                    program.display(),
                    path.display()
                ),
            }));
        }
    }
    for ancestor in data_dir.ancestors().skip(1) {
        // Follow links here: `/var` is a link to `/private/var` on macOS.
        let meta = std::fs::metadata(ancestor)
            .into_alien_error()
            .context(io_error("inspect", ancestor))?;
        let mode = meta.permissions().mode();
        let sticky = mode & 0o1000 != 0;
        if !ancestor_uids.contains(&meta.uid()) || (mode & 0o022 != 0 && !sticky) {
            return Err(AlienError::new(ErrorData::OperatorServiceError {
                message: format!(
                    "Refusing to install the service: {} (above the data directory {}) is not owned by root or can be changed by other users. Use a --data-dir under a root-owned path such as /var/lib.",
                    ancestor.display(),
                    data_dir.display()
                ),
            }));
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn verify_trusted_program(_: &Path, _: &Path, _: u32) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn embedded_url_wins_over_everything_but_the_explicit_override() {
        assert_eq!(
            select_source(None, Some("https://x/agents/a")),
            OperatorSource::Embedded("https://x/agents/a".into())
        );
        assert_eq!(
            select_source(Some("/tmp/op".into()), Some("https://x/agents/a")),
            OperatorSource::Override("/tmp/op".into())
        );
        assert_eq!(select_source(None, None), OperatorSource::Dev);
    }

    #[test]
    fn sha_comes_from_the_url_path() {
        let url = format!("https://packages.example.com/agents/{SHA}/linux-x64/alien-agent");
        assert_eq!(sha256_from_url(&url).as_deref(), Some(SHA));
        assert_eq!(
            sha256_from_url("https://packages.example.com/agents/latest/alien-agent"),
            None
        );
        // A 64-hex host label is not a checksum.
        assert_eq!(
            sha256_from_url(&format!("https://{SHA}.example.com/alien-agent")),
            None
        );
    }

    #[test]
    fn sha_mismatch_is_refused() {
        let good = sha256_hex(b"operator");
        assert!(verify_sha256(&good, b"operator").is_ok());
        let err = verify_sha256(&good, b"tampered").unwrap_err();
        assert!(err.to_string().contains("does not match its checksum"));
    }

    #[test]
    fn store_is_versioned_atomic_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let old = store_binary(data, "aaaa", b"old").unwrap();
        let new = store_binary(data, "bbbb", b"new").unwrap();
        assert_eq!(old, data.join("bin/aaaa/alien-operator"));
        assert_ne!(old, new);
        assert_eq!(std::fs::read(&old).unwrap(), b"old");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&new), 0o755);
            assert_eq!(mode(&bin_dir(data)), 0o700);
        }
        assert_eq!(sha256_of_stored_path(data, &new).as_deref(), Some("bbbb"));
        prune_old_binaries(data, "bbbb");
        assert!(!old.exists());
        assert!(new.exists());
        // No temp file is left behind.
        let leftovers: Vec<_> = std::fs::read_dir(new.parent().unwrap()).unwrap().collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn service_program_must_be_in_a_non_writable_owned_store() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("svc");
        let me = std::fs::metadata(dir.path()).unwrap().uid();
        let path = store_binary(&data, "cccc", b"x").unwrap();
        assert!(verify_trusted_program_with(&data, &path, me, &[me, 0]).is_ok());
        // Owned by someone else than the expected service user.
        assert!(verify_trusted_program_with(&data, &path, me + 1, &[me, 0]).is_err());
        // A user-writable location is never accepted.
        let home = dir.path().join(".alien/bin/alien-operator");
        std::fs::create_dir_all(home.parent().unwrap()).unwrap();
        std::fs::write(&home, b"x").unwrap();
        assert!(verify_trusted_program_with(&data, &home, me, &[me, 0]).is_err());
        // A group/world-writable directory on the path is refused.
        let bin = path.parent().unwrap();
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert!(verify_trusted_program_with(&data, &path, me, &[me, 0]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_parent_directory_the_user_owns_is_refused() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("home").join("svc");
        let me = std::fs::metadata(dir.path()).unwrap().uid();
        let path = store_binary(&data, "dddd", b"x").unwrap();
        // The data dir and binary belong to the service user, but the parents
        // belong to an ordinary user: they could rename a parent and swap the tree.
        assert!(verify_trusted_program_with(&data, &path, me, &[me + 1]).is_err());
        assert!(verify_trusted_program_with(&data, &path, me, &[me, 0]).is_ok());
    }
}
