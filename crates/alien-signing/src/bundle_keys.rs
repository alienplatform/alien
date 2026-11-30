//! The keys a manager signs air-gapped bundles with, as a chain of versions.
//!
//! A site first pins one Ed25519 key. To move to keys of other algorithms
//! without anyone pinning again by hand, the manager publishes
//! `bundle-keys/v1` versions:
//!
//! - version 1 holds the Ed25519 key the site already pins and one to four
//!   `ecdsa-p256+mldsa65` keys, and is signed by the Ed25519 key and by each
//!   of those keys;
//! - version n+1 names the digest of version n and holds no Ed25519 key;
//! - every version carries a `rotationThreshold` between 1 and its number of
//!   composite keys. Version n+1 must be signed by at least that many
//!   distinct keys of version n, and by every key that is new in version
//!   n+1, so a key nobody holds never enters the chain.
//!
//! So a site that pins the Ed25519 key learns the chain from one bundle,
//! and once it pins the chain, the Ed25519 key alone can no longer change
//! it. A lost key does not stop rotation while the threshold of keys that
//! remain can still sign.
//!
//! Each key of the newest version signs bundle manifests alone: any one of
//! them is enough, and every signature a manifest carries must verify. The
//! threshold applies only to rotation, the step that changes which keys
//! sign.
//!
//! Each version and each signed manifest is a [`SignedStatement`]: the
//! payload bytes in base64 beside the signatures, with the key's id as
//! `signer`. Signatures cover [`VERSION_DOMAIN`] or [`MANIFEST_DOMAIN`]
//! followed by the payload, so a version never verifies as a manifest or a
//! manifest as a version. A version's payload is a [`BundleKeysBody`], not
//! an [`crate::Envelope`]: it belongs to no project or signer list.
//!
//! A bundle can carry an old part of the chain as well as the newest one.
//! A site must therefore store the chain it has accepted and, from then on,
//! read it with [`BundleKeyChain::from_pinned`] and add each bundle's
//! versions with [`BundleKeyChain::extend`].
//! [`BundleKeyChain::from_legacy`] trusts what the bundle carries, so it is
//! only for a site that has no stored chain yet.

use alien_error::AlienError;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::envelope::{Signature, SignedStatement, MAX_PAYLOAD_BYTES, MAX_SIGNATURES};
use crate::error::{ErrorData, Result};
use crate::key::{Algorithm, PublicKey, SecretKey};

/// The `type` of every version.
pub const TYPE: &str = "bundle-keys/v1";
/// Most composite keys one version may hold; version 1 also holds the
/// Ed25519 key.
pub const MAX_KEYS: usize = 4;
/// Most versions a chain may hold.
pub const MAX_VERSIONS: usize = 64;
/// Largest version payload: four composite keys are about 11 kB.
const MAX_VERSION_BYTES: usize = 64 * 1024;
/// The prefix of an Ed25519 key or signature, as bundles have carried them.
pub const ED25519_PREFIX: &str = "ed25519:";
/// What signatures on a version cover before its payload.
pub const VERSION_DOMAIN: &[u8] = b"alien bundle-keys v1\0";
/// What signatures on a manifest cover before its bytes.
pub const MANIFEST_DOMAIN: &[u8] = b"alien bundle manifest v1\0";

/// One key of a version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundleKey {
    /// The key's name in signatures, unique in its version.
    pub id: String,
    /// `ed25519:<base64>` (version 1 only) or `ecdsa-p256+mldsa65:<base64>`.
    pub key: String,
}

/// The payload of one version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundleKeysBody {
    /// Always [`TYPE`].
    #[serde(rename = "type")]
    pub kind: String,
    /// 1 for the first version, then one more for each.
    pub version: u64,
    /// `sha256:<hex>` of the payload bytes of the version before; none for
    /// version 1.
    pub previous: Option<String>,
    /// The keys.
    pub keys: Vec<BundleKey>,
    /// How many distinct composite keys of this version must sign the next
    /// one: 1 to the number of composite keys here.
    pub rotation_threshold: u32,
}

