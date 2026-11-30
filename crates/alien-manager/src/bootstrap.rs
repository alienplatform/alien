//! First-start setup shared by the `alien-manager` binary and `alien serve`:
//! the admin token, the key that signs command responses, and the key that
//! signs air-gapped bundles.

use std::path::Path;

use alien_core::bundle_signature::{BundleSigner, BundleSigningKey};
use alien_error::{AlienError, Context, IntoAlienError};
use sha2::{Digest, Sha256};

use crate::error::{ErrorData, Result};
use crate::traits::{CreateTokenParams, TokenStore, TokenType};

/// Environment variable that supplies the admin token (for example from a
/// Kubernetes Secret or a cloud secret store) instead of generating one.
pub const ADMIN_TOKEN_ENV: &str = "ALIEN_ADMIN_TOKEN";

/// Admin token file written by earlier versions of the manager image.
const LEGACY_ADMIN_TOKEN_FILE: &str = "admin-token";

/// Key that signs command responses, generated once per state directory.
const SIGNING_KEY_FILE: &str = "response-signing-key";

/// Key that signs bounded runtime capabilities. It persists so capabilities
/// issued before a restart stay valid until their own short deadline.
const RUNTIME_CAPABILITY_KEY_FILE: &str = "runtime-capability-key";

/// Seed of the key that signs air-gapped bundles, generated once per state
/// directory. Environments trust its public key, so it must persist.
const BUNDLE_SIGNING_KEY_FILE: &str = "bundle-signing-key";

/// The `ecdsa-p256+mldsa65` key of the bundle key chain, as PKCS#8 PEM,
/// generated once per state directory beside [`BUNDLE_SIGNING_KEY_FILE`].
const BUNDLE_KEY_CHAIN_KEY_FILE: &str = "bundle-signing-key-v2";

/// How the admin token was established on this start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdminToken {
    /// Generated now. Shown once; only its hash is stored.
    Generated(String),
    /// Supplied through [`ADMIN_TOKEN_ENV`] and registered.
    Provided,
    /// Already registered by an earlier start.
    Existing,
}

/// Make sure an admin token exists.
///
/// A token in [`ADMIN_TOKEN_ENV`] is registered if it isn't already, so an
/// installation can manage the token as a secret. Otherwise the first start
/// generates one; later starts keep the registered token.
pub async fn ensure_admin_token(
    token_store: &dyn TokenStore,
    state_dir: &Path,
    provided: Option<String>,
) -> Result<AdminToken> {
    if let Some(token) = provided.filter(|token| !token.trim().is_empty()) {
        let token = token.trim().to_string();
        if !token.starts_with(TokenType::Admin.prefix()) {
            return Err(AlienError::new(ErrorData::ServerInitFailed {
                reason: format!(
                    "{ADMIN_TOKEN_ENV} must start with {}",
                    TokenType::Admin.prefix()
                ),
            }));
        }
        register(token_store, &token).await?;
        return Ok(AdminToken::Provided);
    }

    // Earlier images kept the token in a file; keep honoring it.
    let legacy = state_dir.join(LEGACY_ADMIN_TOKEN_FILE);
    if let Ok(token) = std::fs::read_to_string(&legacy) {
        register(token_store, token.trim()).await?;
        return Ok(AdminToken::Existing);
    }

    let has_admin = token_store
        .list_tokens()
        .await
        .context(ErrorData::ServerInitFailed {
            reason: "Failed to list tokens".to_string(),
        })?
        .iter()
        .any(|token| token.token_type == TokenType::Admin);
    if has_admin {
        return Ok(AdminToken::Existing);
    }

    let token = format!(
        "{}{}",
        TokenType::Admin.prefix(),
        uuid::Uuid::new_v4().simple()
    );
    register(token_store, &token).await?;
    Ok(AdminToken::Generated(token))
}

async fn register(token_store: &dyn TokenStore, token: &str) -> Result<()> {
    let key_hash = hex::encode(Sha256::digest(token.as_bytes()));
    let known =
        token_store
            .validate_token(&key_hash)
            .await
            .context(ErrorData::ServerInitFailed {
                reason: "Failed to check the admin token".to_string(),
            })?;
    if known.is_some() {
        return Ok(());
    }
    token_store
        .create_token(CreateTokenParams {
            token_type: TokenType::Admin,
            key_prefix: token[..12.min(token.len())].to_string(),
            key_hash,
            deployment_group_id: None,
            deployment_id: None,
        })
        .await
        .context(ErrorData::ServerInitFailed {
            reason: "Failed to register the admin token".to_string(),
        })?;
    Ok(())
}

/// The key that signs command responses: read from the state directory, or
/// generated and stored (owner-only) on first start.
pub fn response_signing_key(state_dir: &Path) -> Result<Vec<u8>> {
    secret_file_32(&state_dir.join(SIGNING_KEY_FILE)).map(|key| key.to_vec())
}

