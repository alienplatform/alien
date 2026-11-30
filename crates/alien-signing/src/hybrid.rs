//! The `ecdsa-p256+mldsa65` composite: ML-DSA-65 and ECDSA P-256 together,
//! as RFC 10073 defines `id-MLDSA65-ECDSA-P256-SHA512`. Both halves must
//! verify.
//!
//! Every byte follows the RFC, so its test vectors check this module:
//!
//! - public key: the 1952-byte ML-DSA-65 key, then the 65-byte uncompressed
//!   P-256 point;
//! - signed message: `M' = Prefix ‖ Label ‖ 0x00 ‖ SHA-512(M)` (an empty
//!   application context);
//! - ML-DSA-65 signs `M'` with `Label` as its context string, and ECDSA with
//!   SHA-256 signs `M'`;
//! - signature: the 3309-byte ML-DSA-65 signature, then the DER ECDSA one.
//!
//! The halves can be made apart: a hardware key signs `M'` with ECDSA as it
//! signs anything else, and [`MlDsaKey`] or another ML-DSA signer signs it
//! with the label as context. [`join_signature`] puts them together.
//!
//! The ECDSA half accepts high-S signatures, so a signature can be changed
//! into another valid one for the same bytes. That is harmless here: digests
//! cover payloads, never signatures, and signers are counted by id.

use ml_dsa::signature::Keypair as _;
use ml_dsa::{EncodedVerifyingKey, MlDsa65};
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{DerSignature, VerifyingKey as EcdsaKey};
use sha2::{Digest, Sha512};
use zeroize::Zeroizing;

/// The RFC's prefix, the same for every composite.
const PREFIX: &[u8] = b"CompositeAlgorithmSignatures2025";
/// The RFC's label for this composite. It is also the ML-DSA context string.
pub const LABEL: &[u8] = b"COMPSIG-MLDSA65-ECDSA-P256-SHA512";
/// Length of an ML-DSA-65 public key.
pub const MLDSA_PUBLIC_KEY_BYTES: usize = 1952;
/// Length of an ML-DSA-65 signature.
pub const MLDSA_SIGNATURE_BYTES: usize = 3309;
/// Length of an uncompressed P-256 point.
const P256_POINT_BYTES: usize = 65;
/// Length of a composite public key.
pub const PUBLIC_KEY_BYTES: usize = MLDSA_PUBLIC_KEY_BYTES + P256_POINT_BYTES;
/// Longest DER ECDSA P-256 signature.
const MAX_ECDSA_SIGNATURE_BYTES: usize = 72;

/// `M'` for `message`: what both halves sign.
pub fn message_representative(message: &[u8]) -> Vec<u8> {
    let mut representative = Vec::with_capacity(PREFIX.len() + LABEL.len() + 1 + 64);
    representative.extend_from_slice(PREFIX);
    representative.extend_from_slice(LABEL);
    representative.push(0);
    representative.extend_from_slice(&Sha512::digest(message));
    representative
}

/// A composite public key.
#[derive(Clone)]
pub(crate) struct HybridPublicKey {
    mldsa: Box<ml_dsa::VerifyingKey<MlDsa65>>,
    ecdsa: EcdsaKey,
}

impl HybridPublicKey {
    /// Parse the RFC's encoding. Any 1952 bytes are an ML-DSA-65 key; the
    /// point decoder refuses a P-256 point off the curve or the identity.
    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self, &'static str> {
        if bytes.len() != PUBLIC_KEY_BYTES {
            return Err("the key is not 2017 bytes of ML-DSA-65 key and P-256 point");
        }
        let (mldsa, point) = bytes.split_at(MLDSA_PUBLIC_KEY_BYTES);
        let encoded = EncodedVerifyingKey::<MlDsa65>::try_from(mldsa)
            .map_err(|_| "the ML-DSA-65 key is not 1952 bytes")?;
        let ecdsa = EcdsaKey::from_sec1_bytes(point)
            .map_err(|_| "the P-256 half is not a point on the curve")?;
        if point[0] != 0x04 {
            return Err("the P-256 half is not an uncompressed point");
        }
        Ok(Self {
            mldsa: Box::new(ml_dsa::VerifyingKey::decode(&encoded)),
            ecdsa,
        })
    }

    /// The ML-DSA-65 half, encoded.
    pub(crate) fn mldsa_bytes(&self) -> Vec<u8> {
        self.mldsa.encode().to_vec()
    }

    /// The P-256 half.
    pub(crate) fn ecdsa(&self) -> &EcdsaKey {
        &self.ecdsa
    }

    pub(crate) fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(PUBLIC_KEY_BYTES);
        bytes.extend_from_slice(&self.mldsa.encode());
        bytes.extend_from_slice(self.ecdsa.to_sec1_point(false).as_bytes());
        bytes
    }

    /// Whether `signature` is this key's composite signature over `message`.
    /// Both halves are checked; either failing refuses the whole signature.
    pub(crate) fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), &'static str> {
        if signature.len() <= MLDSA_SIGNATURE_BYTES
            || signature.len() > MLDSA_SIGNATURE_BYTES + MAX_ECDSA_SIGNATURE_BYTES
        {
            return Err("the signature is not an ML-DSA-65 signature and a DER ECDSA one");
        }
        let (mldsa, ecdsa) = signature.split_at(MLDSA_SIGNATURE_BYTES);
        let mldsa = ml_dsa::EncodedSignature::<MlDsa65>::try_from(mldsa)
            .ok()
            .and_then(|encoded| ml_dsa::Signature::<MlDsa65>::decode(&encoded))
            .ok_or("the ML-DSA-65 half is not a valid signature encoding")?;
        let ecdsa = DerSignature::try_from(ecdsa).map_err(|_| "the ECDSA half is not DER")?;
        let representative = message_representative(message);
        let mldsa_valid = self
            .mldsa
            .verify_with_context(&representative, LABEL, &mldsa);
        let ecdsa_valid = self.ecdsa.verify(&representative, &ecdsa).is_ok();
        match (mldsa_valid, ecdsa_valid) {
            (true, true) => Ok(()),
            (false, true) => Err("the ML-DSA-65 half does not match the signed bytes"),
            (true, false) => Err("the ECDSA half does not match the signed bytes"),
            (false, false) => Err("the signature does not match the signed bytes"),
        }
    }
}

