//! The bundle key chain: a site that pins the Ed25519 key learns the chain
//! from a bundle, and every way a version or a manifest can be wrong is
//! refused with its reason.

use alien_signing::bundle_keys::{self, BundleKey, BundleKeyChain, BundleKeysBody};
use alien_signing::{SecretKey, Signature, SignedStatement};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

struct Legacy(ed25519_compact::KeyPair);

impl Legacy {
    fn new(seed: u8) -> Self {
        Self(ed25519_compact::KeyPair::from_seed(
            ed25519_compact::Seed::new([seed; 32]),
        ))
    }

    fn public(&self) -> String {
        format!("ed25519:{}", STANDARD.encode(self.0.pk.as_ref()))
    }

    fn sign(&self, message: &[u8]) -> String {
        format!("ed25519:{}", STANDARD.encode(self.0.sk.sign(message, None)))
    }

    /// Version 1 for `body`, signed as `legacy`.
    fn sign_version(&self, body: &BundleKeysBody) -> SignedStatement {
        let payload = body.to_payload();
        let mut statement = SignedStatement::new(&payload);
        statement.signatures.push(Signature {
            signer: "legacy".to_string(),
            sig: self.sign(&payload),
        });
        statement
    }
}

fn hybrid(seed: u8) -> SecretKey {
    SecretKey::hybrid_from_secret_bytes(&[seed; 32], &[seed; 32]).unwrap()
}

fn entry(id: &str, key: &SecretKey) -> BundleKey {
    BundleKey {
        id: id.to_string(),
        key: key.public_key().as_str().to_string(),
    }
}

struct Fixture {
    legacy: Legacy,
    first: SecretKey,
    second: SecretKey,
    v1: SignedStatement,
    v2: SignedStatement,
}

fn fixture() -> Fixture {
    let legacy = Legacy::new(1);
    let first = hybrid(2);
    let second = hybrid(3);
    let v1 = legacy.sign_version(&BundleKeysBody::first(
        "legacy",
        &legacy.public(),
        vec![entry("k1", &first)],
    ));
    let chain = BundleKeyChain::from_legacy(&legacy.public(), std::slice::from_ref(&v1)).unwrap();
    let v2 = bundle_keys::sign_version(
        &chain.next_body(vec![entry("k2", &second)]),
        &[("k1", &first)],
    )
    .unwrap();
    Fixture {
        legacy,
        first,
        second,
        v1,
        v2,
    }
}

fn refused<T: std::fmt::Debug>(result: alien_signing::Result<T>) -> String {
    let error = result.expect_err("must be refused");
    assert!(
        error.code == "SIGNING_BUNDLE_KEYS_REFUSED"
            || error.code == "SIGNING_BUNDLE_MANIFEST_REFUSED",
        "{}: {}",
        error.code,
        error.message
    );
    error.message
}

fn assert_refused<T: std::fmt::Debug>(result: alien_signing::Result<T>, reason: &str) {
    let message = refused(result);
    assert!(
        message.contains(reason),
        "{message:?} does not say {reason:?}"
    );
}

#[test]
fn a_legacy_pin_learns_the_chain_and_trusts_only_its_newest_keys() {
    let f = fixture();
    let chain =
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), f.v2.clone()]).unwrap();
    assert_eq!(chain.version(), 2);
    assert_eq!(chain.legacy_key(), f.legacy.public());

    let manifest = br#"{"formatVersion":1,"files":{}}"#;
    let signed = bundle_keys::sign_manifest(manifest, &[("k2", &f.second)]).unwrap();
    assert_eq!(chain.verify_manifest(&signed).unwrap(), manifest);

    // A key of version 1 no longer signs manifests once version 2 exists.
    let by_old = bundle_keys::sign_manifest(manifest, &[("k1", &f.first)]).unwrap();
    assert_refused(
        chain.verify_manifest(&by_old),
        "'k1' is not a key of bundle key version 2",
    );

    // The stored chain reads back as the same chain.
    let stored = chain.statements();
    let pinned = BundleKeyChain::from_pinned(&stored).unwrap();
    assert_eq!(pinned.version(), 2);
    assert_eq!(pinned.verify_manifest(&signed).unwrap(), manifest);
}

#[test]
fn version_1_is_the_same_bytes_every_time() {
    // Every replica of a manager makes version 1 on its own; Ed25519 and the
    // body's serialization are deterministic, so they agree.
    let f = fixture();
    let again = Legacy::new(1).sign_version(&BundleKeysBody::first(
        "legacy",
        &f.legacy.public(),
        vec![entry("k1", &hybrid(2))],
    ));
    assert_eq!(again, f.v1);
}

