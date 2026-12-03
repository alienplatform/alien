//! Device keys: one signing key per laptop, created inside its secure hardware.
//!
//! Each backend creates a P-256 key that can't leave the hardware and needs
//! the person at the keyboard for every signature: Touch ID or the login
//! password on macOS, a PIN on a TPM, a touch on a YubiKey. A machine with
//! none of them keeps a software key: a P-256 key in a file only its owner
//! can read, which anyone who can read it can sign with.
//!
//! A key may also be `ecdsa-p256+mldsa65`, the composite of ML-DSA-65 and
//! P-256 where both signatures must verify. The software backend keeps both
//! halves in its file. The TPM keeps the P-256 half as above and derives the
//! ML-DSA-65 seed with an HMAC key that never leaves the TPM and needs the
//! same PIN, so the seed is in memory only while the CLI signs.
//!
//! The Secure Enclave keeps both halves in hardware on macOS 26 and later
//! (an ML-DSA-65 key beside the P-256 key, one authentication for both). On an
//! older Mac, and on a YubiKey, the ML-DSA-65 half is a software key whose
//! seed is never stored: it is the hash of [`SEED_LABEL`] and the ECDH secret
//! between a hardware key-agreement key (a Secure Enclave key, or the PIV
//! key-management key in slot 9d) and the device's own P-256 public key. Only
//! that hardware, after the same Touch ID, PIN or touch, can compute it.
//!
//! The hardware backends drive the platform's own tools (`swift` with
//! CryptoKit, `tpm2-tools`, `yubico-piv-tool`, and `pkcs11-tool` with the
//! YubiKey's `libykcs11` for ECDH), so the CLI links no hardware libraries and
//! builds the same everywhere.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use alien_error::{AlienError, Context, IntoAlienError};
use alien_signing::{Algorithm, PublicKey};
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::error::{ErrorData, Result};

/// Environment variable holding the PIN for TPM and YubiKey backends, read
/// only by test builds (`cfg(test)` or the `test-device-env` feature).
/// Release builds always prompt.
pub const DEVICE_PIN_ENV: &str = "ALIEN_DEVICE_KEY_PIN";

/// The TPM release builds use: the machine's own.
const MACHINE_TPM: &str = "device:/dev/tpmrm0";

/// The TPM the tpm2 tools talk to. Release builds always use the machine's
/// own; test builds honor `TPM2TOOLS_TCTI`, such as a swtpm simulator.
fn tpm_tcti() -> String {
    #[cfg(any(test, feature = "test-device-env"))]
    if let Ok(tcti) = std::env::var("TPM2TOOLS_TCTI") {
        return tcti;
    }
    MACHINE_TPM.to_string()
}

/// A tpm2 tool, pointed at [`tpm_tcti`] whatever the environment says.
fn tpm2(program: &str) -> Command {
    let mut command = Command::new(program);
    command.env("TPM2TOOLS_TCTI", tpm_tcti());
    command
}

/// What every hardware-derived ML-DSA-65 seed is bound to: the TPM signs it
/// with its HMAC key, a Secure Enclave or YubiKey key hashes it with its
/// ECDH secret.
const SEED_LABEL: &[u8] = b"alien device key mldsa65 seed v1";

/// A hardware tool (`swift`, `yubico-piv-tool`, `pkcs11-tool`). Test builds
/// look in the directory named by `ALIEN_DEVICE_KEY_TOOLS` first, so unit
/// tests can stand a fake tool in for hardware.
fn tool(program: &str) -> Command {
    #[cfg(any(test, feature = "test-device-env"))]
    if let Ok(dir) = std::env::var("ALIEN_DEVICE_KEY_TOOLS") {
        return Command::new(Path::new(&dir).join(program));
    }
    Command::new(program)
}

/// HMAC-SHA256 (RFC 2104).
fn hmac_sha256(key: &[u8], data: &[&[u8]]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    for part in data {
        inner.update(part);
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// The ML-DSA-65 seed from the 32-byte ECDH secret a hardware key made with
/// the device's fixed peer key: HKDF-SHA256 (RFC 5869) with an empty salt,
/// the secret as input and [`SEED_LABEL`] followed by the peer key's DER as
/// info, so a different peer file gives a different seed. The 32 bytes
/// wanted are the first block of HKDF-Expand.
fn seed_from_ecdh(secret: &[u8], peer_der: &[u8]) -> Result<zeroize::Zeroizing<[u8; 32]>> {
    if secret.len() != 32 {
        return Err(AlienError::new(ErrorData::SigningFailed {
            message: format!(
                "The ECDH secret from the device is {} bytes, not 32",
                secret.len()
            ),
        }));
    }
    let extracted = zeroize::Zeroizing::new(hmac_sha256(&[0u8; 32], &[secret]));
    Ok(zeroize::Zeroizing::new(hmac_sha256(
        &extracted[..],
        &[SEED_LABEL, peer_der, &[1u8]],
    )))
}

/// A fresh P-256 public key as DER, the fixed peer of a device's ECDH. Its
/// private half is dropped at once: only the hardware key's side matters.
fn new_peer() -> Result<Vec<u8>> {
    let key = alien_signing::SecretKey::generate_with(Algorithm::EcdsaP256)
        .context(signing_failed("make the peer key"))?;
    p256_spki(&key.public_key())
}

/// The peer key stored beside the device key.
const PEER_FILE: &str = "peer.der";

fn write_peer(dir: &Path) -> Result<Vec<u8>> {
    let peer = new_peer()?;
    std::fs::write(dir.join(PEER_FILE), &peer)
        .into_alien_error()
        .context(file_failed(dir, "write the peer key"))?;
    Ok(peer)
}

fn read_peer(dir: &Path) -> Result<Vec<u8>> {
    std::fs::read(dir.join(PEER_FILE))
        .into_alien_error()
        .context(file_failed(dir, "read the peer key"))
}

/// A composite signature of `message`: `ecdsa` signs `M'` in the P-256 half's
/// hardware, `mldsa` signs the same `M'`.
fn composite_signature(
    message: &[u8],
    ecdsa: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
    mldsa: impl FnOnce(&[u8]) -> Result<Vec<u8>>,
) -> Result<String> {
    let representative = alien_signing::hybrid::message_representative(message);
    let ecdsa = ecdsa(&representative)?;
    let mldsa = mldsa(&representative)?;
    let joined = alien_signing::hybrid::join_signature(&mldsa, &ecdsa).map_err(|reason| {
        AlienError::new(ErrorData::SigningFailed {
            message: format!("Could not join the signature halves: {reason}"),
        })
    })?;
    Ok(alien_signing::key::hybrid_signature_text(&joined))
}

/// The uncompressed P-256 point of a P-256 key: the last 65 bytes of its
/// DER SubjectPublicKeyInfo.
fn p256_point(key: &PublicKey) -> Result<Vec<u8>> {
    let der = p256_spki(key)?;
    Ok(der[26..].to_vec())
}

/// The DER SubjectPublicKeyInfo of a P-256 key.
fn p256_spki(key: &PublicKey) -> Result<Vec<u8>> {
    key.as_str()
        .strip_prefix(alien_signing::PUBLIC_KEY_PREFIX)
        .and_then(|text| STANDARD.decode(text).ok())
        .filter(|der| der.len() == 91 && der[26] == 0x04)
        .ok_or_else(|| {
            AlienError::new(ErrorData::SigningFailed {
                message: "The device key is not an uncompressed P-256 key".to_string(),
            })
        })
}

/// Which secure hardware holds a device key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Backend {
    /// The Secure Enclave of a Mac.
    SecureEnclave,
    /// A TPM 2.0, through `tpm2-tools`.
    Tpm,
    /// A YubiKey's PIV applet, slot 9c.
    Yubikey,
    /// A key in a file in the signing home.
    Software,
}

impl Backend {
    /// Every backend, in the order they are tried.
    pub const ALL: [Backend; 3] = [Backend::SecureEnclave, Backend::Tpm, Backend::Yubikey];

    /// The first hardware backend this machine has, if any.
    pub fn detect() -> Option<Backend> {
        // Test builds can ask for a software key on a machine that has a TPM.
        #[cfg(any(test, feature = "test-device-env"))]
        if std::env::var("ALIEN_DEVICE_KEY_BACKEND").is_ok_and(|backend| backend == "software") {
            return None;
        }
        Self::ALL.into_iter().find(|backend| backend.available())
    }

    /// Name for display.
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::SecureEnclave => "secure-enclave",
            Backend::Tpm => "tpm",
            Backend::Yubikey => "yubikey",
            Backend::Software => "software",
        }
    }

    /// The hardware, as `devices list` names it. A test build pointed at a
    /// TPM simulator says so.
    pub fn hardware(self) -> &'static str {
        match self {
            Backend::SecureEnclave => "Secure Enclave",
            Backend::Tpm if tpm_tcti() != MACHINE_TPM => "TPM simulator (test build)",
            Backend::Tpm => "TPM",
            Backend::Yubikey => "YubiKey",
            Backend::Software => "software key",
        }
    }

    /// What the person does to sign, as the prompt names it; `None` for a
    /// software key, which signs without asking.
    pub fn gesture(self) -> Option<&'static str> {
        match self {
            Backend::SecureEnclave => Some("Touch ID"),
            Backend::Tpm => Some("TPM PIN"),
            Backend::Yubikey => Some("YubiKey touch"),
            Backend::Software => None,
        }
    }

    /// The name `alien_signing` records on the signer list.
    pub fn key_backend(self) -> alien_signing::signer_list::KeyBackend {
        use alien_signing::signer_list::KeyBackend;
        match self {
            Backend::SecureEnclave => KeyBackend::SecureEnclave,
            Backend::Tpm => KeyBackend::Tpm,
            Backend::Yubikey => KeyBackend::Yubikey,
            Backend::Software => KeyBackend::Software,
        }
    }

    /// Whether the backend can make `algorithm` keys.
    pub fn supports(self, algorithm: Algorithm) -> bool {
        match algorithm {
            Algorithm::EcdsaP256 => true,
            Algorithm::EcdsaP256MlDsa65 => true,
        }
    }

    /// Whether this machine has what the backend needs.
    pub fn available(self) -> bool {
        match self {
            Backend::Software => true,
            Backend::SecureEnclave => cfg!(target_os = "macos") && which::which("swift").is_ok(),
            Backend::Tpm => {
                which::which("tpm2_create").is_ok()
                    && (tpm_tcti() != MACHINE_TPM || Path::new("/dev/tpmrm0").exists())
            }
            Backend::Yubikey => {
                which::which("yubico-piv-tool").is_ok()
                    && Command::new("yubico-piv-tool")
                        .args(["-a", "status"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|status| status.success())
            }
        }
    }
}

