//! ML-DSA-65 from this crate's library (RustCrypto `ml-dsa`) against a second,
//! independent implementation (`fips204`): the same seed gives the same key,
//! deterministic signing gives the same bytes, and each verifies what the
//! other signs, over random messages and context strings. The composite
//! cases check that a `fips204` ML-DSA half joins a `PublicKey` signature and
//! that this crate's composite halves verify in `fips204`.

use alien_signing::{hybrid, PublicKey, SecretKey};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _};
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa65};
use p256::ecdsa::signature::Signer as _;

const ROUNDS: usize = 32;

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).unwrap();
    bytes
}

fn random_vec(max: usize) -> Vec<u8> {
    let [a, b] = random::<2>();
    let mut bytes = vec![0u8; usize::from(u16::from_le_bytes([a, b])) % (max + 1)];
    getrandom::fill(&mut bytes).unwrap();
    bytes
}

fn rustcrypto_key(seed: &[u8; 32]) -> ml_dsa::SigningKey<MlDsa65> {
    ml_dsa::SigningKey::from_seed(&(*seed).into())
}

fn rustcrypto_public(bytes: &[u8]) -> ml_dsa::VerifyingKey<MlDsa65> {
    ml_dsa::VerifyingKey::decode(&EncodedVerifyingKey::<MlDsa65>::try_from(bytes).unwrap())
}

fn rustcrypto_signature(bytes: &[u8]) -> ml_dsa::Signature<MlDsa65> {
    ml_dsa::Signature::decode(&EncodedSignature::<MlDsa65>::try_from(bytes).unwrap()).unwrap()
}

#[test]
fn the_same_seed_gives_the_same_key() {
    for _ in 0..ROUNDS {
        let seed = random::<32>();
        let (public, private) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let ours = rustcrypto_key(&seed);
        // The expanded private key is deprecated as a storage format, but
        // comparing it checks the whole of KeyGen, not only the public half.
        #[allow(deprecated)]
        let expanded = ours.expanded_key().to_expanded().to_vec();
        assert_eq!(
            hybrid::MlDsaKey::from_seed(&seed).public_key_bytes(),
            public.into_bytes().to_vec()
        );
        assert_eq!(expanded, private.into_bytes().to_vec());
    }
}

#[test]
fn deterministic_signatures_are_the_same_bytes() {
    for _ in 0..ROUNDS {
        let seed = random::<32>();
        let (message, context) = (random_vec(512), random_vec(255));
        let (_, private) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let theirs = private
            .try_sign_with_seed(&[0u8; 32], &message, &context)
            .unwrap();
        let ours = rustcrypto_key(&seed)
            .expanded_key()
            .sign_deterministic(&message, &context)
            .unwrap();
        assert_eq!(ours.encode().to_vec(), theirs.to_vec());
    }
}

#[test]
fn each_verifies_what_the_other_signs() {
    for _ in 0..ROUNDS {
        let seed = random::<32>();
        let (message, context) = (random_vec(512), random_vec(255));
        let (public, private) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let ours = rustcrypto_key(&seed);
        let our_public = rustcrypto_public(&public.clone().into_bytes());

        // Hedged signatures, so neither side can just compare bytes.
        let by_us = ours
            .expanded_key()
            .sign_randomized(&message, &context, &mut ml_dsa::common::getrandom::SysRng)
            .unwrap()
            .encode();
        let by_us: [u8; ml_dsa_65::SIG_LEN] = by_us.as_slice().try_into().unwrap();
        assert!(public.verify(&message, &by_us, &context));

        let by_them = private.try_sign(&message, &context).unwrap();
        assert!(our_public.verify_with_context(
            &message,
            &context,
            &rustcrypto_signature(&by_them)
        ));

        // Another context or message is refused by both.
        let mut other = context.clone();
        other.push(0);
        assert!(!public.verify(&message, &by_us, &other));
        assert!(!our_public.verify_with_context(&message, &other, &rustcrypto_signature(&by_them)));
        let mut changed = message.clone();
        changed.push(1);
        assert!(!public.verify(&changed, &by_us, &context));
        assert!(!our_public.verify_with_context(
            &changed,
            &context,
            &rustcrypto_signature(&by_them)
        ));
    }
}

#[test]
fn a_fips204_half_completes_a_composite_signature() {
    for _ in 0..8 {
        let seed = random::<32>();
        let (mldsa_public, mldsa_private) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let ecdsa = p256::ecdsa::SigningKey::from_slice(&random::<32>()).unwrap();
        let public = PublicKey::hybrid_from_halves(
            &mldsa_public.into_bytes(),
            ecdsa.verifying_key().to_sec1_point(false).as_bytes(),
        )
        .unwrap();

        let message = random_vec(512);
        let representative = hybrid::message_representative(&message);
        let mldsa = mldsa_private
            .try_sign(&representative, hybrid::LABEL)
            .unwrap();
        let ecdsa: p256::ecdsa::DerSignature = ecdsa.sign(&representative);
        let joined = hybrid::join_signature(&mldsa, ecdsa.as_bytes()).unwrap();
        public
            .verify(
                &message,
                &alien_signing::key::hybrid_signature_text(&joined),
            )
            .unwrap();
    }
}

#[test]
fn a_composite_signature_has_an_ml_dsa_half_fips204_accepts() {
    for _ in 0..8 {
        let mldsa_seed = random::<32>();
        let key = SecretKey::hybrid_from_secret_bytes(&mldsa_seed, &random::<32>()).unwrap();
        let message = random_vec(512);
        let text = key.sign(&message);
        let (_, signature) = alien_signing::key::parse_text(&text, true).unwrap();

        let (public, _) = ml_dsa_65::KG::keygen_from_seed(&mldsa_seed);
        let half: [u8; ml_dsa_65::SIG_LEN] = signature[..hybrid::MLDSA_SIGNATURE_BYTES]
            .try_into()
            .unwrap();
        assert!(public.verify(
            &hybrid::message_representative(&message),
            &half,
            hybrid::LABEL
        ));
        // The half is bound to the composite's label: as a bare ML-DSA
        // signature over the message, with no context, it is refused.
        assert!(!public.verify(&message, &half, &[]));
    }
}