#[test]
fn a_pinned_chain_extends_with_newer_versions_and_skips_held_ones() {
    let f = fixture();
    let mut chain = BundleKeyChain::from_pinned(std::slice::from_ref(&f.v1)).unwrap();
    chain.extend(&[f.v1.clone(), f.v2.clone()]).unwrap();
    assert_eq!(chain.version(), 2);
    chain.extend(&[f.v1.clone(), f.v2.clone()]).unwrap();
    assert_eq!(chain.version(), 2);
}

#[test]
fn version_1_must_hold_the_pinned_key_and_be_signed_by_it() {
    let f = fixture();
    let other = Legacy::new(9);
    assert_refused(
        BundleKeyChain::from_legacy(&other.public(), std::slice::from_ref(&f.v1)),
        "version 1 does not hold the pinned key",
    );

    // Holds the pinned key but is signed by another Ed25519 key.
    let body = BundleKeysBody::first("legacy", &f.legacy.public(), vec![entry("k1", &f.first)]);
    let forged = other.sign_version(&body);
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[forged]),
        "the Ed25519 signature does not match the signed bytes",
    );

    // Signed by the pinned key but under another id, or by a second signer too.
    let mut renamed = f.v1.clone();
    renamed.signatures[0].signer = "k1".to_string();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[renamed]),
        "version 1 must be signed by 'legacy' alone",
    );
    let mut extra = f.v1.clone();
    extra.signatures.push(Signature {
        signer: "k1".to_string(),
        sig: f.first.sign(&body.to_payload()),
    });
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[extra]),
        "version 1 must be signed by 'legacy' alone",
    );

    // A changed byte after signing.
    let mut changed = body.clone();
    changed.keys[1].id = "k9".to_string();
    let mut tampered = f.v1.clone();
    tampered.payload = STANDARD.encode(changed.to_payload());
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[tampered]),
        "the Ed25519 signature does not match the signed bytes",
    );
}

#[test]
fn version_1_needs_one_ed25519_key_and_a_composite_one() {
    let legacy = Legacy::new(1);
    let only_legacy =
        legacy.sign_version(&BundleKeysBody::first("legacy", &legacy.public(), vec![]));
    assert_refused(
        BundleKeyChain::from_legacy(&legacy.public(), &[only_legacy]),
        "a version holds at least one ecdsa-p256+mldsa65 key",
    );

    let p256 = SecretKey::from_secret_bytes(&[4; 32]).unwrap();
    let classical = legacy.sign_version(&BundleKeysBody::first(
        "legacy",
        &legacy.public(),
        vec![entry("k1", &p256)],
    ));
    assert_refused(
        BundleKeyChain::from_legacy(&legacy.public(), &[classical]),
        "the key 'k1' is ecdsa-p256; bundle keys are ecdsa-p256+mldsa65",
    );

    let two_legacy = legacy.sign_version(&BundleKeysBody::first(
        "legacy",
        &legacy.public(),
        vec![
            BundleKey {
                id: "legacy2".to_string(),
                key: Legacy::new(5).public(),
            },
            entry("k1", &hybrid(2)),
        ],
    ));
    assert_refused(
        BundleKeyChain::from_legacy(&legacy.public(), &[two_legacy]),
        "version 1 holds more than one Ed25519 key",
    );

    let doubled = legacy.sign_version(&BundleKeysBody::first(
        "legacy",
        &legacy.public(),
        vec![entry("k1", &hybrid(2)), entry("k1", &hybrid(3))],
    ));
    assert_refused(
        BundleKeyChain::from_legacy(&legacy.public(), &[doubled]),
        "the key 'k1' is listed twice",
    );

    let mut no_start =
        BundleKeysBody::first("legacy", &legacy.public(), vec![entry("k1", &hybrid(2))]);
    no_start.version = 2;
    no_start.previous = Some("sha256:00".to_string());
    assert_refused(
        BundleKeyChain::from_legacy(&legacy.public(), &[legacy.sign_version(&no_start)]),
        "the chain does not start at version 1",
    );
}

#[test]
fn the_ed25519_key_alone_cannot_make_the_next_version() {
    let f = fixture();
    let chain =
        BundleKeyChain::from_legacy(&f.legacy.public(), std::slice::from_ref(&f.v1)).unwrap();
    let body = chain.next_body(vec![entry("k9", &hybrid(9))]);
    let payload = body.to_payload();
    let mut by_legacy = SignedStatement::new(&payload);
    by_legacy.signatures.push(Signature {
        signer: "legacy".to_string(),
        sig: f.legacy.sign(&payload),
    });
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), by_legacy]),
        "'legacy' is not a key of version 1",
    );

    let unsigned = SignedStatement::new(&payload);
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), unsigned]),
        "it is not signed by 'k1' of version 1",
    );
}