/// A device key, by where its handle lives on disk.
#[derive(Debug, Clone)]
pub struct DeviceKey {
    /// Backend holding the key.
    pub backend: Backend,
    /// Directory with the backend's handle files.
    pub dir: PathBuf,
    /// The public key.
    pub public_key: PublicKey,
}

impl DeviceKey {
    /// Create an `algorithm` key on `backend`, keeping its handle in `dir`.
    /// A backend that can't hold that algorithm is refused before anything
    /// is created; it never falls back to another algorithm.
    pub fn create(backend: Backend, algorithm: Algorithm, dir: &Path) -> Result<Self> {
        if !backend.supports(algorithm) {
            return Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "{} keys are not supported on this device yet ({}); use --algorithm {}",
                    algorithm.display_name(),
                    backend.hardware(),
                    Algorithm::EcdsaP256.as_str()
                ),
            }));
        }
        std::fs::create_dir_all(dir)
            .into_alien_error()
            .context(file_failed(dir, "create the device key directory"))?;
        restrict_dir(dir)?;
        let public_key = match backend {
            Backend::Tpm => tpm::create(dir, algorithm)?,
            Backend::Yubikey => yubikey::create(dir, algorithm)?,
            Backend::SecureEnclave => secure_enclave::create(dir, algorithm)?,
            Backend::Software => software::create(dir, algorithm)?,
        };
        if public_key.algorithm() != algorithm {
            return Err(AlienError::new(ErrorData::SigningFailed {
                message: format!(
                    "The {} backend made a {} key, not {}",
                    backend.as_str(),
                    public_key.algorithm(),
                    algorithm
                ),
            }));
        }
        std::fs::write(dir.join("public.txt"), public_key.as_str())
            .into_alien_error()
            .context(file_failed(dir, "write the public key"))?;
        Ok(Self {
            backend,
            dir: dir.to_path_buf(),
            public_key,
        })
    }

    /// Open the key created in `dir`.
    pub fn open(backend: Backend, dir: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(dir.join("public.txt"))
            .into_alien_error()
            .context(file_failed(dir, "read the device public key"))?;
        let public_key =
            PublicKey::parse(text.trim()).context(signing_failed("read the device public key"))?;
        Ok(Self {
            backend,
            dir: dir.to_path_buf(),
            public_key,
        })
    }

    /// The key type and, for a composite key, where each half lives, as
    /// `devices list` shows this device.
    pub fn halves(&self) -> String {
        let algorithm = self.public_key.algorithm();
        if algorithm == Algorithm::EcdsaP256 {
            return algorithm.display_name().to_string();
        }
        let places = match self.backend {
            Backend::Software => "both halves in the key file".to_string(),
            Backend::Tpm => "P-256 in the TPM, ML-DSA-65 seed from a TPM key".to_string(),
            Backend::Yubikey => {
                "P-256 on the YubiKey, ML-DSA-65 seed sealed by its slot 9d key".to_string()
            }
            Backend::SecureEnclave => match secure_enclave::layout(&self.dir) {
                secure_enclave::Layout::MlDsaInHardware => {
                    "both halves in the Secure Enclave".to_string()
                }
                secure_enclave::Layout::SealedSeed if secure_enclave::can_hold_mldsa() => {
                    "P-256 in the Secure Enclave, ML-DSA-65 seed sealed by a Secure Enclave key; this Mac can now keep both halves in the Secure Enclave, in a new device key"
                        .to_string()
                }
                secure_enclave::Layout::SealedSeed => {
                    "P-256 in the Secure Enclave, ML-DSA-65 seed sealed by a Secure Enclave key"
                        .to_string()
                }
                secure_enclave::Layout::P256 => "no ML-DSA-65 half".to_string(),
            },
        };
        format!("{} ({places})", algorithm.display_name())
    }

    /// Sign `message`; the hardware asks for the person's presence.
    pub fn sign(&self, message: &[u8]) -> Result<String> {
        let mut signatures = self.sign_all(&[message.to_vec()])?;
        signatures.pop().ok_or_else(|| {
            AlienError::new(ErrorData::SigningFailed {
                message: format!("The {} key returned no signature", self.backend.as_str()),
            })
        })
    }

    /// Sign every message, asking for the person's presence once where the
    /// hardware allows it (Touch ID, a TPM PIN; a YubiKey asks for a touch
    /// per signature). Each signature is checked against the public key
    /// before it is returned, so a backend fault never produces a signature
    /// enforcers will refuse.
    pub fn sign_all(&self, messages: &[Vec<u8>]) -> Result<Vec<String>> {
        let signatures = match self.backend {
            Backend::Tpm => tpm::sign_all(&self.dir, self.public_key.algorithm(), messages)?,
            Backend::Yubikey => {
                yubikey::sign_all(&self.dir, self.public_key.algorithm(), messages)?
            }
            Backend::SecureEnclave => {
                secure_enclave::sign_all(&self.dir, self.public_key.algorithm(), messages)?
            }
            Backend::Software => software::sign_all(&self.dir, messages)?,
        };
        if signatures.len() != messages.len() {
            return Err(AlienError::new(ErrorData::SigningFailed {
                message: format!(
                    "The {} key returned {} signatures for {} messages",
                    self.backend.as_str(),
                    signatures.len(),
                    messages.len()
                ),
            }));
        }
        for (message, signature) in messages.iter().zip(&signatures) {
            self.public_key
                .verify(message, signature)
                .context(signing_failed(&format!(
                    "check the {} signature",
                    self.backend.as_str()
                )))?;
        }
        Ok(signatures)
    }
}

pub(crate) mod software {
    //! A key in `software.pem`, readable by its owner only: one PKCS#8 block
    //! for P-256, two for the composite.

    use super::*;
    use alien_signing::SecretKey;

    /// The key file inside the device directory.
    pub const KEY_FILE: &str = "software.pem";

    pub(super) fn create(dir: &Path, algorithm: Algorithm) -> Result<PublicKey> {
        let key = SecretKey::generate_with(algorithm)
            .context(signing_failed("create the software key"))?;
        let pem = zeroize::Zeroizing::new(
            key.to_pkcs8_pem()
                .context(signing_failed("encode the software key"))?,
        );
        write_private(&dir.join(KEY_FILE), &pem)?;
        Ok(key.public_key())
    }

    pub(super) fn sign_all(dir: &Path, messages: &[Vec<u8>]) -> Result<Vec<String>> {
        let path = dir.join(KEY_FILE);
        let pem = zeroize::Zeroizing::new(
            std::fs::read_to_string(&path)
                .into_alien_error()
                .context(file_failed(&path, "read the software key"))?,
        );
        let key =
            SecretKey::from_pkcs8_pem(&pem).context(signing_failed("read the software key"))?;
        Ok(messages.iter().map(|message| key.sign(message)).collect())
    }
}

mod tpm {
    //! A TPM 2.0 key under the owner hierarchy's default primary, with a PIN.
    //! The primary is re-derived from the same template each time, so only
    //! the wrapped key blobs are kept on disk; they are useless without this
    //! machine's TPM.
    //!
    //! A composite key adds an HMAC key under the same primary with the same
    //! PIN (`seed.pub`, `seed.priv`). Its HMAC of [`SEED_LABEL`] is the
    //! ML-DSA-65 seed: the TPM makes the HMAC key and never releases it, so
    //! the seed exists only in this process while it signs, after the PIN.

    use super::*;
    use alien_signing::hybrid::{self, MlDsaKey};
    use zeroize::Zeroizing;

