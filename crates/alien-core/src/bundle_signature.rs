//! Signatures on air-gapped bundles.
//!
//! A manager signs each bundle's manifest, which lists the SHA-256 of every
//! other file in the bundle. The environment verifies the signature before
//! applying anything, so a bundle altered on its way in is rejected.
//!
//! Two ways of signing travel side by side:
//!
//! - `manifest.sig`: one Ed25519 signature over all of `manifest.json`, as
//!   every version of the deploy CLI reads it. Keys and signatures are text:
//!   `ed25519:<base64>`.
//! - the `signed` field inside `manifest.json` ([`SignedManifest`]): the
//!   manifest without that field, signed by the manager's keys of the
//!   [`bundle_keys`] chain, and the chain itself. Older tools ignore the
//!   field, and the Ed25519 signature covers it.
//!
//! A site trusts either the Ed25519 key ([`BundleTrust::Legacy`]) or a chain
//! it accepted before ([`BundleTrust::Chain`]). [`verify_manifest`] checks a
//! bundle against that and returns what the site trusts afterwards: a site
//! that pins the Ed25519 key learns the chain from its first bundle that
//! carries one.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ed25519_compact::{KeyPair, PublicKey, Seed, Signature};
use serde::{Deserialize, Serialize};

use crate::error::{ErrorData, Result};
use alien_error::{AlienError, Context as _};
use alien_signing::bundle_keys::{self, BundleKey, BundleKeyChain, BundleKeysBody};
use alien_signing::{SecretKey, SignedStatement};

const PREFIX: &str = "ed25519:";

/// A manager's bundle signing key.
pub struct BundleSigningKey(KeyPair);

impl std::fmt::Debug for BundleSigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("BundleSigningKey")
            .field(&self.public_key())
            .finish()
    }
}

impl BundleSigningKey {
    /// The key for a 32-byte seed.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self(KeyPair::from_seed(Seed::new(seed)))
    }

    /// The public key, as the environment is given it.
    pub fn public_key(&self) -> String {
        format!("{PREFIX}{}", STANDARD.encode(self.0.pk.as_ref()))
    }

    /// Sign `message` (a bundle manifest).
    pub fn sign(&self, message: &[u8]) -> String {
        format!("{PREFIX}{}", STANDARD.encode(self.0.sk.sign(message, None)))
    }
}

/// Check that `signature` over `message` was made with `public_key`.
pub fn verify(public_key: &str, message: &[u8], signature: &str) -> Result<()> {
    let key = decode(public_key, "public key")?;
    let key = PublicKey::from_slice(&key).map_err(|_| invalid("the public key is malformed"))?;
    let signature = decode(signature, "signature")?;
    let signature =
        Signature::from_slice(&signature).map_err(|_| invalid("the signature is malformed"))?;
    key.verify(message, &signature).map_err(|_| {
        invalid("the bundle was not signed by the trusted key, or was changed after signing")
    })
}

fn decode(value: &str, what: &str) -> Result<Vec<u8>> {
    let encoded = value
        .trim()
        .strip_prefix(PREFIX)
        .ok_or_else(|| invalid(&format!("the {what} must start with '{PREFIX}'")))?;
    STANDARD
        .decode(encoded)
        .map_err(|_| invalid(&format!("the {what} is not valid base64")))
}

fn invalid(reason: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::BundleSignatureInvalid {
        reason: reason.to_string(),
    })
}

/// The field of `manifest.json` that holds [`SignedManifest`].
pub const SIGNED_FIELD: &str = "signed";

/// The id of the Ed25519 key in version 1 of a manager's chain.
pub const LEGACY_KEY_ID: &str = "legacy";

/// What a bundle manifest carries in [`SIGNED_FIELD`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SignedManifest {
    /// The manifest without this field, signed by keys of the chain's newest
    /// version.
    pub manifest: SignedStatement,
    /// The chain, version 1 first.
    pub key_chain: Vec<SignedStatement>,
}

/// A manager's bundle signing keys: the Ed25519 key sites pin first and,
/// when it has one, the `ecdsa-p256+mldsa65` key of its chain.
pub struct BundleSigner {
    legacy: BundleSigningKey,
    composite: Option<(String, SecretKey, BundleKeyChain)>,
}

impl std::fmt::Debug for BundleSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BundleSigner")
            .field("legacy", &self.legacy.public_key())
            .field(
                "composite",
                &self.composite.as_ref().map(|(id, _, _)| id.as_str()),
            )
            .finish()
    }
}

