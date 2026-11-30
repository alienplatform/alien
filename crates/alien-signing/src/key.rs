//! Signing keys in the text forms statements and signer lists carry. A key
//! names its algorithm, and so does a signature that isn't plain P-256.
//!
//! | Algorithm | Public key | Signature |
//! |---|---|---|
//! | `ecdsa-p256` | `ecdsa-p256:<base64 DER SubjectPublicKeyInfo>` | `<base64 DER ECDSA>` over SHA-256 of the signed bytes |
//! | `ecdsa-p256+mldsa65` | `ecdsa-p256+mldsa65:<base64 ML-DSA-65 key ‖ P-256 point>` | `ecdsa-p256+mldsa65:<base64>`, see [`crate::hybrid`] |
//!
//! A signature is checked only against a key of its own algorithm. P-256 is
//! what cloud key services, Secure Enclave, TPMs and PIV tokens produce, so
//! that half can live in any of them.

use std::fmt;

use alien_error::AlienError;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use p256::ecdsa::signature::{Signer as _, Verifier as _};
use p256::ecdsa::{DerSignature, SigningKey, VerifyingKey};
use p256::pkcs8::{
    DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey, LineEnding,
};
use sha2::{Digest, Sha256};

use crate::error::{ErrorData, Result};
use crate::hybrid::{self, HybridPublicKey, MlDsaKey};
use zeroize::Zeroizing;

/// Prefix of a P-256 public key in text form.
pub const PUBLIC_KEY_PREFIX: &str = "ecdsa-p256:";

/// DER of the composite's AlgorithmIdentifier (RFC 10073, OID
/// 1.3.6.1.5.5.7.6.45, parameters absent), for its SubjectPublicKeyInfo.
const HYBRID_ALGORITHM_IDENTIFIER: [u8; 12] = [
    0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x06, 0x2d,
];

/// A key algorithm.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Algorithm {
    /// ECDSA P-256 with SHA-256.
    EcdsaP256,
    /// ML-DSA-65 and ECDSA P-256 together (RFC 10073
    /// `id-MLDSA65-ECDSA-P256-SHA512`); both must verify.
    EcdsaP256MlDsa65,
}

impl Algorithm {
    /// Every algorithm.
    pub const ALL: [Algorithm; 2] = [Algorithm::EcdsaP256, Algorithm::EcdsaP256MlDsa65];

    /// The name keys and signatures carry before the `:`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EcdsaP256 => "ecdsa-p256",
            Self::EcdsaP256MlDsa65 => "ecdsa-p256+mldsa65",
        }
    }

    /// The name people read.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::EcdsaP256 => "P-256",
            Self::EcdsaP256MlDsa65 => "P-256 + ML-DSA-65",
        }
    }

    /// The algorithm a name names.
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|algorithm| algorithm.as_str() == name)
    }
}

impl fmt::Display for Algorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Split a key or signature text into its algorithm and its decoded bytes.
/// A signature with no `<algorithm>:` is `ecdsa-p256`, as every signature was
/// before keys named their algorithm; a key always names it.
pub fn parse_text(text: &str, is_signature: bool) -> Result<(Algorithm, Vec<u8>)> {
    let fail = |reason: String| {
        if is_signature {
            signature_invalid(&reason)
        } else {
            key_invalid(reason)
        }
    };
    let what = if is_signature { "signature" } else { "key" };
    let (algorithm, encoded) = match text.split_once(':') {
        Some((name, encoded)) => {
            let algorithm = Algorithm::parse(name)
                .ok_or_else(|| fail(format!("unknown {what} algorithm '{name}'")))?;
            if is_signature && algorithm == Algorithm::EcdsaP256 {
                return Err(fail(
                    "a P-256 signature is plain base64, without 'ecdsa-p256:'".to_string(),
                ));
            }
            (algorithm, encoded)
        }
        None if is_signature => (Algorithm::EcdsaP256, text),
        None => {
            return Err(fail(
                "the key does not start with its algorithm, such as 'ecdsa-p256:'".to_string(),
            ))
        }
    };
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| fail(format!("the {what} is not valid base64")))?;
    Ok((algorithm, bytes))
}

#[derive(Clone)]
enum Public {
    EcdsaP256(VerifyingKey),
    Hybrid(Box<HybridPublicKey>),
}