    const ATTRIBUTES: &str = "fixedtpm|fixedparent|sensitivedataorigin|userwithauth|sign";
    use super::SEED_LABEL;

    pub(super) fn create(dir: &Path, algorithm: Algorithm) -> Result<PublicKey> {
        let pin = Zeroizing::new(super::pin("Choose a PIN for the TPM signing key")?);
        primary(dir)?;
        create_key(
            dir,
            "ecc256:ecdsa-sha256",
            "key",
            &pin,
            "create the TPM key",
        )?;
        if algorithm == Algorithm::EcdsaP256MlDsa65 {
            create_key(
                dir,
                "hmac",
                "seed",
                &pin,
                "create the TPM key for the ML-DSA-65 seed",
            )?;
        }
        let result = loaded_public(dir, algorithm, &pin);
        cleanup(dir);
        result
    }

    fn loaded_public(dir: &Path, algorithm: Algorithm, pin: &str) -> Result<PublicKey> {
        load(dir, "key")?;
        tpm(
            tpm2("tpm2_readpublic").args(["-Q", "-c", "key.ctx", "-f", "der", "-o", "key.der"]),
            dir,
            None,
            "read the TPM public key",
        )?;
        let p256 = public_from_der(&dir.join("key.der"))?;
        if algorithm == Algorithm::EcdsaP256 {
            return Ok(p256);
        }
        load(dir, "seed")?;
        let mldsa = mldsa_key(dir, pin)?;
        PublicKey::hybrid_from_halves(&mldsa.public_key_bytes(), &super::p256_point(&p256)?)
            .context(signing_failed("join the TPM key's halves"))
    }

    pub(super) fn sign_all(
        dir: &Path,
        algorithm: Algorithm,
        messages: &[Vec<u8>],
    ) -> Result<Vec<String>> {
        let pin = Zeroizing::new(super::pin("TPM signing key PIN")?);
        let result = (|| {
            primary(dir)?;
            load(dir, "key")?;
            match algorithm {
                Algorithm::EcdsaP256 => messages
                    .iter()
                    .map(|message| sign_loaded(dir, message, &pin).map(|der| STANDARD.encode(der)))
                    .collect(),
                Algorithm::EcdsaP256MlDsa65 => {
                    load(dir, "seed")?;
                    let mldsa = mldsa_key(dir, &pin)?;
                    messages
                        .iter()
                        .map(|message| {
                            let representative = hybrid::message_representative(message);
                            let ecdsa = sign_loaded(dir, &representative, &pin)?;
                            let mldsa = mldsa
                                .sign_representative(&representative)
                                .map_err(signing_error)?;
                            let joined =
                                hybrid::join_signature(&mldsa, &ecdsa).map_err(signing_error)?;
                            Ok(alien_signing::key::hybrid_signature_text(&joined))
                        })
                        .collect()
                }
            }
        })();
        cleanup(dir);
        result
    }

    /// The ML-DSA-65 key from the loaded seed key's HMAC of [`SEED_LABEL`].
    fn mldsa_key(dir: &Path, pin: &str) -> Result<MlDsaKey> {
        std::fs::write(dir.join("label.bin"), SEED_LABEL)
            .into_alien_error()
            .context(file_failed(dir, "write the seed label"))?;
        let result = tpm_output(
            tpm2("tpm2_hmac").args([
                "-c",
                "seed.ctx",
                "-p",
                "file:-",
                "-g",
                "sha256",
                "--hex",
                "label.bin",
            ]),
            dir,
            Some(pin.as_bytes()),
            "derive the ML-DSA-65 seed with the TPM",
        );
        let _ = std::fs::remove_file(dir.join("label.bin"));
        let hex = Zeroizing::new(result?);
        let mut seed = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(hex.trim(), seed.as_mut_slice())
            .map_err(|_| signing_error("the TPM's HMAC is not 32 bytes of hex"))?;
        Ok(MlDsaKey::from_seed(&seed))
    }

    fn create_key(dir: &Path, algorithm: &str, name: &str, pin: &str, action: &str) -> Result<()> {
        let public = format!("{name}.pub");
        let private = format!("{name}.priv");
        tpm(
            tpm2("tpm2_create").args([
                "-Q",
                "-C",
                "primary.ctx",
                "-G",
                algorithm,
                "-u",
                &public,
                "-r",
                &private,
                "-a",
                ATTRIBUTES,
                "-p",
                "file:-",
            ]),
            dir,
            Some(pin.as_bytes()),
            action,
        )
    }

    /// The DER ECDSA signature of the loaded P-256 key over `message`.
    fn sign_loaded(dir: &Path, message: &[u8], pin: &str) -> Result<Vec<u8>> {
        std::fs::write(dir.join("message.bin"), message)
            .into_alien_error()
            .context(file_failed(dir, "write the message to sign"))?;
        let result = tpm(
            tpm2("tpm2_sign").args([
                "-Q",
                "-c",
                "key.ctx",
                "-p",
                "file:-",
                "-g",
                "sha256",
                "-f",
                "plain",
                "-o",
                "signature.der",
                "message.bin",
            ]),
            dir,
            Some(pin.as_bytes()),
            "sign with the TPM key",
        );
        let signature = result.and_then(|()| {
            std::fs::read(dir.join("signature.der"))
                .into_alien_error()
                .context(file_failed(dir, "read the TPM signature"))
        });
        let _ = std::fs::remove_file(dir.join("message.bin"));
        let _ = std::fs::remove_file(dir.join("signature.der"));
        signature
    }

    fn primary(dir: &Path) -> Result<()> {
        tpm(
            tpm2("tpm2_createprimary").args([
                "-Q",
                "-C",
                "o",
                "-g",
                "sha256",
                "-G",
                "ecc256",
                "-c",
                "primary.ctx",
            ]),
            dir,
            None,
            "derive the TPM primary key",
        )
    }

    /// Load `<name>.pub`/`<name>.priv` as `<name>.ctx`.
    fn load(dir: &Path, name: &str) -> Result<()> {
        let (public, private, context) = (
            format!("{name}.pub"),
            format!("{name}.priv"),
            format!("{name}.ctx"),
        );
        tpm(
            tpm2("tpm2_load").args([
                "-Q",
                "-C",
                "primary.ctx",
                "-u",
                &public,
                "-r",
                &private,
                "-c",
                &context,
            ]),
            dir,
            None,
            "load the TPM key",
        )
    }

    fn cleanup(dir: &Path) {
        // Transient contexts only; the wrapped keys stay.
        for file in ["primary.ctx", "key.ctx", "seed.ctx", "label.bin"] {
            let _ = std::fs::remove_file(dir.join(file));
        }
    }

    fn signing_error(reason: &str) -> AlienError<ErrorData> {
        AlienError::new(ErrorData::SigningFailed {
            message: format!("Could not sign with the TPM key: {reason}"),
        })
    }

    /// Runs one tpm2-tools command, then flushes the transient objects it
    /// loaded. Without a resource manager (a TPM simulator, or `/dev/tpm0`)
    /// they stay loaded, and a TPM has only a few slots for them. The
    /// context files stay usable: later commands load them again.
    fn tpm(command: &mut Command, dir: &Path, input: Option<&[u8]>, action: &str) -> Result<()> {
        tpm_output(command, dir, input, action).map(|_| ())
    }

    /// [`tpm`], returning the command's output.
    fn tpm_output(
        command: &mut Command,
        dir: &Path,
        input: Option<&[u8]>,
        action: &str,
    ) -> Result<String> {
        let result = output(command, dir, input, action);
        let flushed = run(
            tpm2("tpm2_flushcontext").arg("-t"),
            dir,
            None,
            "flush the TPM's transient objects",
        );
        // The command's own error first: it says what went wrong.
        result.and_then(|output| flushed.map(|()| output))
    }
}

mod yubikey {
    //! A key generated on a YubiKey in PIV slot 9c (digital signature), with
    //! touch required for every use.
    //!
    //! A composite key adds a P-256 key in slot 9d (key management, touch
    //! required). The ML-DSA-65 seed is [`seed_from_ecdh`] of ECDH between
    //! that key and the device's fixed peer key (`peer.der`, made at creation,
    //! its private half dropped), run through `pkcs11-tool`
    //! and the YubiKey's `libykcs11`, because `yubico-piv-tool` has no ECDH
    //! action. The secret reaches this process through a named pipe, so it is
    //! never in a file, and the PIN reaches the tool through its environment,
    //! not its arguments.

    use super::*;
    use alien_signing::hybrid::MlDsaKey;
    use zeroize::Zeroizing;

    /// PKCS#11 object id of PIV slot 9d in `libykcs11`.
    const KEY_MANAGEMENT_ID: &str = "03";
    const PIN_VARIABLE: &str = "ALIEN_YUBIKEY_PIV_PIN";
    const MODULE_VARIABLE: &str = "ALIEN_YKCS11_MODULE";
    const MODULES: [&str; 5] = [
        "/usr/lib/x86_64-linux-gnu/libykcs11.so",
        "/usr/lib/aarch64-linux-gnu/libykcs11.so",
        "/usr/lib64/libykcs11.so",
        "/opt/homebrew/lib/libykcs11.dylib",
        "/usr/local/lib/libykcs11.dylib",
    ];