/// What a manager returns for one manifest.
#[derive(Debug, Clone)]
pub struct SignedBundle {
    /// `manifest.json` as the bundle carries it.
    pub manifest: Vec<u8>,
    /// `manifest.sig`: the Ed25519 signature over [`Self::manifest`].
    pub signature: String,
    /// The Ed25519 public key.
    pub public_key: String,
    /// The chain the manifest carries, when it carries one.
    pub key_chain: Option<Vec<SignedStatement>>,
}

impl BundleSigner {
    /// A signer with only the Ed25519 key: manifests carry no chain.
    pub fn legacy(legacy: BundleSigningKey) -> Self {
        Self {
            legacy,
            composite: None,
        }
    }

    /// A signer with the Ed25519 key and the composite key `composite`.
    /// Version 1 of the chain holds both and is signed by both. Its payload
    /// depends only on the two public keys, so every replica of a manager
    /// with the same keys makes the same version 1.
    pub fn with_composite(legacy: BundleSigningKey, composite: SecretKey) -> Result<Self> {
        if composite.algorithm() != alien_signing::Algorithm::EcdsaP256MlDsa65 {
            return Err(invalid("the bundle key must be an ecdsa-p256+mldsa65 key"));
        }
        let id = composite_id(&composite);
        let body = BundleKeysBody::first(
            LEGACY_KEY_ID,
            &legacy.public_key(),
            vec![BundleKey {
                id: id.clone(),
                key: composite.public_key().as_str().to_string(),
            }],
            1,
        );
        let mut statement = bundle_keys::sign_version(&body, &[(id.as_str(), &composite)])
            .context(ErrorData::BundleSignatureInvalid {
                reason: "signing bundle key version 1 failed".to_string(),
            })?;
        statement.signatures.insert(
            0,
            alien_signing::Signature {
                signer: LEGACY_KEY_ID.to_string(),
                sig: legacy.sign(&bundle_keys::version_message(&body.to_payload())),
            },
        );
        let chain = BundleKeyChain::from_legacy(&legacy.public_key(), &[statement]).context(
            ErrorData::BundleSignatureInvalid {
                reason: "bundle key version 1 does not verify".to_string(),
            },
        )?;
        Ok(Self {
            legacy,
            composite: Some((id, composite, chain)),
        })
    }

    /// The Ed25519 public key.
    pub fn public_key(&self) -> String {
        self.legacy.public_key()
    }

    /// The chain, when this signer has a composite key.
    pub fn key_chain(&self) -> Option<Vec<SignedStatement>> {
        self.composite
            .as_ref()
            .map(|(_, _, chain)| chain.statements())
    }

    /// Sign `manifest` (JSON, without [`SIGNED_FIELD`]). With `chain` and a
    /// composite key, the result carries [`SignedManifest`]; otherwise it is
    /// `manifest` as given. Either way `manifest.sig` covers the result.
    pub fn sign(&self, manifest: &[u8], chain: bool) -> Result<SignedBundle> {
        let Some((id, key, keys)) = self.composite.as_ref().filter(|_| chain) else {
            return Ok(SignedBundle {
                manifest: manifest.to_vec(),
                signature: self.legacy.sign(manifest),
                public_key: self.legacy.public_key(),
                key_chain: None,
            });
        };
        let mut value: serde_json::Map<String, serde_json::Value> =
            serde_json::from_slice(manifest)
                .map_err(|_| invalid("the manifest is not a JSON object"))?;
        if value.contains_key(SIGNED_FIELD) {
            return Err(invalid(&format!(
                "the manifest already holds '{SIGNED_FIELD}'"
            )));
        }
        let signed = SignedManifest {
            manifest: bundle_keys::sign_manifest(manifest, &[(id.as_str(), key)]).context(
                ErrorData::BundleSignatureInvalid {
                    reason: "signing the manifest failed".to_string(),
                },
            )?,
            key_chain: keys.statements(),
        };
        value.insert(
            SIGNED_FIELD.to_string(),
            serde_json::to_value(&signed).expect("a signed manifest always serializes"),
        );
        let outer =
            serde_json::to_vec_pretty(&value).expect("a JSON object always serializes again");
        Ok(SignedBundle {
            signature: self.legacy.sign(&outer),
            manifest: outer,
            public_key: self.legacy.public_key(),
            key_chain: Some(signed.key_chain),
        })
    }
}

/// The id of a composite key in a manager's chain, from its fingerprint.
fn composite_id(key: &SecretKey) -> String {
    let fingerprint = key.public_key().fingerprint();
    let hex = fingerprint.trim_start_matches("SHA256:");
    format!("bundle-{}", &hex[..16])
}