/// A public key that parsed: a valid key of a known algorithm.
#[derive(Clone)]
pub struct PublicKey {
    key: Public,
    text: String,
}

impl PartialEq for PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl Eq for PublicKey {}

impl fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl PublicKey {
    /// Parse a key in text form. The point decoder rejects P-256 points that
    /// are not on the curve and the identity, so an invalid-curve or
    /// low-order key can't enter a signer list.
    pub fn parse(text: &str) -> Result<Self> {
        let (algorithm, bytes) = parse_text(text, false)?;
        match algorithm {
            Algorithm::EcdsaP256 => {
                let key = VerifyingKey::from_public_key_der(&bytes)
                    .map_err(|_| key_invalid("the key is not a DER P-256 SubjectPublicKeyInfo"))?;
                Ok(Self::from_verifying_key(key))
            }
            Algorithm::EcdsaP256MlDsa65 => {
                let key = HybridPublicKey::from_bytes(&bytes).map_err(key_invalid)?;
                Ok(Self::from_hybrid(key))
            }
        }
    }

    /// The composite key for an ML-DSA-65 public key and a P-256 one (SEC1),
    /// for a signer whose halves live in different places.
    pub fn hybrid_from_halves(mldsa: &[u8], p256_sec1: &[u8]) -> Result<Self> {
        let bytes = hybrid::join_public_key(mldsa, p256_sec1).map_err(key_invalid)?;
        let key = HybridPublicKey::from_bytes(&bytes).map_err(key_invalid)?;
        Ok(Self::from_hybrid(key))
    }

    fn from_verifying_key(key: VerifyingKey) -> Self {
        let der = key
            .to_public_key_der()
            .expect("a valid P-256 public key always encodes");
        let text = format!("{PUBLIC_KEY_PREFIX}{}", STANDARD.encode(der.as_bytes()));
        Self {
            key: Public::EcdsaP256(key),
            text,
        }
    }

    fn from_hybrid(key: HybridPublicKey) -> Self {
        let text = format!(
            "{}:{}",
            Algorithm::EcdsaP256MlDsa65.as_str(),
            STANDARD.encode(key.to_bytes())
        );
        Self {
            key: Public::Hybrid(Box::new(key)),
            text,
        }
    }

    /// The key's algorithm.
    pub fn algorithm(&self) -> Algorithm {
        match self.key {
            Public::EcdsaP256(_) => Algorithm::EcdsaP256,
            Public::Hybrid(_) => Algorithm::EcdsaP256MlDsa65,
        }
    }

    /// The key in text form. Parsing re-encodes, so two spellings of one key
    /// give the same text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The uncompressed P-256 point: the whole key, or the composite's
    /// P-256 half.
    pub(crate) fn p256_point(&self) -> Vec<u8> {
        let key = match &self.key {
            Public::EcdsaP256(key) => key,
            Public::Hybrid(key) => key.ecdsa(),
        };
        key.to_sec1_point(false).as_bytes().to_vec()
    }

    /// The composite's ML-DSA-65 half; none for `ecdsa-p256`.
    pub(crate) fn mldsa_half(&self) -> Option<Vec<u8>> {
        match &self.key {
            Public::EcdsaP256(_) => None,
            Public::Hybrid(key) => Some(key.mldsa_bytes()),
        }
    }

    /// `SHA256:<hex>` of the key's DER SubjectPublicKeyInfo, for display.
    /// For the composite that is RFC 10073's encoding, so any tool that reads
    /// the RFC's certificates computes the same value.
    pub fn fingerprint(&self) -> String {
        let der = match &self.key {
            Public::EcdsaP256(key) => key
                .to_public_key_der()
                .expect("a valid P-256 public key always encodes")
                .as_bytes()
                .to_vec(),
            Public::Hybrid(key) => hybrid_spki(&key.to_bytes()),
        };
        format!("SHA256:{}", hex::encode(Sha256::digest(der)))
    }