impl BundleKeysBody {
    /// Version 1: the Ed25519 key sites pin today, as `legacy_id`, the keys
    /// that take over from it, and how many of them must sign version 2.
    pub fn first(
        legacy_id: &str,
        legacy_key: &str,
        keys: Vec<BundleKey>,
        rotation_threshold: u32,
    ) -> Self {
        let mut all = vec![BundleKey {
            id: legacy_id.to_string(),
            key: legacy_key.trim().to_string(),
        }];
        all.extend(keys);
        Self {
            kind: TYPE.to_string(),
            version: 1,
            previous: None,
            keys: all,
            rotation_threshold,
        }
    }

    /// The payload bytes. The same body always gives the same bytes, so
    /// every replica of a manager makes the same version 1.
    pub fn to_payload(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a bundle key version always serializes")
    }
}

/// The bytes a signature on the version with `payload` covers. Version 1's
/// Ed25519 signature is over these too.
pub fn version_message(payload: &[u8]) -> Vec<u8> {
    [VERSION_DOMAIN, payload].concat()
}

/// The bytes a signature on `manifest` covers.
pub fn manifest_message(manifest: &[u8]) -> Vec<u8> {
    [MANIFEST_DOMAIN, manifest].concat()
}

/// A version accepted into a chain.
#[derive(Debug, Clone)]
struct Accepted {
    statement: SignedStatement,
    digest: String,
    body: BundleKeysBody,
    /// The version's composite keys, by id.
    keys: Vec<(String, PublicKey)>,
}

/// A chain of versions, each authorized by the one before and version 1 by
/// the Ed25519 key in it.
#[derive(Debug, Clone)]
pub struct BundleKeyChain {
    versions: Vec<Accepted>,
}

impl BundleKeyChain {
    /// The chain a site that pins the Ed25519 key `pin` learns from a
    /// bundle's `statements` (versions 1..n, in order). Version 1 must hold
    /// `pin` and be signed by it.
    ///
    /// Only for a site with no stored chain: this trusts the newest version
    /// the bundle carries, so a bundle that carries only older versions
    /// brings back keys that were rotated out. Store the result and use
    /// [`Self::from_pinned`] and [`Self::extend`] from then on.
    pub fn from_legacy(pin: &str, statements: &[SignedStatement]) -> Result<Self> {
        let pin_bytes = ed25519_key(pin)?;
        let first = statements
            .first()
            .ok_or_else(|| refused(0, "the bundle carries no key versions"))?;
        let chain = Self::start(first)?;
        let legacy = legacy_key_of(&chain.versions[0].body)?;
        if ed25519_key(&legacy.key)?.as_ref() != pin_bytes.as_ref() {
            return Err(refused(1, "version 1 does not hold the pinned key"));
        }
        let mut chain = chain;
        chain.extend(&statements[1..])?;
        Ok(chain)
    }

    /// A chain as a site stored it (the Helm value `airgapped.bundleKeys`),
    /// every link checked again.
    pub fn from_pinned(statements: &[SignedStatement]) -> Result<Self> {
        let first = statements
            .first()
            .ok_or_else(|| refused(0, "the pinned chain is empty"))?;
        let mut chain = Self::start(first)?;
        chain.extend(&statements[1..])?;
        Ok(chain)
    }