/// The key that signs runtime capabilities: read from the state directory, or
/// generated and stored (owner-only) on first start.
pub fn runtime_capability_key(state_dir: &Path) -> Result<[u8; 32]> {
    secret_file_32(&state_dir.join(RUNTIME_CAPABILITY_KEY_FILE))
}

/// The key that signs air-gapped bundles: read from the state directory, or
/// generated and stored (owner-only) on first start.
pub fn bundle_signing_key(state_dir: &Path) -> Result<BundleSigningKey> {
    let seed = secret_file_32(&state_dir.join(BUNDLE_SIGNING_KEY_FILE))?;
    Ok(BundleSigningKey::from_seed(seed))
}

/// The keys that sign air-gapped bundles: the Ed25519 key of
/// [`bundle_signing_key`] and the composite key of the bundle key chain,
/// each read from the state directory or generated and stored (owner-only)
/// on first start.
pub fn bundle_signer(state_dir: &Path) -> Result<BundleSigner> {
    let legacy = bundle_signing_key(state_dir)?;
    let composite = composite_key_file(&state_dir.join(BUNDLE_KEY_CHAIN_KEY_FILE))?;
    BundleSigner::with_composite(legacy, composite).context(ErrorData::ServerInitFailed {
        reason: "Failed to set up the bundle key chain".to_string(),
    })
}

/// Read an `ecdsa-p256+mldsa65` key (PKCS#8 PEM) from `path`, creating it
/// (owner-only) when missing.
fn composite_key_file(path: &Path) -> Result<alien_signing::SecretKey> {
    let init_failed = |reason: String| ErrorData::ServerInitFailed { reason };
    match std::fs::read_to_string(path) {
        Ok(pem) => {
            let key = alien_signing::SecretKey::from_pkcs8_pem(&pem).context(init_failed(
                format!("{} is not a valid key", path.display()),
            ))?;
            if key.algorithm() != alien_signing::Algorithm::EcdsaP256MlDsa65 {
                return Err(AlienError::new(init_failed(format!(
                    "{} is not an ecdsa-p256+mldsa65 key",
                    path.display()
                ))));
            }
            return Ok(key);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AlienError::new(init_failed(format!(
                "Failed to read {}: {e}",
                path.display()
            ))))
        }
    }
    let key = alien_signing::SecretKey::generate_hybrid()
        .context(init_failed("Failed to generate the bundle key".to_string()))?;
    let pem = zeroize::Zeroizing::new(
        key.to_pkcs8_pem()
            .context(init_failed("Failed to encode the bundle key".to_string()))?,
    );
    alien_core::file_utils::write_secret_file(path, pem.as_bytes())
        .into_alien_error()
        .context(init_failed(format!("Failed to write {}", path.display())))?;
    Ok(key)
}

/// Read a 32-byte secret from `path`, creating it (owner-only) when missing.
fn secret_file_32(path: &Path) -> Result<[u8; 32]> {
    match std::fs::read(path) {
        Ok(bytes) => {
            return bytes.try_into().map_err(|_| {
                AlienError::new(ErrorData::ServerInitFailed {
                    reason: format!("{} is not a 32-byte key", path.display()),
                })
            })
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(AlienError::new(ErrorData::ServerInitFailed {
                reason: format!("Failed to read {}: {e}", path.display()),
            }))
        }
    }
    let key: [u8; 32] = rand::random();
    alien_core::file_utils::write_secret_file(path, &key)
        .into_alien_error()
        .context(ErrorData::ServerInitFailed {
            reason: format!("Failed to write {}", path.display()),
        })?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bundle_signer_keeps_its_keys_across_starts() {
        let dir = tempfile::tempdir().unwrap();
        let first = bundle_signer(dir.path()).unwrap();
        let again = bundle_signer(dir.path()).unwrap();
        assert_eq!(first.public_key(), again.public_key());
        let digest = |signer: &BundleSigner| {
            alien_signing::BundleKeyChain::from_pinned(&signer.key_chain().unwrap())
                .unwrap()
                .current_digest()
                .to_string()
        };
        assert_eq!(digest(&first), digest(&again));
        // The Ed25519 key sites already pin is the one of earlier versions.
        assert_eq!(
            bundle_signing_key(dir.path()).unwrap().public_key(),
            first.public_key()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(dir.path().join(BUNDLE_KEY_CHAIN_KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "the key file must be owner-only");
        }
    }

    #[test]
    fn a_bundle_key_file_of_another_type_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p256 = alien_signing::SecretKey::generate().unwrap();
        std::fs::write(
            dir.path().join(BUNDLE_KEY_CHAIN_KEY_FILE),
            p256.to_pkcs8_pem().unwrap(),
        )
        .unwrap();
        bundle_signer(dir.path()).expect_err("a P-256 key alone must not sign the chain");
    }
}