    /// Whether `signature`, in text form, is this key's signature over
    /// `message`. A signature of another algorithm than the key's is refused.
    pub fn verify(&self, message: &[u8], signature: &str) -> Result<()> {
        let (algorithm, bytes) = parse_text(signature, true)?;
        if algorithm != self.algorithm() {
            return Err(signature_invalid(&format!(
                "the signature is {algorithm} but the key is {}",
                self.algorithm()
            )));
        }
        match &self.key {
            Public::EcdsaP256(key) => {
                let signature = DerSignature::try_from(bytes.as_slice())
                    .map_err(|_| signature_invalid("the signature is not DER ECDSA"))?;
                key.verify(message, &signature)
                    .map_err(|_| signature_invalid("the signature does not match the signed bytes"))
            }
            Public::Hybrid(key) => key.verify(message, &bytes).map_err(signature_invalid),
        }
    }
}

/// SubjectPublicKeyInfo DER of a composite key.
fn hybrid_spki(key: &[u8]) -> Vec<u8> {
    // BIT STRING: no unused bits, then the key.
    let mut bit_string = vec![0x03];
    push_der_length(&mut bit_string, key.len() + 1);
    bit_string.push(0);
    bit_string.extend_from_slice(key);
    let mut spki = vec![0x30];
    push_der_length(
        &mut spki,
        HYBRID_ALGORITHM_IDENTIFIER.len() + bit_string.len(),
    );
    spki.extend_from_slice(&HYBRID_ALGORITHM_IDENTIFIER);
    spki.extend_from_slice(&bit_string);
    spki
}

fn push_der_length(out: &mut Vec<u8>, length: usize) {
    match length {
        0..=0x7f => out.push(length as u8),
        0x80..=0xff => out.extend_from_slice(&[0x81, length as u8]),
        _ => out.extend_from_slice(&[0x82, (length >> 8) as u8, length as u8]),
    }
}

/// A private key held in memory: the CI key, a software device key, or the
/// recovery key while it signs. Hardware device keys never take this form.
pub struct SecretKey(Secret);

enum Secret {
    EcdsaP256(SigningKey),
    Hybrid { mldsa: MlDsaKey, ecdsa: SigningKey },
}

impl fmt::Debug for SecretKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SecretKey")
            .field(&self.public_key())
            .finish()
    }
}

impl SecretKey {
    /// A new random P-256 key from the operating system's generator.
    pub fn generate() -> Result<Self> {
        Ok(Self(Secret::EcdsaP256(random_ecdsa()?)))
    }