    pub(super) fn create(dir: &Path, algorithm: Algorithm) -> Result<PublicKey> {
        // Refused before the YubiKey is touched.
        let module = match algorithm {
            Algorithm::EcdsaP256 => None,
            Algorithm::EcdsaP256MlDsa65 => Some(pkcs11_module()?),
        };
        // Generating replaces whatever key a slot holds, and 9d is often
        // someone's decryption key: refuse before touching either slot.
        let slots: &[&str] = if module.is_some() {
            &["9c", "9d"]
        } else {
            &["9c"]
        };
        for slot in slots {
            refuse_occupied_slot(dir, slot)?;
        }
        run(
            tool("yubico-piv-tool").args([
                "-a",
                "generate",
                "-s",
                "9c",
                "-A",
                "ECCP256",
                "--touch-policy=always",
                "--pin-policy=once",
                "-o",
                "public.pem",
            ]),
            dir,
            None,
            "generate the YubiKey key",
        )?;
        let pem = std::fs::read_to_string(dir.join("public.pem"))
            .into_alien_error()
            .context(file_failed(dir, "read the YubiKey public key"))?;
        let der = pem
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect::<String>();
        let p256 = PublicKey::parse(&format!("ecdsa-p256:{der}"))
            .context(signing_failed("read the YubiKey public key"))?;
        let Some(module) = module else {
            return Ok(p256);
        };
        super::write_peer(dir)?;
        run(
            tool("yubico-piv-tool").args([
                "-a",
                "generate",
                "-s",
                "9d",
                "-A",
                "ECCP256",
                "--touch-policy=always",
                "--pin-policy=once",
                "-o",
                "key-management.pem",
            ]),
            dir,
            None,
            "generate the YubiKey key-management key",
        )?;
        let pin = Zeroizing::new(super::pin("YubiKey PIV PIN")?);
        let mldsa = mldsa_key(dir, &module, &pin)?;
        PublicKey::hybrid_from_halves(&mldsa.public_key_bytes(), &super::p256_point(&p256)?)
            .context(signing_failed("join the YubiKey key's halves"))
    }

    /// Fails when PIV slot `slot` already holds a key. Firmware 5.3 and later
    /// answer `get-metadata` for a slot with a key; older firmware does not
    /// have it, so the slot's certificate in `status` is the only sign there
    /// (a key without a certificate is not detectable on those).
    fn refuse_occupied_slot(dir: &Path, slot: &str) -> Result<()> {
        let holds_key = output(
            tool("yubico-piv-tool").args(["-a", "get-metadata", "-s", slot]),
            dir,
            None,
            "check the YubiKey slot",
        )
        .is_ok()
            || output(
                tool("yubico-piv-tool").args(["-a", "status"]),
                dir,
                None,
                "check the YubiKey slots",
            )?
            .contains(&format!("Slot {slot}"));
        if holds_key {
            return Err(AlienError::new(ErrorData::SigningFailed {
                message: format!(
                    "PIV slot {slot} on this YubiKey already holds a key, and creating a device \
                     key would replace it for good. Nothing was changed. Use a YubiKey whose \
                     slot {slot} is empty, or free the slot first (back up what uses it, then \
                     run 'yubico-piv-tool -a delete-key -s {slot}')."
                ),
            }));
        }
        Ok(())
    }

    pub(super) fn sign_all(
        dir: &Path,
        algorithm: Algorithm,
        messages: &[Vec<u8>],
    ) -> Result<Vec<String>> {
        let pin = Zeroizing::new(super::pin("YubiKey PIV PIN")?);
        match algorithm {
            Algorithm::EcdsaP256 => messages
                .iter()
                .map(|message| sign_p256(dir, message, &pin).map(|der| STANDARD.encode(der)))
                .collect(),
            Algorithm::EcdsaP256MlDsa65 => {
                // One unseal for every message: one PIN, one touch.
                let mldsa = mldsa_key(dir, &pkcs11_module()?, &pin)?;
                messages
                    .iter()
                    .map(|message| {
                        super::composite_signature(
                            message,
                            |representative| sign_p256(dir, representative, &pin),
                            |representative| {
                                mldsa.sign_representative(representative).map_err(|reason| {
                                    AlienError::new(ErrorData::SigningFailed {
                                        message: format!(
                                            "Could not sign with the ML-DSA-65 key: {reason}"
                                        ),
                                    })
                                })
                            },
                        )
                    })
                    .collect()
            }
        }
    }

    /// The DER ECDSA signature of the 9c key over `message`.
    fn sign_p256(dir: &Path, message: &[u8], pin: &str) -> Result<Vec<u8>> {
        std::fs::write(dir.join("message.bin"), message)
            .into_alien_error()
            .context(file_failed(dir, "write the message to sign"))?;
        let result = run(
            tool("yubico-piv-tool").args([
                "-a",
                "verify-pin",
                "--stdin-input",
                "-a",
                "sign",
                "-s",
                "9c",
                "-A",
                "ECCP256",
                "-H",
                "SHA256",
                "-i",
                "message.bin",
                "-o",
                "signature.der",
            ]),
            dir,
            Some(pin.as_bytes()),
            "sign with the YubiKey",
        );
        let signature = result.and_then(|()| {
            std::fs::read(dir.join("signature.der"))
                .into_alien_error()
                .context(file_failed(dir, "read the YubiKey signature"))
        });
        let _ = std::fs::remove_file(dir.join("message.bin"));
        let _ = std::fs::remove_file(dir.join("signature.der"));
        signature
    }

    /// The ML-DSA-65 key sealed by the 9d key.
    fn mldsa_key(dir: &Path, module: &str, pin: &str) -> Result<MlDsaKey> {
        let secret = ecdh_secret(dir, module, pin)?;
        let peer = super::read_peer(dir)?;
        Ok(MlDsaKey::from_seed(&*super::seed_from_ecdh(
            &secret[..],
            &peer,
        )?))
    }

    /// The ECDH secret of the 9d key and the peer key, through a named pipe.
    fn ecdh_secret(dir: &Path, module: &str, pin: &str) -> Result<Zeroizing<[u8; 32]>> {
        use std::io::Read as _;
        // A fresh private directory per attempt: a pipe left by an interrupted
        // attempt can't block the next one.
        let scratch = tempfile::Builder::new()
            .prefix("alien-ecdh-")
            .tempdir()
            .into_alien_error()
            .context(file_failed(dir, "make a private directory for the pipe"))?;
        let pipe = scratch.path().join("secret.pipe");
        let pipe_name = pipe.to_string_lossy().to_string();
        run(
            Command::new("mkfifo").args(["-m", "600", &pipe_name]),
            dir,
            None,
            "make the pipe for the ECDH secret",
        )?;
        let result = (|| {
            // Opened for reading and writing before the tool starts: the
            // open never waits for the tool, and what the tool writes (32
            // bytes) waits in the pipe until it has exited.
            let mut reader = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pipe)
                .into_alien_error()
                .context(file_failed(&pipe, "open the pipe for the ECDH secret"))?;
            let mut command = tool("pkcs11-tool");
            command.env(PIN_VARIABLE, pin).args([
                "--module",
                module,
                "--login",
                "--pin",
                &format!("env:{PIN_VARIABLE}"),
                "--derive",
                "--mechanism",
                "ECDH1-DERIVE",
                "--id",
                KEY_MANAGEMENT_ID,
                "--input-file",
                super::PEER_FILE,
                "--output-file",
                &pipe_name,
            ]);
            run(
                &mut command,
                dir,
                None,
                "derive the ML-DSA-65 seed with the YubiKey",
            )?;
            let mut secret = Zeroizing::new([0u8; 32]);
            reader
                .read_exact(secret.as_mut_slice())
                .into_alien_error()
                .context(signing_failed("read the ECDH secret from the YubiKey"))?;
            Ok(secret)
        })();
        result
    }

    /// The `libykcs11` PKCS#11 module `pkcs11-tool` loads.
    fn pkcs11_module() -> Result<String> {
        let found = std::env::var(MODULE_VARIABLE)
            .ok()
            .filter(|path| Path::new(path).exists())
            .or_else(|| {
                MODULES
                    .into_iter()
                    .find(|path| Path::new(path).exists())
                    .map(str::to_string)
            });
        match (found, which::which("pkcs11-tool")) {
            (Some(module), Ok(_)) => Ok(module),
            #[cfg(any(test, feature = "test-device-env"))]
            _ if std::env::var("ALIEN_DEVICE_KEY_TOOLS").is_ok() => Ok("fake-ykcs11".to_string()),
            _ => Err(AlienError::new(ErrorData::ConfigurationError {
                message: format!(
                    "A YubiKey ML-DSA-65 key needs 'pkcs11-tool' (OpenSC) and the YubiKey's libykcs11 (yubico-piv-tool); set {MODULE_VARIABLE} to its path if it is not in a standard place"
                ),
            })),
        }
    }
}