    /// Version 1, checked against the Ed25519 key it holds and its own
    /// composite keys.
    fn start(statement: &SignedStatement) -> Result<Self> {
        let (bytes, digest, body) = open_version(statement)?;
        if body.version != 1 {
            return Err(refused(
                body.version,
                "the chain does not start at version 1",
            ));
        }
        let legacy = legacy_key_of(&body)?;
        let keys = composite_keys(&body)?;
        let message = version_message(&bytes);
        let mut legacy_signed = false;
        let mut signed = Vec::new();
        for signature in &statement.signatures {
            if signature.signer == legacy.id {
                if legacy_signed {
                    return Err(refused(1, format!("'{}' signed it twice", legacy.id)));
                }
                verify_ed25519(&legacy.key, &message, &signature.sig)
                    .map_err(|reason| refused(1, reason))?;
                legacy_signed = true;
            } else {
                let key = find(&keys, &signature.signer).ok_or_else(|| {
                    refused(
                        1,
                        format!("'{}' is not a key of version 1", signature.signer),
                    )
                })?;
                verify_once(&mut signed, signature, key, &message, 1)?;
            }
        }
        if !legacy_signed {
            return Err(refused(
                1,
                format!("version 1 is not signed by '{}'", legacy.id),
            ));
        }
        check_new_keys_signed(&keys, &signed, 1)?;
        Ok(Self {
            versions: vec![Accepted {
                statement: statement.clone(),
                digest,
                body,
                keys,
            }],
        })
    }

    /// Add the newer versions among `statements`. A statement of a version
    /// the chain already holds must be that version exactly; any other is a
    /// contradiction and refused. Nothing is added unless all of it checks.
    pub fn extend(&mut self, statements: &[SignedStatement]) -> Result<()> {
        let mut next = self.clone();
        for statement in statements {
            let (bytes, digest, body) = open_version(statement)?;
            let current = next.current();
            if body.version == 0 {
                return Err(refused(0, "there is no version 0"));
            }
            if body.version <= current.body.version {
                let held = &next.versions[(body.version - 1) as usize];
                if held.digest != digest {
                    return Err(refused(
                        body.version,
                        "it contradicts the version this site already trusts",
                    ));
                }
                continue;
            }
            if body.version != current.body.version + 1 {
                return Err(refused(
                    body.version,
                    format!("version {} is missing", current.body.version + 1),
                ));
            }
            if next.versions.len() >= MAX_VERSIONS {
                return Err(refused(
                    body.version,
                    format!("a chain holds at most {MAX_VERSIONS} versions"),
                ));
            }
            if body.previous.as_deref() != Some(current.digest.as_str()) {
                return Err(refused(
                    body.version,
                    "it does not name the version before it",
                ));
            }
            if body.keys.iter().any(|key| is_ed25519(&key.key)) {
                return Err(refused(
                    body.version,
                    "only version 1 may hold an Ed25519 key",
                ));
            }
            let keys = composite_keys(&body)?;
            check_rotation(statement, &bytes, current, &keys, body.version)?;
            next.versions.push(Accepted {
                statement: statement.clone(),
                digest,
                body,
                keys,
            });
        }
        *self = next;
        Ok(())
    }

    fn current(&self) -> &Accepted {
        self.versions.last().expect("a chain holds version 1")
    }

    /// The newest version.
    pub fn version(&self) -> u64 {
        self.current().body.version
    }

    /// `sha256:<hex>` of the newest version's payload: the same on every
    /// replica of a manager, though their signatures differ.
    pub fn current_digest(&self) -> &str {
        &self.current().digest
    }

    /// The newest version's body.
    pub fn current_body(&self) -> &BundleKeysBody {
        &self.current().body
    }

    /// Every version, oldest first, as stored and carried.
    pub fn statements(&self) -> Vec<SignedStatement> {
        self.versions
            .iter()
            .map(|version| version.statement.clone())
            .collect()
    }

    /// The Ed25519 key of version 1.
    pub fn legacy_key(&self) -> &str {
        &legacy_key_of(&self.versions[0].body)
            .expect("version 1 was checked to hold an Ed25519 key")
            .key
    }