#[test]
fn later_versions_hold_no_ed25519_key_and_name_the_one_before() {
    let f = fixture();
    let chain =
        BundleKeyChain::from_legacy(&f.legacy.public(), std::slice::from_ref(&f.v1)).unwrap();

    let keeps_legacy = chain.next_body(vec![
        BundleKey {
            id: "legacy".to_string(),
            key: f.legacy.public(),
        },
        entry("k2", &f.second),
    ]);
    let keeps_legacy = bundle_keys::sign_version(&keeps_legacy, &[("k1", &f.first)]).unwrap();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), keeps_legacy]),
        "only version 1 may hold an Ed25519 key",
    );

    let mut wrong_previous = chain.next_body(vec![entry("k2", &f.second)]);
    wrong_previous.previous = Some(format!("sha256:{}", "0".repeat(64)));
    let wrong_previous = bundle_keys::sign_version(&wrong_previous, &[("k1", &f.first)]).unwrap();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), wrong_previous]),
        "it does not name the version before it",
    );

    let mut skips = chain.next_body(vec![entry("k2", &f.second)]);
    skips.version = 3;
    let skips = bundle_keys::sign_version(&skips, &[("k1", &f.first)]).unwrap();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), skips]),
        "version 2 is missing",
    );

    let twice = bundle_keys::sign_version(
        &chain.next_body(vec![entry("k2", &f.second)]),
        &[("k1", &f.first), ("k1", &f.first)],
    )
    .unwrap();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), twice]),
        "'k1' signed it twice",
    );

    let stranger = bundle_keys::sign_version(
        &chain.next_body(vec![entry("k2", &f.second)]),
        &[("k1", &f.first), ("k2", &f.second)],
    )
    .unwrap();
    assert_refused(
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), stranger]),
        "'k2' is not a key of version 1",
    );
}

#[test]
fn a_contradicting_version_is_refused_and_changes_nothing() {
    let f = fixture();
    let mut chain =
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), f.v2.clone()]).unwrap();
    // Another version 2, properly signed by version 1's key: a fork.
    let fork = BundleKeyChain::from_legacy(&f.legacy.public(), std::slice::from_ref(&f.v1))
        .unwrap()
        .next_body(vec![entry("k9", &hybrid(9))]);
    let fork = bundle_keys::sign_version(&fork, &[("k1", &f.first)]).unwrap();
    assert_refused(
        chain.extend(&[f.v1.clone(), fork]),
        "it contradicts the version this site already trusts",
    );

    // A good version 3 after a bad statement is not taken either.
    let v3 = bundle_keys::sign_version(
        &chain.next_body(vec![entry("k3", &hybrid(4))]),
        &[("k2", &f.second)],
    )
    .unwrap();
    let mut bad = v3.clone();
    bad.payload = "not base64!".to_string();
    assert_refused(
        chain.extend(&[v3.clone(), bad]),
        "the version is not valid base64",
    );
    assert_eq!(chain.version(), 2);
    chain.extend(&[v3]).unwrap();
    assert_eq!(chain.version(), 3);
}

#[test]
fn a_manifest_needs_valid_composite_signatures_by_the_newest_keys() {
    let f = fixture();
    let chain =
        BundleKeyChain::from_legacy(&f.legacy.public(), &[f.v1.clone(), f.v2.clone()]).unwrap();
    let manifest = b"manifest bytes";

    let unsigned = SignedStatement::new(manifest);
    assert_refused(
        chain.verify_manifest(&unsigned),
        "the manifest is not signed",
    );

    let mut by_legacy = SignedStatement::new(manifest);
    by_legacy.signatures.push(Signature {
        signer: "legacy".to_string(),
        sig: f.legacy.sign(manifest),
    });
    assert_refused(
        chain.verify_manifest(&by_legacy),
        "'legacy' is not a key of bundle key version 2",
    );

    let mut changed = bundle_keys::sign_manifest(manifest, &[("k2", &f.second)]).unwrap();
    changed.payload = STANDARD.encode(b"manifest bytez");
    assert_refused(
        chain.verify_manifest(&changed),
        "the signature of 'k2' does not verify",
    );

    // One valid signature and one that isn't: refused, not "any one will do".
    let good = bundle_keys::sign_manifest(manifest, &[("k2", &f.second)]).unwrap();
    let mut mixed = good.clone();
    mixed.signatures.push(Signature {
        signer: "k2".to_string(),
        sig: f.first.sign(manifest),
    });
    assert_refused(
        chain.verify_manifest(&mixed),
        "the signature of 'k2' does not verify",
    );

    // Only the ECDSA half of a composite signature, as a bare P-256 one.
    let text = &good.signatures[0].sig;
    let (_, bytes) = alien_signing::key::parse_text(text, true).unwrap();
    let ecdsa_only = STANDARD.encode(&bytes[alien_signing::hybrid::MLDSA_SIGNATURE_BYTES..]);
    let mut stripped = good.clone();
    stripped.signatures[0].sig = ecdsa_only;
    assert_refused(
        chain.verify_manifest(&stripped),
        "the signature of 'k2' does not verify",
    );
}