mod secure_enclave {
    //! A CryptoKit Secure Enclave key that requires user presence (Touch ID
    //! or the login password) for every signature. CryptoKit returns the key
    //! as an opaque blob that only this Mac's Secure Enclave can use, so no
    //! keychain entitlement is needed.
    //!
    //! A composite key has one of two layouts, by which blob sits beside
    //! `key.blob`:
    //! - `mldsa.blob`, on macOS 26 and later: a Secure Enclave ML-DSA-65 key.
    //!   Both halves are in hardware and one `LAContext` covers both.
    //! - `agree.blob`, on older macOS: a Secure Enclave key-agreement key. The
    //!   ML-DSA-65 seed is [`seed_from_ecdh`] of its ECDH with the fixed peer key
    //!   in `peer.der` (made at creation, its private half dropped), computed after the same Touch ID and held in memory only while
    //!   signing.

    use super::*;
    use alien_signing::hybrid::{self, MlDsaKey};

    /// The hardware ML-DSA-65 key's blob (macOS 26 and later).
    pub const MLDSA_BLOB: &str = "mldsa.blob";
    /// The key-agreement key's blob (older macOS).
    pub const AGREE_BLOB: &str = "agree.blob";

    /// Where a composite key's ML-DSA-65 half lives.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Layout {
        /// P-256 only.
        P256,
        /// ML-DSA-65 key in the Secure Enclave.
        MlDsaInHardware,
        /// ML-DSA-65 seed sealed by a Secure Enclave key.
        SealedSeed,
    }

    /// Whether this Mac (macOS 26 or later) can keep an ML-DSA-65 key in the
    /// Secure Enclave.
    pub fn can_hold_mldsa() -> bool {
        cfg!(target_os = "macos")
            && tool("sw_vers")
                .arg("-productVersion")
                .output()
                .ok()
                .and_then(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .trim()
                        .split('.')
                        .next()
                        .and_then(|major| major.parse::<u32>().ok())
                })
                .is_some_and(|major| major >= 26)
    }

    pub fn layout(dir: &Path) -> Layout {
        if dir.join(MLDSA_BLOB).exists() {
            Layout::MlDsaInHardware
        } else if dir.join(AGREE_BLOB).exists() {
            Layout::SealedSeed
        } else {
            Layout::P256
        }
    }

    const CREATE: &str = r#"// alien-helper: create
import CryptoKit
import Foundation
var error: Unmanaged<CFError>?
guard let access = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, [.privateKeyUsage, .userPresence], &error) else { exit(2) }
let key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
try key.dataRepresentation.write(to: URL(fileURLWithPath: "key.blob"))
FileHandle.standardOutput.write(key.publicKey.derRepresentation.base64EncodedData())
"#;

    // Line 1: the P-256 public key (DER, base64). Line 2: `mldsa` or `seed`.
    // Line 3: the ML-DSA-65 public key (`mldsa`), or the ECDH secret (`seed`)
    // that the CLI hashes into the seed. One authentication context covers
    // every key made here, so Touch ID asks once.
    const CREATE_MLDSA: &str = r#"// alien-helper: create-mldsa
import CryptoKit
import Foundation
import LocalAuthentication
var error: Unmanaged<CFError>?
guard let access = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, [.privateKeyUsage, .userPresence], &error) else { exit(2) }
let context = LAContext()
let key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access, authenticationContext: context)
try key.dataRepresentation.write(to: URL(fileURLWithPath: "key.blob"))
guard #available(macOS 26.0, *) else { exit(4) }
let mldsa = try SecureEnclave.MLDSA65.PrivateKey(accessControl: access, authenticationContext: context)
try mldsa.dataRepresentation.write(to: URL(fileURLWithPath: "mldsa.blob"))
let lines = [key.publicKey.derRepresentation.base64EncodedString(), "mldsa", mldsa.publicKey.rawRepresentation.base64EncodedString()]
FileHandle.standardOutput.write(lines.joined(separator: "\n").data(using: .utf8)!)
"#;

    // Line 1: the P-256 public key (DER, base64). Line 2: `seed`. Line 3: the
    // ECDH secret that the CLI hashes into the seed. This script names no
    // macOS 26 type, so it compiles with an older SDK. One authentication
    // context covers both keys, so Touch ID asks once.
    const CREATE_SEALED: &str = r#"// alien-helper: create-sealed
import CryptoKit
import Foundation
import LocalAuthentication
var error: Unmanaged<CFError>?
guard let access = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, [.privateKeyUsage, .userPresence], &error) else { exit(2) }
let context = LAContext()
let key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access, authenticationContext: context)
try key.dataRepresentation.write(to: URL(fileURLWithPath: "key.blob"))
let agree = try SecureEnclave.P256.KeyAgreement.PrivateKey(accessControl: access, authenticationContext: context)
try agree.dataRepresentation.write(to: URL(fileURLWithPath: "agree.blob"))
let peer = try P256.KeyAgreement.PublicKey(derRepresentation: try Data(contentsOf: URL(fileURLWithPath: "peer.der")))
let secret = try agree.sharedSecretFromKeyAgreement(with: peer)
let lines = [key.publicKey.derRepresentation.base64EncodedString(), "seed", secret.withUnsafeBytes { Data($0) }.base64EncodedString()]
FileHandle.standardOutput.write(lines.joined(separator: "\n").data(using: .utf8)!)
"#;

    // One authentication context for every message, so Touch ID asks once
    // for all the statements of one release.
    const SIGN: &str = r#"// alien-helper: sign
import CryptoKit
import Foundation
import LocalAuthentication
let blob = try Data(contentsOf: URL(fileURLWithPath: "key.blob"))
let context = LAContext()
let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: blob, authenticationContext: context)
let input = String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
var signatures: [String] = []
for line in input.split(separator: "\n") {
    guard let message = Data(base64Encoded: String(line)) else { exit(3) }
    let signature = try key.signature(for: message)
    signatures.append(signature.derRepresentation.base64EncodedString())
}
FileHandle.standardOutput.write(signatures.joined(separator: "\n").data(using: .utf8)!)
"#;

    // Each input line is an `M'`. Each output line is `<ECDSA DER> <ML-DSA-65
    // signature>` (both base64), the ML-DSA-65 one with the label as context.
    const SIGN_MLDSA: &str = r#"// alien-helper: sign-mldsa
import CryptoKit
import Foundation
import LocalAuthentication
let context = LAContext()
let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: try Data(contentsOf: URL(fileURLWithPath: "key.blob")), authenticationContext: context)
guard #available(macOS 26.0, *) else { exit(4) }
let mldsa = try SecureEnclave.MLDSA65.PrivateKey(dataRepresentation: try Data(contentsOf: URL(fileURLWithPath: "mldsa.blob")), authenticationContext: context)
let label = Data("COMPSIG-MLDSA65-ECDSA-P256-SHA512".utf8)
let input = String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
var lines: [String] = []
for line in input.split(separator: "\n") {
    guard let message = Data(base64Encoded: String(line)) else { exit(3) }
    let ecdsa = try key.signature(for: message)
    let signature = try mldsa.signature(for: message, context: label)
    lines.append(ecdsa.derRepresentation.base64EncodedString() + " " + signature.base64EncodedString())
}
FileHandle.standardOutput.write(lines.joined(separator: "\n").data(using: .utf8)!)
"#;

    // Line 1 is the ECDH secret of the key-agreement key and `peer.der`; then one ECDSA DER signature per input line (an `M'`).
    const SIGN_SEALED: &str = r#"// alien-helper: sign-sealed