    /// The body of the next version, holding `keys`, of which
    /// `rotation_threshold` must sign the version after it. At least the
    /// newest version's threshold of its keys, and every key new in `keys`,
    /// must sign it ([`sign_version`]).
    pub fn next_body(&self, keys: Vec<BundleKey>, rotation_threshold: u32) -> BundleKeysBody {
        BundleKeysBody {
            kind: TYPE.to_string(),
            version: self.version() + 1,
            previous: Some(self.current().digest.clone()),
            keys,
            rotation_threshold,
        }
    }

    /// The manifest bytes inside `signed`, if it carries at least one
    /// signature and every one is a valid signature by a composite key of
    /// the newest version. One key is enough. Ed25519 never signs a
    /// manifest here.
    pub fn verify_manifest(&self, signed: &SignedStatement) -> Result<Vec<u8>> {
        if signed.payload.len() > MAX_PAYLOAD_BYTES / 3 * 4 + 4 {
            return Err(manifest_refused("the manifest is too large"));
        }
        let bytes = STANDARD
            .decode(&signed.payload)
            .map_err(|_| manifest_refused("the manifest is not valid base64"))?;
        if signed.signatures.is_empty() {
            return Err(manifest_refused("the manifest is not signed"));
        }
        if signed.signatures.len() > MAX_SIGNATURES {
            return Err(manifest_refused(format!(
                "the manifest carries more than {MAX_SIGNATURES} signatures"
            )));
        }
        let current = self.current();
        let message = manifest_message(&bytes);
        for signature in &signed.signatures {
            let key = find(&current.keys, &signature.signer).ok_or_else(|| {
                manifest_refused(format!(
                    "'{}' is not a key of bundle key version {}",
                    signature.signer, current.body.version
                ))
            })?;
            key.verify(&message, &signature.sig).map_err(|error| {
                manifest_refused(format!(
                    "the signature of '{}' does not verify: {error}",
                    signature.signer
                ))
            })?;
        }
        Ok(bytes)
    }
}

/// `body` signed by its composite `signers` (id and key). For version 1
/// these are all of its composite keys, and the Ed25519 key's signature over
/// [`version_message`] is added beside them. For version n+1 they are at
/// least version n's threshold of its keys and every key new in `body`.
pub fn sign_version(
    body: &BundleKeysBody,
    signers: &[(&str, &SecretKey)],
) -> Result<SignedStatement> {
    let payload = body.to_payload();
    sign(&payload, &version_message(&payload), signers)
}

/// `manifest` signed by `signers` (id and key) of the newest version.
pub fn sign_manifest(manifest: &[u8], signers: &[(&str, &SecretKey)]) -> Result<SignedStatement> {
    sign(manifest, &manifest_message(manifest), signers)
}

fn sign(payload: &[u8], message: &[u8], signers: &[(&str, &SecretKey)]) -> Result<SignedStatement> {
    let mut statement = SignedStatement::new(payload);
    for (id, key) in signers {
        statement.signatures.push(Signature {
            signer: (*id).to_string(),
            sig: key.try_sign(message)?,
        });
    }
    Ok(statement)
}

/// Decode a version's payload and check its body on its own.
fn open_version(statement: &SignedStatement) -> Result<(Vec<u8>, String, BundleKeysBody)> {
    if statement.payload.len() > MAX_VERSION_BYTES / 3 * 4 + 4 {
        return Err(refused(0, "the version is too large"));
    }
    if statement.signatures.len() > MAX_SIGNATURES {
        return Err(refused(
            0,
            format!("a version carries at most {MAX_SIGNATURES} signatures"),
        ));
    }
    let bytes = STANDARD
        .decode(&statement.payload)
        .map_err(|_| refused(0, "the version is not valid base64"))?;
    let body: BundleKeysBody = serde_json::from_slice(&bytes).map_err(|error| {
        refused(
            0,
            format!("the version is not a bundle key version: {error}"),
        )
    })?;
    let version = body.version;
    if body.kind != TYPE {
        return Err(refused(version, format!("the type is not '{TYPE}'")));
    }
    if (version == 1) != body.previous.is_none() {
        return Err(refused(version, "only version 1 has no previous version"));
    }
    // Version 1 holds the Ed25519 key beside its composite keys.
    let most = MAX_KEYS + usize::from(version == 1);
    if body.keys.is_empty() || body.keys.len() > most {
        return Err(refused(
            version,
            format!("version {version} holds 1 to {most} keys"),
        ));
    }
    for (index, key) in body.keys.iter().enumerate() {
        if key.id.is_empty() {
            return Err(refused(version, "a key has an empty id"));
        }
        if body.keys[..index]
            .iter()
            .any(|other| other.id == key.id || other.key == key.key)
        {
            return Err(refused(
                version,
                format!("the key '{}' is listed twice", key.id),
            ));
        }
    }
    let digest = format!("sha256:{}", hex::encode(Sha256::digest(&bytes)));
    Ok((bytes, digest, body))
}

