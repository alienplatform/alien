//! Known-answer tests from the standard vectors in `tests/vectors/` (see its
//! README for sources). The composite cases run through this crate's own key
//! types; the ML-DSA-65 and ECDSA cases run through the libraries it uses
//! for each half, and the ECDSA ones through `PublicKey` too.

use alien_signing::{hybrid, Algorithm, PublicKey, SecretKey};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, ExpandedSigningKey, MlDsa65, VerifyingKey};
use serde_json::Value;
use sha2::Digest as _;

fn vectors(name: &str) -> Value {
    let path = format!("{}/tests/vectors/{name}", env!("CARGO_MANIFEST_DIR"));
    let mut bytes = std::fs::read(&path).unwrap();
    if name.ends_with(".gz") {
        let mut inflated = Vec::new();
        std::io::Read::read_to_end(
            &mut flate2::read::GzDecoder::new(bytes.as_slice()),
            &mut inflated,
        )
        .unwrap();
        bytes = inflated;
    }
    serde_json::from_slice(&bytes).unwrap()
}

fn unhex(value: &Value) -> Vec<u8> {
    hex::decode(value.as_str().unwrap()).unwrap()
}

fn unbase64(value: &Value) -> Vec<u8> {
    STANDARD.decode(value.as_str().unwrap()).unwrap()
}

fn mldsa_signature(bytes: &[u8]) -> Option<ml_dsa::Signature<MlDsa65>> {
    let encoded = EncodedSignature::<MlDsa65>::try_from(bytes).ok()?;
    ml_dsa::Signature::decode(&encoded)
}

fn mldsa_public(bytes: &[u8]) -> Option<VerifyingKey<MlDsa65>> {
    let encoded = EncodedVerifyingKey::<MlDsa65>::try_from(bytes).ok()?;
    Some(VerifyingKey::decode(&encoded))
}

fn cases<'a>(file: &'a Value) -> impl Iterator<Item = (&'a Value, &'a Value)> + 'a {
    file["testGroups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|group| {
            group["tests"]
                .as_array()
                .unwrap()
                .iter()
                .map(move |case| (group, case))
        })
}

#[test]
fn rfc_10073_composite_vectors() {
    let file = vectors("rfc10073-mldsa65-ecdsa-p256-sha512.json");
    let case = &file["test"];
    assert_eq!(case["tcId"], "id-MLDSA65-ECDSA-P256-SHA512");
    let message = unbase64(&file["m"]);
    let text = format!("ecdsa-p256+mldsa65:{}", case["pk"].as_str().unwrap());

    // The RFC's public key parses and keeps its exact bytes.
    let public = PublicKey::parse(&text).unwrap();
    assert_eq!(public.algorithm(), Algorithm::EcdsaP256MlDsa65);
    assert_eq!(public.as_str(), text);

    // Its signature over m, with the empty context this crate uses, verifies.
    let signature = hybrid_text(&unbase64(&case["s"]));
    public.verify(&message, &signature).unwrap();
    // The one made with a context string is over another M', so it doesn't.
    let with_context = hybrid_text(&unbase64(&case["sWithContext"]));
    public
        .verify(&message, &with_context)
        .expect_err("a signature with another context");

    // The fingerprint is over the SubjectPublicKeyInfo the RFC's own
    // certificate carries.
    let certificate = unbase64(&case["x5c"]);
    let spki_start = certificate
        .windows(16)
        .position(|window| {
            window
                == [
                    0x30, 0x82, 0x07, 0xf2, 0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05,
                    0x07, 0x06, 0x2d,
                ]
        })
        .expect("the certificate holds the composite SubjectPublicKeyInfo");
    let spki = &certificate[spki_start..spki_start + 4 + 0x7f2];
    assert_eq!(
        public.fingerprint(),
        format!("SHA256:{}", hex::encode(sha2::Sha256::digest(spki)))
    );

    // Key generation from the RFC's private key (ML-DSA seed, then the
    // RFC 5915 ECPrivateKey) gives its public key, and our signature verifies.
    let private = unbase64(&case["sk"]);
    let (seed, ec_private_key) = private.split_at(32);
    let scalar = p256::SecretKey::from_sec1_der(ec_private_key)
        .unwrap()
        .to_bytes();
    let key =
        SecretKey::hybrid_from_secret_bytes(seed.try_into().unwrap(), &scalar.into()).unwrap();
    assert_eq!(key.public_key(), public);
    public.verify(&message, &key.sign(&message)).unwrap();
}