import CryptoKit
import Foundation
import LocalAuthentication
let context = LAContext()
let key = try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: try Data(contentsOf: URL(fileURLWithPath: "key.blob")), authenticationContext: context)
let agree = try SecureEnclave.P256.KeyAgreement.PrivateKey(dataRepresentation: try Data(contentsOf: URL(fileURLWithPath: "agree.blob")), authenticationContext: context)
let peer = try P256.KeyAgreement.PublicKey(derRepresentation: try Data(contentsOf: URL(fileURLWithPath: "peer.der")))
let secret = try agree.sharedSecretFromKeyAgreement(with: peer)
var lines = [secret.withUnsafeBytes { Data($0) }.base64EncodedString()]
let input = String(decoding: FileHandle.standardInput.readDataToEndOfFile(), as: UTF8.self)
for line in input.split(separator: "\n") {
    guard let message = Data(base64Encoded: String(line)) else { exit(3) }
    lines.append(try key.signature(for: message).derRepresentation.base64EncodedString())
}
FileHandle.standardOutput.write(lines.joined(separator: "\n").data(using: .utf8)!)
"#;

    pub(super) fn create(dir: &Path, algorithm: Algorithm) -> Result<PublicKey> {
        if algorithm == Algorithm::EcdsaP256 {
            let output = swift(dir, CREATE, &[], "create the Secure Enclave key")?;
            return PublicKey::parse(&format!("ecdsa-p256:{}", output.trim()))
                .context(signing_failed("read the Secure Enclave public key"));
        }
        let peer = super::write_peer(dir)?;
        // The script is chosen here, not in Swift: a name from a newer SDK
        // fails to compile even behind `#available`.
        let script = if can_hold_mldsa() {
            CREATE_MLDSA
        } else {
            CREATE_SEALED
        };
        let output = swift(
            dir,
            script,
            &[],
            "create the Secure Enclave key and its ML-DSA-65 half",
        )?;
        public_from_created(&output, &peer)
    }

    /// The composite public key from [`CREATE_MLDSA`]'s or [`CREATE_SEALED`]'s output.
    pub(super) fn public_from_created(output: &str, peer: &[u8]) -> Result<PublicKey> {
        let lines: Vec<&str> = output.lines().map(str::trim).collect();
        let [p256, mode, material] = lines.as_slice() else {
            return Err(AlienError::new(ErrorData::SigningFailed {
                message: "The Secure Enclave helper gave an unexpected answer".to_string(),
            }));
        };
        let p256 = PublicKey::parse(&format!("ecdsa-p256:{p256}"))
            .context(signing_failed("read the Secure Enclave public key"))?;
        let material = zeroize::Zeroizing::new(
            STANDARD
                .decode(material)
                .into_alien_error()
                .context(signing_failed("read the Secure Enclave ML-DSA-65 half"))?,
        );
        let mldsa = match *mode {
            "mldsa" => material.to_vec(),
            "seed" => {
                MlDsaKey::from_seed(&*super::seed_from_ecdh(&material, peer)?).public_key_bytes()
            }
            _ => {
                return Err(AlienError::new(ErrorData::SigningFailed {
                    message: "The Secure Enclave helper gave an unexpected answer".to_string(),
                }))
            }
        };
        PublicKey::hybrid_from_halves(&mldsa, &super::p256_point(&p256)?)
            .context(signing_failed("join the Secure Enclave key's halves"))
    }

    pub(super) fn sign_all(
        dir: &Path,
        algorithm: Algorithm,
        messages: &[Vec<u8>],
    ) -> Result<Vec<String>> {
        if algorithm == Algorithm::EcdsaP256 {
            let input = encode_lines(messages);
            return Ok(swift(
                dir,
                SIGN,
                input.as_bytes(),
                "sign with the Secure Enclave key",
            )?
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect());
        }
        let representatives: Vec<Vec<u8>> = messages
            .iter()
            .map(|message| hybrid::message_representative(message))
            .collect();
        let input = encode_lines(&representatives);
        match layout(dir) {
            Layout::MlDsaInHardware => {
                let output = swift(
                    dir,
                    SIGN_MLDSA,
                    input.as_bytes(),
                    "sign with the Secure Enclave keys",
                )?;
                join_hardware_signatures(&output, messages.len())
            }
            Layout::SealedSeed => {
                let output = swift(
                    dir,
                    SIGN_SEALED,
                    input.as_bytes(),
                    "sign with the Secure Enclave key",
                )?;
                join_sealed_signatures(&output, &representatives, &super::read_peer(dir)?)
            }
            Layout::P256 => Err(AlienError::new(ErrorData::SigningFailed {
                message: "This Secure Enclave key has no ML-DSA-65 half".to_string(),
            })),
        }
    }

    fn encode_lines(messages: &[Vec<u8>]) -> String {
        messages
            .iter()
            .map(|message| STANDARD.encode(message))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn bad_answer() -> AlienError<ErrorData> {
        AlienError::new(ErrorData::SigningFailed {
            message: "The Secure Enclave helper gave an unexpected answer".to_string(),
        })
    }

    fn decode(text: &str) -> Result<Vec<u8>> {
        STANDARD.decode(text.trim()).map_err(|_| bad_answer())
    }

    fn joined(mldsa: &[u8], ecdsa: &[u8]) -> Result<String> {
        let joined = hybrid::join_signature(mldsa, ecdsa).map_err(|_| bad_answer())?;
        Ok(alien_signing::key::hybrid_signature_text(&joined))
    }

    /// Composite signatures from [`SIGN_MLDSA`]'s `<ecdsa> <mldsa>` lines.
    pub(super) fn join_hardware_signatures(output: &str, count: usize) -> Result<Vec<String>> {
        let lines: Vec<&str> = output
            .lines()
            .filter(|line| !line.trim().is_empty())
            .collect();
        if lines.len() != count {
            return Err(bad_answer());
        }
        lines
            .into_iter()
            .map(|line| {
                let (ecdsa, mldsa) = line.split_once(' ').ok_or_else(bad_answer)?;
                joined(&decode(mldsa)?, &decode(ecdsa)?)
            })
            .collect()
    }

    /// Composite signatures from [`SIGN_SEALED`]'s secret line and ECDSA
    /// lines; the ML-DSA-65 half is signed here with the unsealed seed.
    pub(super) fn join_sealed_signatures(
        output: &str,
        representatives: &[Vec<u8>],
        peer: &[u8],
    ) -> Result<Vec<String>> {
        let mut lines = output.lines().filter(|line| !line.trim().is_empty());
        let secret = zeroize::Zeroizing::new(decode(lines.next().ok_or_else(bad_answer)?)?);
        let mldsa = MlDsaKey::from_seed(&*super::seed_from_ecdh(&secret, peer)?);
        let ecdsa: Vec<&str> = lines.collect();
        if ecdsa.len() != representatives.len() {
            return Err(bad_answer());
        }
        ecdsa
            .into_iter()
            .zip(representatives)
            .map(|(ecdsa, representative)| {
                let signature = mldsa
                    .sign_representative(representative)
                    .map_err(|_| bad_answer())?;
                joined(&signature, &decode(ecdsa)?)
            })
            .collect()
    }

    fn swift(
        dir: &Path,
        script: &str,
        input: &[u8],
        action: &str,
    ) -> Result<zeroize::Zeroizing<String>> {
        let path = dir.join("helper.swift");
        std::fs::write(&path, script)
            .into_alien_error()
            .context(file_failed(dir, "write the Secure Enclave helper"))?;
        let output = secret_output(tool("swift").arg("helper.swift"), dir, Some(input), action);
        let _ = std::fs::remove_file(path);
        output
    }
}

fn pin(prompt: &str) -> Result<String> {
    #[cfg(any(test, feature = "test-device-env"))]
    if let Ok(pin) = std::env::var(DEVICE_PIN_ENV) {
        return Ok(pin);
    }
    if !crate::output::can_prompt() {
        return Err(AlienError::new(ErrorData::ConfigurationError {
            message: format!("{prompt} is needed; run in a terminal"),
        }));
    }
    eprint!("{prompt}: ");
    console::Term::stderr()
        .read_secure_line()
        .into_alien_error()
        .context(ErrorData::CliInteractionFailed {
            message: "Failed to read the PIN".to_string(),
        })
}

fn run(command: &mut Command, dir: &Path, input: Option<&[u8]>, action: &str) -> Result<()> {
    output(command, dir, input, action).map(|_| ())
}

fn output(command: &mut Command, dir: &Path, input: Option<&[u8]>, action: &str) -> Result<String> {
    secret_output(command, dir, input, action).map(|text| text.to_string())
}

/// Like [`output`], for a tool that prints key material: the captured bytes
/// and the text are cleared when dropped.
fn secret_output(
    command: &mut Command,
    dir: &Path,
    input: Option<&[u8]>,
    action: &str,
) -> Result<zeroize::Zeroizing<String>> {
    let program = command.get_program().to_string_lossy().to_string();
    let mut child = command
        .current_dir(dir)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .into_alien_error()
        .context(signing_failed(&format!(
            "{action}: '{program}' could not start"
        )))?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin
            .write_all(input)
            .into_alien_error()
            .context(signing_failed(&format!("{action}: write to '{program}'")))?;
    }
    let output = child
        .wait_with_output()
        .into_alien_error()
        .context(signing_failed(&format!(
            "{action}: '{program}' did not finish"
        )))?;
    if !output.status.success() {
        return Err(AlienError::new(ErrorData::SigningFailed {
            message: format!(
                "{action}: '{program}' failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        }));
    }
    let mut stdout = zeroize::Zeroizing::new(output.stdout);
    match String::from_utf8(std::mem::take(&mut *stdout)) {
        Ok(text) => Ok(zeroize::Zeroizing::new(text)),
        Err(error) => {
            drop(zeroize::Zeroizing::new(error.into_bytes()));
            Err(AlienError::new(ErrorData::SigningFailed {
                message: format!("{action}: '{program}' printed text that isn't UTF-8"),
            }))
        }
    }
}

fn public_from_der(path: &Path) -> Result<PublicKey> {
    let der = std::fs::read(path)
        .into_alien_error()
        .context(file_failed(path, "read the public key"))?;
    PublicKey::parse(&format!("ecdsa-p256:{}", STANDARD.encode(der)))
        .context(signing_failed("read the public key"))
}

/// Write a file only its owner can read, refusing to replace one.
pub fn write_private(path: &Path, contents: &str) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path).into_alien_error().context(file_failed(
        path,
        "create the private file (it must not exist yet)",
    ))?;
    file.write_all(contents.as_bytes())
        .into_alien_error()
        .context(file_failed(path, "write the private file"))
}

fn restrict_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .into_alien_error()
            .context(file_failed(dir, "restrict the device key directory"))?;
    }
    Ok(())
}