    /// A new random `ecdsa-p256+mldsa65` key.
    pub fn generate_hybrid() -> Result<Self> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(seed.as_mut())
            .map_err(|error| key_invalid(format!("the system random source failed: {error}")))?;
        Ok(Self(Secret::Hybrid {
            mldsa: MlDsaKey::from_seed(&seed),
            ecdsa: random_ecdsa()?,
        }))
    }

    /// A new random key of `algorithm`.
    pub fn generate_with(algorithm: Algorithm) -> Result<Self> {
        match algorithm {
            Algorithm::EcdsaP256 => Self::generate(),
            Algorithm::EcdsaP256MlDsa65 => Self::generate_hybrid(),
        }
    }

    /// The P-256 key for 32 secret bytes, which must be a valid scalar.
    pub fn from_secret_bytes(bytes: &[u8; 32]) -> Result<Self> {
        Ok(Self(Secret::EcdsaP256(ecdsa_from_bytes(bytes)?)))
    }

    /// The `ecdsa-p256+mldsa65` key for an ML-DSA-65 seed and a P-256 scalar.
    pub fn hybrid_from_secret_bytes(mldsa_seed: &[u8; 32], p256: &[u8; 32]) -> Result<Self> {
        Ok(Self(Secret::Hybrid {
            mldsa: MlDsaKey::from_seed(mldsa_seed),
            ecdsa: ecdsa_from_bytes(p256)?,
        }))
    }

    /// The key's algorithm.
    pub fn algorithm(&self) -> Algorithm {
        match self.0 {
            Secret::EcdsaP256(_) => Algorithm::EcdsaP256,
            Secret::Hybrid { .. } => Algorithm::EcdsaP256MlDsa65,
        }
    }

    /// Read PKCS#8 PEM: one P-256 private key, or for `ecdsa-p256+mldsa65` a
    /// P-256 private key and an ML-DSA-65 one in seed form (RFC 9881), in
    /// either order.
    pub fn from_pkcs8_pem(pem: &str) -> Result<Self> {
        let blocks = pem_blocks(pem)?;
        let mut ecdsa = None;
        let mut mldsa = None;
        for block in &blocks {
            if let Ok(key) = SigningKey::from_pkcs8_pem(block) {
                if ecdsa.replace(key).is_some() {
                    return Err(key_invalid("the text holds two P-256 private keys"));
                }
            } else if let Ok(key) = ml_dsa::SigningKey::<ml_dsa::MlDsa65>::from_pkcs8_pem(block) {
                if mldsa.replace(MlDsaKey::from_inner(key)).is_some() {
                    return Err(key_invalid("the text holds two ML-DSA-65 private keys"));
                }
            } else {
                return Err(key_invalid(
                    "a block is not a PKCS#8 PEM P-256 or ML-DSA-65 (seed form) private key",
                ));
            }
        }
        match (ecdsa, mldsa) {
            (Some(ecdsa), None) => Ok(Self(Secret::EcdsaP256(ecdsa))),
            (Some(ecdsa), Some(mldsa)) => Ok(Self(Secret::Hybrid { mldsa, ecdsa })),
            (None, Some(_)) => Err(key_invalid(
                "an ML-DSA-65 key signs only together with a P-256 key",
            )),
            (None, None) => Err(key_invalid(
                "the text is not a PKCS#8 PEM ECDSA P-256 private key",
            )),
        }
    }

    /// The key as PKCS#8 PEM: the P-256 block, then for the composite the
    /// ML-DSA-65 block in seed form.
    pub fn to_pkcs8_pem(&self) -> Result<String> {
        let encode_failed = |_| key_invalid("the key could not be encoded");
        match &self.0 {
            Secret::EcdsaP256(key) => key
                .to_pkcs8_pem(LineEnding::LF)
                .map(|pem| pem.as_str().to_string())
                .map_err(encode_failed),
            Secret::Hybrid { mldsa, ecdsa } => {
                let ecdsa = ecdsa.to_pkcs8_pem(LineEnding::LF).map_err(encode_failed)?;
                let mldsa = mldsa
                    .inner()
                    .to_pkcs8_pem(LineEnding::LF)
                    .map_err(encode_failed)?;
                Ok(format!("{}{}", ecdsa.as_str(), mldsa.as_str()))
            }
        }
    }

    /// The public half.
    pub fn public_key(&self) -> PublicKey {
        match &self.0 {
            Secret::EcdsaP256(key) => PublicKey::from_verifying_key(*key.verifying_key()),
            Secret::Hybrid { mldsa, ecdsa } => PublicKey::hybrid_from_halves(
                &mldsa.public_key_bytes(),
                ecdsa.verifying_key().to_sec1_point(false).as_bytes(),
            )
            .expect("a key's own halves always join"),
        }
    }

    /// The signature over `message`, in text form.
    ///
    /// # Panics
    ///
    /// When the system random source fails while the ML-DSA-65 half signs, as
    /// [`signature::Signer::sign`](p256::ecdsa::signature::Signer::sign) does;
    /// [`try_sign`](Self::try_sign) returns that as an error.
    pub fn sign(&self, message: &[u8]) -> String {
        self.try_sign(message)
            .expect("the system random source failed while signing")
    }

    /// The signature over `message`, in text form.
    pub fn try_sign(&self, message: &[u8]) -> Result<String> {
        match &self.0 {
            Secret::EcdsaP256(key) => {
                let signature: DerSignature = key.sign(message);
                Ok(STANDARD.encode(signature.as_bytes()))
            }
            Secret::Hybrid { mldsa, ecdsa } => {
                let representative = hybrid::message_representative(message);
                let mldsa = mldsa
                    .sign_representative(&representative)
                    .map_err(key_invalid)?;
                let ecdsa: DerSignature = ecdsa.sign(&representative);
                let joined = hybrid::join_signature(&mldsa, ecdsa.as_bytes())
                    .expect("a key's own halves always join");
                Ok(hybrid_signature_text(&joined))
            }
        }
    }
}

/// A composite signature in text form, from its bytes (see
/// [`hybrid::join_signature`]).
pub fn hybrid_signature_text(signature: &[u8]) -> String {
    format!(
        "{}:{}",
        Algorithm::EcdsaP256MlDsa65.as_str(),
        STANDARD.encode(signature)
    )
}