/// An ML-DSA-65 private key, from its 32-byte seed. It signs only the
/// composite's `M'`, with the label as context.
pub struct MlDsaKey(Box<ml_dsa::SigningKey<MlDsa65>>);

impl MlDsaKey {
    /// The key for a 32-byte seed (FIPS 204 `ML-DSA.KeyGen_internal`).
    pub fn from_seed(seed: &[u8; 32]) -> Self {
        Self(Box::new(ml_dsa::SigningKey::from_seed(&(*seed).into())))
    }

    pub(crate) fn from_inner(key: ml_dsa::SigningKey<MlDsa65>) -> Self {
        Self(Box::new(key))
    }

    pub(crate) fn inner(&self) -> &ml_dsa::SigningKey<MlDsa65> {
        &self.0
    }

    /// The seed.
    pub fn seed(&self) -> Zeroizing<[u8; 32]> {
        Zeroizing::new(self.0.to_seed().into())
    }

    /// The 1952-byte public key.
    pub fn public_key_bytes(&self) -> Vec<u8> {
        self.0.verifying_key().encode().to_vec()
    }

    /// Sign `M'` (from [`message_representative`]), hedged with fresh
    /// randomness as FIPS 204 recommends.
    pub fn sign_representative(&self, representative: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut rng = ml_dsa::common::getrandom::SysRng;
        self.0
            .expanded_key()
            .sign_randomized(representative, LABEL, &mut rng)
            .map(|signature| signature.encode().to_vec())
            .map_err(|_| "the system random source failed")
    }
}

/// The composite signature from its halves: the ML-DSA-65 signature over
/// `M'` and the DER ECDSA signature over `M'`.
pub fn join_signature(mldsa: &[u8], ecdsa_der: &[u8]) -> Result<Vec<u8>, &'static str> {
    if mldsa.len() != MLDSA_SIGNATURE_BYTES {
        return Err("the ML-DSA-65 signature is not 3309 bytes");
    }
    if ecdsa_der.is_empty() || ecdsa_der.len() > MAX_ECDSA_SIGNATURE_BYTES {
        return Err("the ECDSA signature is not DER");
    }
    let mut signature = Vec::with_capacity(mldsa.len() + ecdsa_der.len());
    signature.extend_from_slice(mldsa);
    signature.extend_from_slice(ecdsa_der);
    Ok(signature)
}

/// The composite public key from its halves: the ML-DSA-65 key and the
/// P-256 key (SEC1, compressed or not).
pub fn join_public_key(mldsa: &[u8], p256_sec1: &[u8]) -> Result<Vec<u8>, &'static str> {
    if mldsa.len() != MLDSA_PUBLIC_KEY_BYTES {
        return Err("the ML-DSA-65 key is not 1952 bytes");
    }
    let ecdsa = EcdsaKey::from_sec1_bytes(p256_sec1)
        .map_err(|_| "the P-256 key is not a point on the curve")?;
    let mut bytes = mldsa.to_vec();
    bytes.extend_from_slice(ecdsa.to_sec1_point(false).as_bytes());
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_representative_is_the_rfc_example() {
        // RFC 10073 Appendix D, the example without a context string.
        let expected = "436f6d706f73697465416c676f726974686d5369676e6174757265733230323\
            5434f4d505349472d4d4c44534136352d45434453412d503235362d534841353132\
            000f89ee1fcb7b0a4f7809d1267a029719004c5a5e5ec323a7c3523a20974f9a3f2\
            02f56fadba4cd9e8d654ab9f2e96dc5c795ea176fa20ede8d854c342f903533";
        let message: Vec<u8> = (0u8..10).collect();
        assert_eq!(
            hex::encode(message_representative(&message)),
            expected.replace(' ', "")
        );
    }
}