fn file_failed(path: &Path, reason: &str) -> ErrorData {
    ErrorData::FileOperationFailed {
        operation: reason.to_string(),
        file_path: path.display().to_string(),
        reason: reason.to_string(),
    }
}

fn signing_failed(action: &str) -> ErrorData {
    ErrorData::SigningFailed {
        message: format!("Could not {action}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs against a real TPM: the machine's, or a simulator named by
    /// `TPM2TOOLS_TCTI` (for example `swtpm:port=2321`). Both key types: the
    /// 'TPM device key' CI job runs this test by its exact name.
    #[test]
    #[ignore = "needs a TPM or a TPM simulator and tpm2-tools"]
    fn a_tpm_key_signs_with_its_pin_and_refuses_a_wrong_one() {
        for algorithm in Algorithm::ALL {
            std::env::set_var(DEVICE_PIN_ENV, "4321");
            let dir = tempfile::tempdir().unwrap();
            let key = DeviceKey::create(Backend::Tpm, algorithm, dir.path()).unwrap();
            assert_eq!(key.public_key.algorithm(), algorithm);
            let opened = DeviceKey::open(Backend::Tpm, dir.path()).unwrap();
            assert_eq!(opened.public_key, key.public_key);
            let signatures = opened
                .sign_all(&[b"statement".to_vec(), b"another".to_vec()])
                .unwrap();
            key.public_key.verify(b"statement", &signatures[0]).unwrap();
            key.public_key.verify(b"another", &signatures[1]).unwrap();
            // P-256 signatures carry no type, as before; composite ones do.
            assert_eq!(
                signatures[0].starts_with("ecdsa-p256+mldsa65:"),
                algorithm == Algorithm::EcdsaP256MlDsa65
            );
            std::env::set_var(DEVICE_PIN_ENV, "0000");
            let error = key.sign(b"statement").expect_err("a wrong PIN is refused");
            assert!(
                error.message.contains("authorization"),
                "{algorithm}: {}",
                error.message
            );
            let mut files: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
                .collect();
            files.sort();
            // Only TPM-wrapped blobs and the public key: nothing that signs
            // without this TPM and the PIN.
            let expected: &[&str] = match algorithm {
                Algorithm::EcdsaP256 => &["key.der", "key.priv", "key.pub", "public.txt"],
                Algorithm::EcdsaP256MlDsa65 => &[
                    "key.der",
                    "key.priv",
                    "key.pub",
                    "public.txt",
                    "seed.priv",
                    "seed.pub",
                ],
            };
            assert_eq!(files, expected, "{algorithm}");
        }
    }

    #[test]
    fn a_software_key_of_each_type_signs_and_reopens() {
        for algorithm in Algorithm::ALL {
            let dir = tempfile::tempdir().unwrap();
            let key = DeviceKey::create(Backend::Software, algorithm, dir.path()).unwrap();
            assert_eq!(key.public_key.algorithm(), algorithm);
            let opened = DeviceKey::open(Backend::Software, dir.path()).unwrap();
            assert_eq!(opened.public_key, key.public_key);
            let signatures = opened
                .sign_all(&[b"statement".to_vec(), b"another".to_vec()])
                .unwrap();
            key.public_key.verify(b"statement", &signatures[0]).unwrap();
            key.public_key.verify(b"another", &signatures[1]).unwrap();
            let pem = std::fs::read_to_string(dir.path().join(software::KEY_FILE)).unwrap();
            let begin = format!("-----BEGIN {} KEY-----", "PRIVATE");
            let blocks = pem.matches(&begin).count();
            assert_eq!(
                blocks,
                if algorithm == Algorithm::EcdsaP256 {
                    1
                } else {
                    2
                }
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(dir.path().join(software::KEY_FILE))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }
    }

    /// Fake hardware tools, in one directory every test shares. They do what
    /// the real tool's step does with `openssl` and a key file standing in
    /// for the hardware key: this proves the CLI's seal and unseal logic
    /// (what it runs, what it passes, what it keeps on disk), not Apple's or
    /// Yubico's hardware, which `manual-proof.md` covers.
    fn fake_tools() -> &'static Path {
        use std::sync::OnceLock;
        static DIR: OnceLock<PathBuf> = OnceLock::new();
        DIR.get_or_init(|| {
            let dir = tempfile::tempdir().unwrap().keep();
            let write = |name: &str, script: &str| {
                let path = dir.join(name);
                std::fs::write(&path, script).unwrap();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
            };
            write("swift", FAKE_SWIFT);
            write("yubico-piv-tool", FAKE_YUBICO_PIV_TOOL);
            write("pkcs11-tool", FAKE_PKCS11_TOOL);
            // The fake helper is a Mac before macOS 26, also on a newer Mac.
            write("sw_vers", "#!/bin/sh\necho 15.6\n");
            std::env::set_var("ALIEN_DEVICE_KEY_TOOLS", &dir);
            dir
        })
    }

    /// A Mac before macOS 26: `swift helper.swift` makes a signing key and a
    /// key-agreement key (files here, the Secure Enclave there).
    const FAKE_SWIFT: &str = r#"#!/bin/sh
set -e
b64() { base64 | tr -d '\n'; }
# An older SDK cannot compile a script that names a macOS 26 type, so the
# scripts this Mac runs must never name one.
if grep -q MLDSA65 helper.swift; then echo "helper.swift names MLDSA65: an older SDK would not compile it" >&2; exit 10; fi
secret() {
  openssl pkeyutl -derive -inkey agree.blob -peerkey peer.der -peerform DER | b64
}
case "$(head -1 helper.swift)" in
*create-sealed*)
  openssl ecparam -name prime256v1 -genkey -noout -out key.blob 2>/dev/null
  openssl ecparam -name prime256v1 -genkey -noout -out agree.blob 2>/dev/null
  openssl ec -in key.blob -pubout -outform DER 2>/dev/null | b64; echo
  echo seed
  secret
  ;;
*sign-sealed*)
  secret; echo
  while read -r line || [ -n "$line" ]; do
    printf '%s' "$line" | base64 -d > message.tmp
    openssl dgst -sha256 -sign key.blob message.tmp | b64; echo
    rm -f message.tmp
  done
  ;;
*) echo "the fake Secure Enclave has no script for $(head -1 helper.swift)" >&2; exit 9 ;;
esac
"#;

    /// A YubiKey: slots 9c and 9d are key files next to the tool.
    const FAKE_YUBICO_PIV_TOOL: &str = r#"#!/bin/sh
set -e
state="$(dirname "$0")/yubikey"; mkdir -p "$state"
generate=0; sign=0; meta=0; status=0; slot=; out=; input=
while [ $# -gt 0 ]; do
  case "$1" in
    generate) generate=1 ;;
    get-metadata) meta=1 ;;
    status) status=1 ;;
    sign) sign=1 ;;
    -s) slot=$2; shift ;;
    -o) out=$2; shift ;;
    -i) input=$2; shift ;;
  esac
  shift
done
if [ $meta = 1 ]; then
  [ -f "$state/$slot.pem" ] || { echo "Failed fetching metadata" >&2; exit 1; }
  echo "Algorithm: ECCP256"
fi
if [ $status = 1 ]; then echo "PIV card"; fi
if [ $generate = 1 ]; then
  openssl ecparam -name prime256v1 -genkey -noout -out "$state/$slot.pem" 2>/dev/null
  openssl ec -in "$state/$slot.pem" -pubout -out "$out" 2>/dev/null
fi
if [ $sign = 1 ]; then
  read -r pin || true
  [ "$pin" = "$(cat "$state/pin")" ] || { echo "wrong PIN" >&2; exit 1; }
  openssl dgst -sha256 -sign "$state/9c.pem" -out "$out" "$input"
fi
"#;

    /// `pkcs11-tool --derive`: ECDH of slot 9d with the peer key. Like the
    /// real one it prints a banner on stdout, and it refuses a PIN that is
    /// not in its environment.
    const FAKE_PKCS11_TOOL: &str = r#"#!/bin/sh
set -e
state="$(dirname "$0")/yubikey"
pin=; input=; out=; id=
while [ $# -gt 0 ]; do
  case "$1" in
    --pin) pin=$2; shift ;;
    --input-file) input=$2; shift ;;
    --output-file) out=$2; shift ;;
    --id) id=$2; shift ;;
  esac
  shift