fn hybrid_text(signature: &[u8]) -> String {
    alien_signing::key::hybrid_signature_text(signature)
}

#[test]
fn acvp_ml_dsa_65_key_generation() {
    let file = vectors("acvp-ml-dsa-65-keygen.json");
    let mut count = 0;
    for (group, case) in cases(&file) {
        assert_eq!(group["parameterSet"], "ML-DSA-65");
        let seed: [u8; 32] = unhex(&case["seed"]).try_into().unwrap();
        let key = hybrid::MlDsaKey::from_seed(&seed);
        assert_eq!(
            key.public_key_bytes(),
            unhex(&case["pk"]),
            "tcId {}",
            case["tcId"]
        );
        #[expect(deprecated, reason = "ACVP gives the expanded key to compare")]
        let expanded = ml_dsa::SigningKey::<MlDsa65>::from_seed(&seed.into())
            .expanded_key()
            .to_expanded();
        assert_eq!(
            expanded.to_vec(),
            unhex(&case["sk"]),
            "tcId {}",
            case["tcId"]
        );
        count += 1;
    }
    assert_eq!(count, 25);
}

#[test]
fn acvp_ml_dsa_65_signature_generation() {
    let file = vectors("acvp-ml-dsa-65-siggen.json");
    let mut count = 0;
    for (group, case) in cases(&file) {
        assert_eq!(group["parameterSet"], "ML-DSA-65");
        assert_eq!(group["deterministic"], true);
        let expanded = unhex(&case["sk"]);
        #[expect(deprecated, reason = "ACVP gives only the expanded key")]
        let key =
            ExpandedSigningKey::<MlDsa65>::from_expanded(expanded.as_slice().try_into().unwrap());
        let signature = key
            .sign_deterministic(&unhex(&case["message"]), &unhex(&case["context"]))
            .unwrap();
        assert_eq!(
            signature.encode().to_vec(),
            unhex(&case["signature"]),
            "tcId {}",
            case["tcId"]
        );
        count += 1;
    }
    assert_eq!(count, 15);
}

#[test]
fn acvp_ml_dsa_65_signature_verification() {
    let file = vectors("acvp-ml-dsa-65-sigver.json");
    let mut count = 0;
    for (group, case) in cases(&file) {
        assert_eq!(group["parameterSet"], "ML-DSA-65");
        let key = mldsa_public(&unhex(&case["pk"])).unwrap();
        let valid = mldsa_signature(&unhex(&case["signature"])).is_some_and(|signature| {
            key.verify_with_context(
                &unhex(&case["message"]),
                &unhex(&case["context"]),
                &signature,
            )
        });
        assert_eq!(
            valid,
            case["testPassed"].as_bool().unwrap(),
            "tcId {}: {}",
            case["tcId"],
            case["reason"]
        );
        count += 1;
    }
    assert_eq!(count, 15);
}

#[test]
fn wycheproof_ml_dsa_65_verification() {
    let file = vectors("mldsa_65_verify_test.json.gz");
    let mut count = 0;
    for (group, case) in cases(&file) {
        let context = case.get("ctx").map(unhex).unwrap_or_default();
        let valid = mldsa_public(&unhex(&group["publicKey"])).is_some_and(|key| {
            mldsa_signature(&unhex(&case["sig"])).is_some_and(|signature| {
                key.verify_with_context(&unhex(&case["msg"]), &context, &signature)
            })
        });
        assert_eq!(
            valid,
            case["result"] == "valid",
            "tcId {}: {}",
            case["tcId"],
            case["comment"]
        );
        count += 1;
    }
    assert!(count > 50, "{count} cases");
}