/// What a site trusts bundles to be signed by.
#[derive(Debug, Clone)]
pub enum BundleTrust {
    /// The manager's Ed25519 key, `ed25519:<base64>`.
    Legacy(String),
    /// A chain the site accepted.
    Chain(BundleKeyChain),
}

impl BundleTrust {
    /// The trust of a stored chain (its statements, version 1 first), every
    /// link checked again.
    pub fn from_chain(statements: &[SignedStatement]) -> Result<Self> {
        BundleKeyChain::from_pinned(statements)
            .map(Self::Chain)
            .context(ErrorData::BundleSignatureInvalid {
                reason: "the stored bundle key chain does not verify".to_string(),
            })
    }

    /// A short text that changes whenever what is trusted changes: the key,
    /// or the chain's newest version and its digest.
    pub fn identity(&self) -> String {
        match self {
            Self::Legacy(key) => key.trim().to_string(),
            Self::Chain(chain) => format!(
                "bundle-keys v{} {}",
                chain.version(),
                chain.current_digest()
            ),
        }
    }

    /// The chain's statements, for a site to store.
    pub fn chain_statements(&self) -> Option<Vec<SignedStatement>> {
        match self {
            Self::Legacy(_) => None,
            Self::Chain(chain) => Some(chain.statements()),
        }
    }

    /// The Ed25519 key: the pinned one, or the one version 1 holds.
    pub fn legacy_key(&self) -> &str {
        match self {
            Self::Legacy(key) => key.trim(),
            Self::Chain(chain) => chain.legacy_key(),
        }
    }
}

/// A manifest that verified.
#[derive(Debug, Clone)]
pub struct VerifiedManifest {
    /// The signed manifest bytes: for a bundle that carries a chain, the
    /// manifest without [`SIGNED_FIELD`].
    pub manifest: Vec<u8>,
    /// What the site trusts after this bundle.
    pub trust: BundleTrust,
}