/// Version 1's one Ed25519 key.
fn legacy_key_of(body: &BundleKeysBody) -> Result<&BundleKey> {
    let mut legacy = body.keys.iter().filter(|key| is_ed25519(&key.key));
    match (legacy.next(), legacy.next()) {
        (Some(key), None) => Ok(key),
        (None, _) => Err(refused(
            body.version,
            "version 1 must hold the Ed25519 key sites pin",
        )),
        (Some(_), Some(_)) => Err(refused(
            body.version,
            "version 1 holds more than one Ed25519 key",
        )),
    }
}

/// The version's composite keys; it must hold at least one, and no key of
/// another algorithm besides version 1's Ed25519 key.
fn composite_keys(body: &BundleKeysBody) -> Result<Vec<(String, PublicKey)>> {
    let mut keys = Vec::new();
    for key in &body.keys {
        if is_ed25519(&key.key) {
            continue;
        }
        let parsed = PublicKey::parse(&key.key).map_err(|error| {
            refused(
                body.version,
                format!("the key '{}' is invalid: {error}", key.id),
            )
        })?;
        if parsed.algorithm() != Algorithm::EcdsaP256MlDsa65 {
            return Err(refused(
                body.version,
                format!(
                    "the key '{}' is {}; bundle keys are {}",
                    key.id,
                    parsed.algorithm(),
                    Algorithm::EcdsaP256MlDsa65
                ),
            ));
        }
        keys.push((key.id.clone(), parsed));
    }
    if keys.is_empty() {
        return Err(refused(
            body.version,
            format!(
                "a version holds at least one {} key",
                Algorithm::EcdsaP256MlDsa65
            ),
        ));
    }
    let threshold = body.rotation_threshold as usize;
    if threshold == 0 || threshold > keys.len() {
        return Err(refused(
            body.version,
            format!(
                "rotation threshold {threshold} must be between 1 and its {} composite keys",
                keys.len()
            ),
        ));
    }
    Ok(keys)
}

fn find<'a>(keys: &'a [(String, PublicKey)], id: &str) -> Option<&'a PublicKey> {
    keys.iter()
        .find(|(key_id, _)| key_id == id)
        .map(|(_, key)| key)
}

/// Check `signature` by `key`, once per signer; record the signer in
/// `signed`.
fn verify_once(
    signed: &mut Vec<String>,
    signature: &Signature,
    key: &PublicKey,
    message: &[u8],
    version: u64,
) -> Result<()> {
    if signed.contains(&signature.signer) {
        return Err(refused(
            version,
            format!("'{}' signed it twice", signature.signer),
        ));
    }
    key.verify(message, &signature.sig).map_err(|error| {
        refused(
            version,
            format!(
                "the signature of '{}' does not verify: {error}",
                signature.signer
            ),
        )
    })?;
    signed.push(signature.signer.clone());
    Ok(())
}