#[test]
fn wycheproof_ml_dsa_65_signing_from_seed() {
    let file = vectors("mldsa_65_sign_seed_test.json");
    let mut count = 0;
    for (group, case) in cases(&file) {
        let expected_valid = case["result"] == "valid";
        let label = format!("tcId {}: {}", case["tcId"], case["comment"]);
        let Ok(seed) = <[u8; 32]>::try_from(unhex(&group["privateSeed"])) else {
            assert!(!expected_valid, "{label}");
            count += 1;
            continue;
        };
        let key = ml_dsa::SigningKey::<MlDsa65>::from_seed(&seed.into());
        assert_eq!(
            hybrid::MlDsaKey::from_seed(&seed).public_key_bytes(),
            unhex(&group["publicKey"]),
            "{label}"
        );
        let context = case.get("ctx").map(unhex).unwrap_or_default();
        if case.get("rnd").is_some() {
            // Hedged signatures: the crate draws its own randomness, so check
            // that the expected signature verifies, over μ or the message.
            use ml_dsa::signature::Keypair as _;
            let public = key.verifying_key();
            let verified =
                mldsa_signature(&unhex(&case["sig"])).is_some_and(|signature| {
                    match case.get("mu") {
                        Some(mu) => {
                            let mu: [u8; 64] = unhex(mu).try_into().unwrap();
                            public.verify_mu(&mu.into(), &signature)
                        }
                        None => {
                            public.verify_with_context(&unhex(&case["msg"]), &context, &signature)
                        }
                    }
                });
            assert_eq!(verified, expected_valid, "{label}");
            count += 1;
            continue;
        }
        let signed = if let Some(mu) = case.get("mu") {
            let mu: [u8; 64] = unhex(mu).try_into().unwrap();
            Some(
                key.expanded_key()
                    .sign_mu_deterministic(&mu.into())
                    .encode()
                    .to_vec(),
            )
        } else {
            key.expanded_key()
                .sign_deterministic(&unhex(&case["msg"]), &context)
                .ok()
                .map(|signature| signature.encode().to_vec())
        };
        match signed {
            Some(signature) => {
                assert!(expected_valid, "{label}");
                assert_eq!(signature, unhex(&case["sig"]), "{label}");
            }
            None => assert!(!expected_valid, "{label}"),
        }
        count += 1;
    }
    assert!(count > 20, "{count} cases");
}

#[test]
fn wycheproof_ecdsa_p256_through_public_key() {
    let file = vectors("ecdsa_secp256r1_sha256_test.json");
    let mut count = 0;
    for (group, case) in cases(&file) {
        let key = PublicKey::parse(&format!(
            "ecdsa-p256:{}",
            STANDARD.encode(unhex(&group["publicKeyDer"]))
        ))
        .unwrap();
        let verified = key
            .verify(&unhex(&case["msg"]), &STANDARD.encode(unhex(&case["sig"])))
            .is_ok();
        let label = format!("tcId {}: {}", case["tcId"], case["comment"]);
        match case["result"].as_str().unwrap() {
            "valid" => assert!(verified, "{label}"),
            "invalid" => assert!(!verified, "{label}"),
            _ => {}
        }
        count += 1;
    }
    assert!(count > 300, "{count} cases");
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn acvp_ml_kem_768_decapsulation_and_key_check() {
    // The session channel's KEM (aws-lc-rs). ACVP has no deterministic
    // encapsulation entry point in aws-lc-rs, so encapsulation is covered by
    // decapsulating what it produces in the session tests.
    use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
    let file = vectors("acvp-ml-kem-768-encapdecap.json");
    let (mut decapsulated, mut checked) = (0, 0);
    for (group, case) in cases(&file) {
        assert_eq!(group["parameterSet"], "ML-KEM-768");
        match group["function"].as_str().unwrap() {
            "decapsulation" => {
                let key = DecapsulationKey::new(&ML_KEM_768, &unhex(&case["dk"])).unwrap();
                let secret = key
                    .decapsulate(Ciphertext::from(unhex(&case["c"]).as_slice()))
                    .unwrap();
                // Includes changed ciphertexts, which give the implicit
                // rejection secret rather than an error.
                assert_eq!(secret.as_ref(), unhex(&case["k"]), "tcId {}", case["tcId"]);
                decapsulated += 1;
            }
            "encapsulationKeyCheck" => {
                // aws-lc-rs runs FIPS 203's modulus check when it
                // encapsulates, not when it reads the key: a key that fails
                // it parses, but nothing can be encapsulated to it.
                let accepted = EncapsulationKey::new(&ML_KEM_768, &unhex(&case["ek"]))
                    .is_ok_and(|key| key.encapsulate().is_ok());
                // And the session channel refuses such a key.
                assert_eq!(
                    alien_signing::session::encapsulate(&STANDARD.encode(unhex(&case["ek"])))
                        .is_ok(),
                    accepted
                );
                assert_eq!(
                    accepted,
                    case["testPassed"].as_bool().unwrap(),
                    "tcId {} ({})",
                    case["tcId"],
                    case["reason"]
                );
                checked += 1;
            }
            other => panic!("unexpected function {other}"),
        }
    }
    assert_eq!((decapsulated, checked), (10, 10));
}