fn random_ecdsa() -> Result<SigningKey> {
    // Random bytes are a valid scalar except with negligible probability.
    loop {
        let mut secret = [0u8; 32];
        getrandom::fill(&mut secret)
            .map_err(|error| key_invalid(format!("the system random source failed: {error}")))?;
        if let Ok(key) = ecdsa_from_bytes(&secret) {
            return Ok(key);
        }
    }
}

fn ecdsa_from_bytes(bytes: &[u8; 32]) -> Result<SigningKey> {
    SigningKey::from_slice(bytes)
        .map_err(|_| key_invalid("the secret bytes are not a valid P-256 scalar"))
}

/// Each `-----BEGIN …-----` to `-----END …-----` block of `pem`, in copies
/// that are wiped when dropped. A block that never ends, or that begins
/// inside another, is refused: a cut-off composite key must not load as its
/// P-256 half alone.
fn pem_blocks(pem: &str) -> Result<Vec<Zeroizing<String>>> {
    let mut blocks = Vec::new();
    let mut current: Option<Zeroizing<String>> = None;
    for line in pem.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN ") {
            if current.is_some() {
                return Err(key_invalid("a PEM block begins inside another"));
            }
            current = Some(Zeroizing::new(String::new()));
        }
        if let Some(block) = current.as_mut() {
            block.push_str(line);
            block.push('\n');
            if line.starts_with("-----END ") {
                blocks.extend(current.take());
            }
        }
    }
    if current.is_some() {
        return Err(key_invalid("a PEM block has no end line"));
    }
    Ok(blocks)
}

fn key_invalid(reason: impl Into<String>) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::KeyInvalid {
        reason: reason.into(),
    })
}