done
[ "$pin" = "env:ALIEN_YUBIKEY_PIV_PIN" ] || { echo "the PIN must come from the environment" >&2; exit 5; }
[ "$ALIEN_YUBIKEY_PIV_PIN" = "$(cat "$state/pin")" ] || { echo "CKR_PIN_INCORRECT" >&2; exit 1; }
[ "$id" = 03 ] || { echo "not the key-management slot" >&2; exit 6; }
echo "Using derive algorithm 0x00001050 ECDH1-DERIVE"
openssl pkeyutl -derive -inkey "$state/9d.pem" -peerkey "$input" -peerform DER -out "$out"
"#;

    fn file_names(dir: &Path) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        files.sort();
        files
    }

    /// With the fake Secure Enclave helper (a Mac before macOS 26): the seed
    /// is sealed by the agreement key, never stored, and the signatures
    /// verify. The real Secure Enclave is proved by hand (manual-proof.md).
    #[test]
    #[cfg(unix)]
    fn a_secure_enclave_key_before_macos_26_seals_its_seed_with_a_fake_helper() {
        fake_tools();
        let dir = tempfile::tempdir().unwrap();
        let key = DeviceKey::create(
            Backend::SecureEnclave,
            Algorithm::EcdsaP256MlDsa65,
            dir.path(),
        )
        .unwrap();
        assert_eq!(key.public_key.algorithm(), Algorithm::EcdsaP256MlDsa65);
        assert_eq!(
            secure_enclave::layout(dir.path()),
            secure_enclave::Layout::SealedSeed
        );
        // Blobs and the public key only: the seed is not on disk.
        assert_eq!(
            file_names(dir.path()),
            ["agree.blob", "key.blob", "peer.der", "public.txt"]
        );
        let opened = DeviceKey::open(Backend::SecureEnclave, dir.path()).unwrap();
        // The key is made once and signs later in a new process: the seed
        // unsealed then is the one whose public key was published.
        let signatures = opened
            .sign_all(&[b"statement".to_vec(), b"another".to_vec()])
            .unwrap();
        key.public_key.verify(b"statement", &signatures[0]).unwrap();
        key.public_key.verify(b"another", &signatures[1]).unwrap();
        assert!(signatures[0].starts_with("ecdsa-p256+mldsa65:"));
        assert!(key.public_key.verify(b"another", &signatures[0]).is_err());
        assert!(opened.halves().contains("sealed by a Secure Enclave key"));
        // A key-agreement key that is not this key's cannot unseal.
        std::fs::copy(dir.path().join("key.blob"), dir.path().join("agree.blob")).unwrap();
        assert!(opened.sign_all(&[b"statement".to_vec()]).is_err());
    }

    /// The Secure Enclave's own ML-DSA-65 key (macOS 26): what the helper
    /// prints is joined into signatures the verifier accepts. The Swift
    /// helper itself runs only on a Mac, by hand (manual-proof.md).
    #[test]
    fn composite_signatures_from_secure_enclave_helper_output_verify() {
        use alien_signing::hybrid::{self, MlDsaKey};
        use alien_signing::SecretKey;
        let p256 = SecretKey::generate_with(Algorithm::EcdsaP256).unwrap();
        let mldsa = MlDsaKey::from_seed(&[7u8; 32]);
        let p256_der = p256
            .public_key()
            .as_str()
            .strip_prefix("ecdsa-p256:")
            .unwrap()
            .to_string();
        let created = format!(
            "{p256_der}\nmldsa\n{}",
            STANDARD.encode(mldsa.public_key_bytes())
        );
        let public = secure_enclave::public_from_created(&created, b"peer").unwrap();
        assert_eq!(public.algorithm(), Algorithm::EcdsaP256MlDsa65);

        let messages = [b"statement".to_vec(), b"another".to_vec()];
        let output = messages
            .iter()
            .map(|message| {
                let representative = hybrid::message_representative(message);
                // The helper's two lines of output: P-256 over M' (the same
                // bytes a bare P-256 key signs) and ML-DSA-65 over M'.
                let ecdsa = p256.sign(&representative);
                let mldsa = mldsa.sign_representative(&representative).unwrap();
                format!("{ecdsa} {}", STANDARD.encode(mldsa))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let signatures = secure_enclave::join_hardware_signatures(&output, 2).unwrap();
        public.verify(b"statement", &signatures[0]).unwrap();
        public.verify(b"another", &signatures[1]).unwrap();
        assert!(public.verify(b"another", &signatures[0]).is_err());
        // A missing or extra line is refused, never signed short.
        assert!(secure_enclave::join_hardware_signatures(&output, 3).is_err());
        assert!(secure_enclave::public_from_created("one\ntwo", b"peer").is_err());
    }

    /// With the fake `yubico-piv-tool` and `pkcs11-tool`: the 9d key seals
    /// the seed, the PIN reaches the tool through the environment and a
    /// wrong PIN seals nothing. A real YubiKey is proved by hand.
    #[test]
    #[cfg(unix)]
    fn a_yubikey_key_seals_its_seed_with_slot_9d_with_fake_tools() {
        let tools = fake_tools();
        let state = tools.join("yubikey");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("pin"), "4321").unwrap();
        std::env::set_var(DEVICE_PIN_ENV, "4321");
        let dir = tempfile::tempdir().unwrap();
        let key =
            DeviceKey::create(Backend::Yubikey, Algorithm::EcdsaP256MlDsa65, dir.path()).unwrap();
        assert_eq!(key.public_key.algorithm(), Algorithm::EcdsaP256MlDsa65);
        // Public material only: no seed, secret or pipe is left behind.
        assert_eq!(
            file_names(dir.path()),
            ["key-management.pem", "peer.der", "public.pem", "public.txt"]
        );
        let opened = DeviceKey::open(Backend::Yubikey, dir.path()).unwrap();
        let signatures = opened
            .sign_all(&[b"statement".to_vec(), b"another".to_vec()])
            .unwrap();
        key.public_key.verify(b"statement", &signatures[0]).unwrap();
        key.public_key.verify(b"another", &signatures[1]).unwrap();
        assert!(signatures[0].starts_with("ecdsa-p256+mldsa65:"));
        assert!(opened.halves().contains("slot 9d"));
        assert_eq!(file_names(dir.path()).len(), 4, "signing leaves nothing");

        std::env::set_var(DEVICE_PIN_ENV, "0000");
        let error = opened
            .sign_all(&[b"statement".to_vec()])
            .expect_err("a wrong PIN unseals nothing");
        assert!(error.message.contains("PIN"), "{}", error.message);
        assert_eq!(file_names(dir.path()).len(), 4, "a refusal leaves nothing");

        // An occupied slot is refused and left untouched.
        let before = std::fs::read(state.join("9d.pem")).unwrap();
        let again = tempfile::tempdir().unwrap();
        let error = DeviceKey::create(Backend::Yubikey, Algorithm::EcdsaP256MlDsa65, again.path())
            .expect_err("an occupied slot is not replaced");
        assert!(error.message.contains("slot 9c"), "{}", error.message);
        assert_eq!(std::fs::read(state.join("9d.pem")).unwrap(), before);
        assert!(file_names(again.path()).is_empty());
        std::fs::remove_file(state.join("9c.pem")).unwrap();
        let error = DeviceKey::create(Backend::Yubikey, Algorithm::EcdsaP256MlDsa65, again.path())
            .expect_err("an occupied 9d slot is not replaced");
        assert!(error.message.contains("slot 9d"), "{}", error.message);
        assert_eq!(std::fs::read(state.join("9d.pem")).unwrap(), before);
        std::fs::remove_file(state.join("9d.pem")).unwrap();

        // A P-256 YubiKey key still works as before.
        std::env::set_var(DEVICE_PIN_ENV, "4321");
        let plain = tempfile::tempdir().unwrap();
        let p256 = DeviceKey::create(Backend::Yubikey, Algorithm::EcdsaP256, plain.path()).unwrap();
        let signature = p256.sign(b"statement").unwrap();
        p256.public_key.verify(b"statement", &signature).unwrap();
        std::env::remove_var(DEVICE_PIN_ENV);
    }

    /// The seed is HKDF-SHA256 of the 32-byte ECDH secret, with the label and
    /// the peer key as info; the HMAC under it is checked against RFC 5869's
    /// test case 3 (empty salt).
    #[test]
    fn the_ecdh_seed_is_hkdf_bound_to_the_label_and_the_peer_key() {
        let prk = hmac_sha256(&[0u8; 32], &[&[0x0b; 22]]);
        assert_eq!(
            hex::encode(prk),
            "19ef24a32c717b167f33a91d6f648bdf96596776afdb6377ac434c1c293ccb04"
        );
        assert_eq!(
            hex::encode(hmac_sha256(&prk, &[&[1u8]])),
            "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d"
        );
        // RFC 4231 test case 1, and a key longer than the block.
        assert_eq!(
            hex::encode(hmac_sha256(&[0x0b; 20], &[b"Hi There"])),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );

        let seed = seed_from_ecdh(&[9u8; 32], b"peer").unwrap();
        let extracted = hmac_sha256(&[0u8; 32], &[&[9u8; 32]]);
        let expected = hmac_sha256(&extracted, &[SEED_LABEL, b"peer", &[1u8]]);
        assert_eq!(*seed, expected);
        assert_ne!(*seed, *seed_from_ecdh(&[8u8; 32], b"peer").unwrap());
        // A swapped peer file gives another seed, so nothing signs.
        assert_ne!(*seed, *seed_from_ecdh(&[9u8; 32], b"other").unwrap());
        assert!(seed_from_ecdh(&[9u8; 31], b"peer").is_err());
    }

    #[test]
    fn every_backend_makes_both_key_types() {
        for backend in Backend::ALL {
            for algorithm in Algorithm::ALL {
                assert!(backend.supports(algorithm));
            }
        }
    }
}