/// Every key in `new` signed (proof that someone holds it).
fn check_new_keys_signed(
    new: &[(String, PublicKey)],
    signed: &[String],
    version: u64,
) -> Result<()> {
    for (id, _) in new {
        if !signed.contains(id) {
            return Err(refused(
                version,
                format!("the new key '{id}' did not sign it"),
            ));
        }
    }
    Ok(())
}

/// Version n+1 (`keys`, signed in `statement`) against version n
/// (`previous`): at least version n's threshold of its keys signed, every key
/// new in version n+1 signed, and every signature verifies.
fn check_rotation(
    statement: &SignedStatement,
    bytes: &[u8],
    previous: &Accepted,
    keys: &[(String, PublicKey)],
    version: u64,
) -> Result<()> {
    // An id that both versions hold names one key, so a signature's signer
    // is never ambiguous.
    for (id, key) in keys {
        if find(&previous.keys, id).is_some_and(|old| old != key) {
            return Err(refused(
                version,
                format!(
                    "the id '{id}' names another key than in version {}",
                    version - 1
                ),
            ));
        }
    }
    let new: Vec<(String, PublicKey)> = keys
        .iter()
        .filter(|(_, key)| !previous.keys.iter().any(|(_, old)| old == key))
        .cloned()
        .collect();
    let message = version_message(bytes);
    let mut signed = Vec::new();
    let mut by_previous = 0usize;
    for signature in &statement.signatures {
        let (key, is_previous) = match find(&previous.keys, &signature.signer) {
            Some(key) => (key, true),
            None => (
                find(&new, &signature.signer).ok_or_else(|| {
                    refused(
                        version,
                        format!(
                            "'{}' is not a key of version {} or a new key of version {version}",
                            signature.signer,
                            version - 1
                        ),
                    )
                })?,
                false,
            ),
        };
        verify_once(&mut signed, signature, key, &message, version)?;
        if is_previous {
            by_previous += 1;
        }
    }
    let threshold = previous.body.rotation_threshold as usize;
    if by_previous < threshold {
        return Err(refused(
            version,
            format!(
                "it is signed by {by_previous} keys of version {}, which needs {threshold}",
                version - 1
            ),
        ));
    }
    check_new_keys_signed(&new, &signed, version)
}

fn is_ed25519(key: &str) -> bool {
    key.trim().starts_with(ED25519_PREFIX)
}

fn ed25519_key(text: &str) -> Result<ed25519_compact::PublicKey> {
    let bytes = ed25519_bytes(text).map_err(|reason| refused(0, reason))?;
    ed25519_compact::PublicKey::from_slice(&bytes)
        .map_err(|_| refused(0, "the Ed25519 key is not 32 bytes"))
}

fn ed25519_bytes(text: &str) -> std::result::Result<Vec<u8>, &'static str> {
    let encoded = text
        .trim()
        .strip_prefix(ED25519_PREFIX)
        .ok_or("an Ed25519 key or signature starts with 'ed25519:'")?;
    STANDARD
        .decode(encoded)
        .map_err(|_| "the Ed25519 key or signature is not valid base64")
}

fn verify_ed25519(key: &str, message: &[u8], signature: &str) -> std::result::Result<(), String> {
    let key = ed25519_compact::PublicKey::from_slice(&ed25519_bytes(key)?)
        .map_err(|_| "the Ed25519 key is not 32 bytes".to_string())?;
    let signature = ed25519_compact::Signature::from_slice(&ed25519_bytes(signature)?)
        .map_err(|_| "the Ed25519 signature is not 64 bytes".to_string())?;
    key.verify(message, &signature)
        .map_err(|_| "the Ed25519 signature does not match the signed bytes".to_string())
}

fn refused(version: u64, reason: impl Into<String>) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::BundleKeysRefused {
        version,
        reason: reason.into(),
    })
}

fn manifest_refused(reason: impl Into<String>) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::BundleManifestRefused {
        reason: reason.into(),
    })
}