/// Check `manifest` (all of `manifest.json`) and `legacy_signature`
/// (`manifest.sig`, when the bundle has it) against `trust`.
///
/// - A manifest that carries [`SIGNED_FIELD`] must hold a chain that
///   `trust` accepts and a signature by a key of its newest version, over
///   exactly the rest of the manifest. `manifest.sig` is then not needed.
/// - A manifest without it verifies only against an Ed25519 pin, by
///   `manifest.sig`. A site that trusts a chain refuses it.
pub fn verify_manifest(
    trust: &BundleTrust,
    manifest: &[u8],
    legacy_signature: Option<&str>,
) -> Result<VerifiedManifest> {
    let mut outer: serde_json::Map<String, serde_json::Value> = serde_json::from_slice(manifest)
        .map_err(|_| invalid("manifest.json is not a JSON object"))?;
    let Some(signed) = outer.remove(SIGNED_FIELD) else {
        return match trust {
            BundleTrust::Legacy(key) => {
                let signature = legacy_signature
                    .ok_or_else(|| invalid("the bundle is not signed (no manifest.sig)"))?;
                verify(key, manifest, signature)?;
                Ok(VerifiedManifest {
                    manifest: manifest.to_vec(),
                    trust: trust.clone(),
                })
            }
            BundleTrust::Chain(_) => Err(invalid(
                "this site trusts the manager's bundle key chain, and the bundle carries none: it was made by an alien-deploy that is too old. Update alien-deploy on the online side and download the update again",
            )),
        };
    };
    let signed: SignedManifest = serde_json::from_value(signed)
        .map_err(|_| invalid(&format!("'{SIGNED_FIELD}' in manifest.json is not valid")))?;
    let chain = match trust {
        BundleTrust::Legacy(pin) => BundleKeyChain::from_legacy(pin, &signed.key_chain),
        BundleTrust::Chain(chain) => {
            let mut chain = chain.clone();
            chain.extend(&signed.key_chain).map(|()| chain)
        }
    }
    .context(ErrorData::BundleSignatureInvalid {
        reason: "the bundle's key chain is not one this site trusts".to_string(),
    })?;
    let inner =
        chain
            .verify_manifest(&signed.manifest)
            .context(ErrorData::BundleSignatureInvalid {
                reason: "the manifest is not signed by the manager's current bundle key"
                    .to_string(),
            })?;
    let inner_value: serde_json::Value =
        serde_json::from_slice(&inner).map_err(|_| invalid("the signed manifest is not JSON"))?;
    if inner_value != serde_json::Value::Object(outer) {
        return Err(invalid(
            "manifest.json differs from the manifest the manager signed",
        ));
    }
    Ok(VerifiedManifest {
        manifest: inner,
        trust: BundleTrust::Chain(chain),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signed_manifest_verifies() {
        let key = BundleSigningKey::from_seed([3; 32]);
        let signature = key.sign(b"manifest");
        verify(&key.public_key(), b"manifest", &signature).expect("signature must verify");
    }

    #[test]
    fn a_changed_manifest_is_rejected() {
        let key = BundleSigningKey::from_seed([3; 32]);
        let signature = key.sign(b"manifest");
        let error = verify(&key.public_key(), b"manifest!", &signature)
            .expect_err("a changed manifest must not verify");
        assert_eq!(error.code, "BUNDLE_SIGNATURE_INVALID");
    }

    #[test]
    fn another_key_is_rejected() {
        let signature = BundleSigningKey::from_seed([3; 32]).sign(b"manifest");
        let other = BundleSigningKey::from_seed([4; 32]).public_key();
        verify(&other, b"manifest", &signature).expect_err("another key must not verify");
    }

    #[test]
    fn malformed_input_is_rejected_without_panicking() {
        let key = BundleSigningKey::from_seed([3; 32]);
        let signature = key.sign(b"manifest");
        for (public_key, signature) in [
            ("ed25519:not-base64!", signature.as_str()),
            ("rsa:AAAA", signature.as_str()),
            ("ed25519:AAAA", signature.as_str()),
            (key.public_key().as_str(), "ed25519:AAAA"),
        ] {
            verify(public_key, b"manifest", signature).expect_err("malformed input must fail");
        }
    }

    fn composite(seed: u8) -> SecretKey {
        SecretKey::hybrid_from_secret_bytes(&[seed; 32], &[seed; 32]).unwrap()
    }

    fn manifest(files: &str) -> Vec<u8> {
        serde_json::to_vec_pretty(&serde_json::json!({
            "formatVersion": 1,
            "deploymentId": "dep_1",
            "files": {"target.json": files},
        }))
        .unwrap()
    }

    fn signer() -> BundleSigner {
        BundleSigner::with_composite(BundleSigningKey::from_seed([3; 32]), composite(7)).unwrap()
    }

    #[test]
    fn a_legacy_pin_learns_the_chain_and_then_needs_it() {
        let signer = signer();
        let pin = BundleTrust::Legacy(signer.public_key());
        let bundle = signer.sign(&manifest("aa"), true).unwrap();

        // Today's tools read manifest.sig over all of manifest.json and
        // ignore the new field.
        verify(&pin.identity(), &bundle.manifest, &bundle.signature).unwrap();

        let verified = verify_manifest(&pin, &bundle.manifest, None).unwrap();
        assert_eq!(verified.manifest, manifest("aa"));
        let BundleTrust::Chain(chain) = &verified.trust else {
            panic!("the site must move to the chain");
        };
        assert_eq!(chain.version(), 1);
        assert_eq!(verified.trust.legacy_key(), signer.public_key());

        let stored = BundleTrust::from_chain(&verified.trust.chain_statements().unwrap()).unwrap();
        let next = signer.sign(&manifest("bb"), true).unwrap();
        let again = verify_manifest(&stored, &next.manifest, None).unwrap();
        assert_eq!(again.manifest, manifest("bb"));
        assert_eq!(again.trust.identity(), stored.identity());

        // Once a site trusts the chain, Ed25519 alone is not enough.
        let legacy_only = signer.sign(&manifest("cc"), false).unwrap();
        verify_manifest(&pin, &legacy_only.manifest, Some(&legacy_only.signature)).unwrap();
        let error = verify_manifest(&stored, &legacy_only.manifest, Some(&legacy_only.signature))
            .unwrap_err();
        assert!(error.message.contains("too old"), "{}", error.message);
    }

    #[test]
    fn replicas_with_the_same_keys_make_the_same_chain() {
        let first = signer();
        let second = signer();
        let trust = verify_manifest(
            &BundleTrust::Legacy(first.public_key()),
            &first.sign(&manifest("aa"), true).unwrap().manifest,
            None,
        )
        .unwrap()
        .trust;
        let other = second.sign(&manifest("bb"), true).unwrap();
        verify_manifest(&trust, &other.manifest, None).unwrap();
    }

    #[test]
    fn a_legacy_only_signer_signs_as_before() {
        let signer = BundleSigner::legacy(BundleSigningKey::from_seed([3; 32]));
        let bundle = signer.sign(&manifest("aa"), true).unwrap();
        assert_eq!(bundle.manifest, manifest("aa"));
        assert!(bundle.key_chain.is_none());
        let verified = verify_manifest(
            &BundleTrust::Legacy(signer.public_key()),
            &bundle.manifest,
            Some(&bundle.signature),
        )
        .unwrap();
        assert!(matches!(verified.trust, BundleTrust::Legacy(_)));
        let error = verify_manifest(
            &BundleTrust::Legacy(signer.public_key()),
            &bundle.manifest,
            None,
        )
        .unwrap_err();
        assert!(error.message.contains("not signed"), "{}", error.message);
    }

    /// Rewrite the outer manifest with `edit` and sign it again with the
    /// Ed25519 key, as someone holding only that key could.
    fn tampered(
        signer: &BundleSigner,
        legacy: &BundleSigningKey,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> (Vec<u8>, String) {
        let bundle = signer.sign(&manifest("aa"), true).unwrap();
        let mut value: serde_json::Value = serde_json::from_slice(&bundle.manifest).unwrap();
        edit(&mut value);
        let bytes = serde_json::to_vec(&value).unwrap();
        let signature = legacy.sign(&bytes);
        (bytes, signature)
    }

    #[test]
    fn every_way_a_chain_bundle_can_be_wrong_is_refused() {
        let signer = signer();
        let legacy = BundleSigningKey::from_seed([3; 32]);
        let pin = BundleTrust::Legacy(signer.public_key());
        let chain = verify_manifest(
            &pin,
            &signer.sign(&manifest("aa"), true).unwrap().manifest,
            None,
        )
        .unwrap()
        .trust;

        type Edit = Box<dyn FnOnce(&mut serde_json::Value)>;
        let cases: Vec<(&str, Edit)> = vec![
            (
                "files outside the signed manifest differ",
                Box::new(|value| value["files"]["target.json"] = "bb".into()),
            ),
            (
                "a field outside the signed manifest is added",
                Box::new(|value| value["telemetryAck"] = 5.into()),
            ),
            (
                "the composite signature is removed",
                Box::new(|value| value["signed"]["manifest"]["signatures"] = serde_json::json!([])),
            ),
            (
                "the signed field is not readable",
                Box::new(|value| value["signed"] = "yes".into()),
            ),
        ];
        for (case, edit) in cases {
            let (bytes, signature) = tampered(&signer, &legacy, edit);
            for trust in [&pin, &chain] {
                assert!(
                    verify_manifest(trust, &bytes, Some(&signature)).is_err(),
                    "{case} must be refused"
                );
            }
        }

        // A site that stores the chain needs none in the bundle; a site that
        // pins the Ed25519 key cannot learn it then.
        let (bytes, signature) = tampered(&signer, &legacy, |value| {
            value["signed"]["keyChain"] = serde_json::json!([])
        });
        verify_manifest(&chain, &bytes, Some(&signature)).unwrap();
        verify_manifest(&pin, &bytes, Some(&signature))
            .expect_err("a pin cannot accept a bundle without the chain once it carries 'signed'");
    }

    #[test]
    fn a_chain_from_another_manager_is_refused() {
        let signer = signer();
        let pin = BundleTrust::Legacy(signer.public_key());
        let chain = verify_manifest(
            &pin,
            &signer.sign(&manifest("aa"), true).unwrap().manifest,
            None,
        )
        .unwrap()
        .trust;

        // Same Ed25519 key, another composite key: version 1 differs.
        let forked =
            BundleSigner::with_composite(BundleSigningKey::from_seed([3; 32]), composite(8))
                .unwrap();
        let bundle = forked.sign(&manifest("aa"), true).unwrap();
        verify_manifest(&chain, &bundle.manifest, None)
            .expect_err("a version 1 that contradicts the stored one must be refused");

        // Another Ed25519 key: the pin refuses version 1.
        let other =
            BundleSigner::with_composite(BundleSigningKey::from_seed([4; 32]), composite(7))
                .unwrap();
        let bundle = other.sign(&manifest("aa"), true).unwrap();
        verify_manifest(&pin, &bundle.manifest, None)
            .expect_err("a chain the pinned key did not sign must be refused");
    }

    #[test]
    fn a_manifest_that_already_holds_the_field_is_not_signed() {
        let mut value: serde_json::Value = serde_json::from_slice(&manifest("aa")).unwrap();
        value[SIGNED_FIELD] = serde_json::json!({});
        signer()
            .sign(&serde_json::to_vec(&value).unwrap(), true)
            .expect_err("the manager must not sign over a signed field it did not write");
    }
}