fn signature_invalid(reason: &str) -> AlienError<ErrorData> {
    AlienError::new(ErrorData::SignatureRefused {
        signer: String::new(),
        reason: reason.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_verifies_only_for_its_key_and_message() {
        let key = SecretKey::generate().unwrap();
        let other = SecretKey::generate().unwrap();
        let signature = key.sign(b"hello");
        key.public_key().verify(b"hello", &signature).unwrap();
        key.public_key()
            .verify(b"hellp", &signature)
            .expect_err("changed message");
        other
            .public_key()
            .verify(b"hello", &signature)
            .expect_err("other key");
    }

    #[test]
    fn public_keys_round_trip_through_text_and_pem() {
        let key = SecretKey::generate().unwrap();
        let text = key.public_key().as_str().to_string();
        assert_eq!(PublicKey::parse(&text).unwrap(), key.public_key());
        let restored = SecretKey::from_pkcs8_pem(&key.to_pkcs8_pem().unwrap()).unwrap();
        assert_eq!(restored.public_key(), key.public_key());
    }

    #[test]
    fn points_off_the_curve_are_refused() {
        let key = SecretKey::generate().unwrap();
        let der = STANDARD
            .decode(
                key.public_key()
                    .as_str()
                    .strip_prefix(PUBLIC_KEY_PREFIX)
                    .unwrap(),
            )
            .unwrap();
        // The uncompressed point is the last 64 bytes; change one byte of y.
        let mut off_curve = der.clone();
        let last = off_curve.len() - 1;
        off_curve[last] ^= 0x01;
        let text = format!("{PUBLIC_KEY_PREFIX}{}", STANDARD.encode(&off_curve));
        let error = PublicKey::parse(&text).expect_err("off-curve point");
        assert_eq!(error.code, "SIGNING_KEY_INVALID");

        PublicKey::parse("ed25519:AAAA").expect_err("other algorithm");
    }

    fn hybrid_parts(signature: &str) -> Vec<u8> {
        let (algorithm, bytes) = parse_text(signature, true).unwrap();
        assert_eq!(algorithm, Algorithm::EcdsaP256MlDsa65);
        bytes
    }

    fn refused(key: &PublicKey, message: &[u8], signature: &str) -> String {
        let error = key.verify(message, signature).expect_err("refused");
        assert_eq!(error.code, "SIGNING_SIGNATURE_REFUSED");
        error.message
    }

    #[test]
    fn hybrid_keys_sign_round_trip_and_name_their_algorithm() {
        let key = SecretKey::generate_hybrid().unwrap();
        let public = key.public_key();
        assert_eq!(public.algorithm(), Algorithm::EcdsaP256MlDsa65);
        assert!(public.as_str().starts_with("ecdsa-p256+mldsa65:"));
        assert_eq!(public.as_str().len(), "ecdsa-p256+mldsa65:".len() + 2692);
        assert_eq!(PublicKey::parse(public.as_str()).unwrap(), public);
        let signature = key.sign(b"hello");
        assert!(signature.starts_with("ecdsa-p256+mldsa65:"));
        assert!(signature.len() <= "ecdsa-p256+mldsa65:".len() + 4508);
        public.verify(b"hello", &signature).unwrap();
        refused(&public, b"hellp", &signature);

        let pem = key.to_pkcs8_pem().unwrap();
        assert_eq!(pem_blocks(&pem).unwrap().len(), 2);
        let restored = SecretKey::from_pkcs8_pem(&pem).unwrap();
        assert_eq!(restored.public_key(), public);
        // The two blocks may come in either order.
        let blocks = pem_blocks(&pem).unwrap();
        let swapped = SecretKey::from_pkcs8_pem(&format!("{}{}", *blocks[1], *blocks[0])).unwrap();
        assert_eq!(swapped.public_key(), public);
        // An ML-DSA-65 key alone is refused: never ML-DSA without P-256.
        let error = SecretKey::from_pkcs8_pem(&blocks[1]).expect_err("ML-DSA alone");
        assert_eq!(error.code, "SIGNING_KEY_INVALID");
        // A composite key cut off inside its second block, or a block that
        // begins inside another, is refused, never loaded as P-256 alone.
        let cut = &pem[..pem.len() - 40];
        let error = SecretKey::from_pkcs8_pem(cut).expect_err("cut-off second block");
        assert!(
            error.message.contains("has no end line"),
            "{}",
            error.message
        );
        let first_end = blocks[0].trim_end().lines().count() - 1;
        let unfinished: String = blocks[0]
            .lines()
            .take(first_end)
            .map(|line| format!("{line}\n"))
            .collect();
        let nested = format!("{unfinished}{}", *blocks[1]);
        let error = SecretKey::from_pkcs8_pem(&nested).expect_err("nested block");
        assert!(
            error.message.contains("begins inside another"),
            "{}",
            error.message
        );
        assert_ne!(
            public.fingerprint(),
            SecretKey::generate_hybrid()
                .unwrap()
                .public_key()
                .fingerprint()
        );
    }

    #[test]
    fn a_hybrid_signature_needs_both_halves() {
        let key = SecretKey::generate_hybrid().unwrap();
        let public = key.public_key();
        let message = b"release";
        let good = hybrid_parts(&key.sign(message));
        let other = hybrid_parts(&key.sign(b"other"));
        let (mldsa, ecdsa) = good.split_at(hybrid::MLDSA_SIGNATURE_BYTES);

        // One half valid, the other changed.
        let mut bad_mldsa = good.clone();
        bad_mldsa[100] ^= 1;
        refused(&public, message, &hybrid_signature_text(&bad_mldsa));
        let mut bad_ecdsa = good.clone();
        let last = bad_ecdsa.len() - 1;
        bad_ecdsa[last] ^= 1;
        refused(&public, message, &hybrid_signature_text(&bad_ecdsa));

        // A half taken from another signature of the same key.
        let (other_mldsa, other_ecdsa) = other.split_at(hybrid::MLDSA_SIGNATURE_BYTES);
        let mixed = hybrid::join_signature(mldsa, other_ecdsa).unwrap();
        assert!(refused(&public, message, &hybrid_signature_text(&mixed)).contains("ECDSA half"));
        let mixed = hybrid::join_signature(other_mldsa, ecdsa).unwrap();
        assert!(
            refused(&public, message, &hybrid_signature_text(&mixed)).contains("ML-DSA-65 half")
        );

        // Truncated, extended, or a tail that is not DER.
        refused(
            &public,
            message,
            &hybrid_signature_text(&good[..good.len() - 1]),
        );
        refused(&public, message, &hybrid_signature_text(mldsa));
        let mut extended = good.clone();
        extended.push(0);
        refused(&public, message, &hybrid_signature_text(&extended));
        let mut not_der = mldsa.to_vec();
        not_der.extend_from_slice(&[0x01; 64]);
        refused(&public, message, &hybrid_signature_text(&not_der));
    }

    #[test]
    fn a_half_alone_never_counts() {
        let message = b"release";
        let p256_secret = [7u8; 32];
        let hybrid_key = SecretKey::hybrid_from_secret_bytes(&[9u8; 32], &p256_secret).unwrap();
        let classical = SecretKey::from_secret_bytes(&p256_secret).unwrap();
        let hybrid_public = hybrid_key.public_key();

        // The classical half's own signature of M, as a bare signature, for
        // the hybrid key: the algorithms differ.
        let bare = classical.sign(message);
        assert!(refused(&hybrid_public, message, &bare).contains("is ecdsa-p256 but the key is"));
        // The same with the hybrid prefix is not a composite signature.
        let (_, der) = parse_text(&bare, true).unwrap();
        refused(&hybrid_public, message, &hybrid_signature_text(&der));
        // Stripping: the ECDSA half of a composite signature (over M'),
        // presented as a P-256 signature for the same P-256 key, signs M'
        // and never M.
        let composite = hybrid_parts(&hybrid_key.sign(message));
        let ecdsa_half = &composite[hybrid::MLDSA_SIGNATURE_BYTES..];
        refused(
            &classical.public_key(),
            message,
            &STANDARD.encode(ecdsa_half),
        );
        // A composite signature for a P-256 key: the algorithms differ.
        refused(
            &classical.public_key(),
            message,
            &hybrid_signature_text(&composite),
        );
    }

    #[test]
    fn unknown_or_misspelled_algorithms_are_refused() {
        let key = SecretKey::generate().unwrap();
        let signature = key.sign(b"m");
        let error = key
            .public_key()
            .verify(b"m", &format!("mldsa65:{signature}"))
            .expect_err("unknown algorithm");
        assert!(error
            .message
            .contains("unknown signature algorithm 'mldsa65'"));
        key.public_key()
            .verify(b"m", &format!("ecdsa-p256:{signature}"))
            .expect_err("a P-256 signature has no prefix");
        for text in [
            "mldsa65:AAAA",
            "ecdsa-p256+mldsa65:AAAA",
            "AAAA",
            "ecdsa-p256+mldsa65:%%",
        ] {
            let error = PublicKey::parse(text).expect_err(text);
            assert_eq!(error.code, "SIGNING_KEY_INVALID");
        }
        // A composite key whose P-256 point is off the curve, or whose ML-DSA
        // half is the wrong length.
        let public = SecretKey::generate_hybrid().unwrap().public_key();
        let (_, mut bytes) = parse_text(public.as_str(), false).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 1;
        let text = format!("ecdsa-p256+mldsa65:{}", STANDARD.encode(&bytes));
        PublicKey::parse(&text).expect_err("off-curve point");
        bytes[last] ^= 1;
        let text = format!("ecdsa-p256+mldsa65:{}", STANDARD.encode(&bytes[1..]));
        PublicKey::parse(&text).expect_err("short ML-DSA half");
    }

    #[test]
    fn the_hybrid_fingerprint_is_over_the_rfc_subject_public_key_info() {
        let public = SecretKey::generate_hybrid().unwrap().public_key();
        let (_, bytes) = parse_text(public.as_str(), false).unwrap();
        let spki = hybrid_spki(&bytes);
        // SEQUENCE (0x82 length), AlgorithmIdentifier, BIT STRING with no
        // unused bits.
        assert_eq!(&spki[..4], &[0x30, 0x82, 0x07, 0xf2]);
        assert_eq!(&spki[4..16], &HYBRID_ALGORITHM_IDENTIFIER);
        assert_eq!(&spki[16..21], &[0x03, 0x82, 0x07, 0xe2, 0x00]);
        assert_eq!(spki.len(), 4 + 12 + 4 + 1 + 2017);
        assert_eq!(
            public.fingerprint(),
            format!("SHA256:{}", hex::encode(Sha256::digest(&spki)))
        );
    }
}
