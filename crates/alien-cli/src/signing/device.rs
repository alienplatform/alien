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
//! same PIN, so the seed is in memory only while the CLI signs. The Secure
//! Enclave and YubiKey backends make only P-256 keys for now.
//!
//! The hardware backends drive the platform's own tools (`swift` with
//! CryptoKit, `tpm2-tools`, `yubico-piv-tool`), so the CLI links no hardware
//! libraries and builds the same everywhere.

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
            Algorithm::EcdsaP256MlDsa65 => matches!(self, Backend::Tpm | Backend::Software),
        }
    }

    /// The key type a new key on this backend gets when none is asked for.
    /// Software keys are P-256 + ML-DSA-65. Secure Enclave and YubiKey keys
    /// are P-256: that hardware can't hold an ML-DSA key. A TPM key stays
    /// P-256 too until its ML-DSA-65 half has been used on more machines;
    /// `--algorithm ecdsa-p256+mldsa65` asks for it.
    pub fn default_algorithm(self) -> Algorithm {
        match self {
            Backend::Software => Algorithm::EcdsaP256MlDsa65,
            Backend::SecureEnclave | Backend::Tpm | Backend::Yubikey => Algorithm::EcdsaP256,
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
            Backend::Yubikey => yubikey::create(dir)?,
            Backend::SecureEnclave => secure_enclave::create(dir)?,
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
            Backend::Yubikey => messages
                .iter()
                .map(|message| yubikey::sign(&self.dir, message))
                .collect::<Result<Vec<_>>>()?,
            Backend::SecureEnclave => secure_enclave::sign_all(&self.dir, messages)?,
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
    /// What the TPM's HMAC key signs to give the ML-DSA-65 seed.
    const SEED_LABEL: &[u8] = b"alien device key mldsa65 seed v1";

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
        PublicKey::hybrid_from_halves(&mldsa.public_key_bytes(), &p256_point(&p256)?)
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

    /// The uncompressed P-256 point of a P-256 key: the last 65 bytes of its
    /// DER SubjectPublicKeyInfo.
    fn p256_point(key: &PublicKey) -> Result<Vec<u8>> {
        let der = key
            .as_str()
            .strip_prefix(alien_signing::PUBLIC_KEY_PREFIX)
            .and_then(|text| STANDARD.decode(text).ok())
            .filter(|der| der.len() == 91 && der[26] == 0x04)
            .ok_or_else(|| {
                AlienError::new(ErrorData::SigningFailed {
                    message: "The TPM key is not an uncompressed P-256 key".to_string(),
                })
            })?;
        Ok(der[26..].to_vec())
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

    use super::*;

    pub(super) fn create(dir: &Path) -> Result<PublicKey> {
        run(
            Command::new("yubico-piv-tool").args([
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
        PublicKey::parse(&format!("ecdsa-p256:{der}"))
            .context(signing_failed("read the YubiKey public key"))
    }

    pub(super) fn sign(dir: &Path, message: &[u8]) -> Result<String> {
        let pin = super::pin("YubiKey PIV PIN")?;
        std::fs::write(dir.join("message.bin"), message)
            .into_alien_error()
            .context(file_failed(dir, "write the message to sign"))?;
        let result = run(
            Command::new("yubico-piv-tool").args([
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
        Ok(STANDARD.encode(signature?))
    }
}

mod secure_enclave {
    //! A CryptoKit Secure Enclave key that requires user presence (Touch ID
    //! or the login password) for every signature. CryptoKit returns the key
    //! as an opaque blob that only this Mac's Secure Enclave can use, so no
    //! keychain entitlement is needed.

    use super::*;

    const CREATE: &str = r#"
import CryptoKit
import Foundation
var error: Unmanaged<CFError>?
guard let access = SecAccessControlCreateWithFlags(nil, kSecAttrAccessibleWhenUnlockedThisDeviceOnly, [.privateKeyUsage, .userPresence], &error) else { exit(2) }
let key = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access)
try key.dataRepresentation.write(to: URL(fileURLWithPath: "key.blob"))
FileHandle.standardOutput.write(key.publicKey.derRepresentation.base64EncodedData())
"#;

    // One authentication context for every message, so Touch ID asks once
    // for all the statements of one release.
    const SIGN: &str = r#"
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

    pub(super) fn create(dir: &Path) -> Result<PublicKey> {
        let output = swift(dir, CREATE, &[], "create the Secure Enclave key")?;
        PublicKey::parse(&format!("ecdsa-p256:{}", output.trim()))
            .context(signing_failed("read the Secure Enclave public key"))
    }

    pub(super) fn sign_all(dir: &Path, messages: &[Vec<u8>]) -> Result<Vec<String>> {
        let input = messages
            .iter()
            .map(|message| STANDARD.encode(message))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(swift(
            dir,
            SIGN,
            input.as_bytes(),
            "sign with the Secure Enclave key",
        )?
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect())
    }

    fn swift(dir: &Path, script: &str, input: &[u8], action: &str) -> Result<String> {
        let path = dir.join("helper.swift");
        std::fs::write(&path, script)
            .into_alien_error()
            .context(file_failed(dir, "write the Secure Enclave helper"))?;
        let output = output(
            Command::new("swift").arg("helper.swift"),
            dir,
            Some(input),
            action,
        );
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
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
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

    /// The Secure Enclave and YubiKey backends make P-256 keys only for now.
    /// Asking them for the composite is refused before any hardware or file
    /// is touched, and never falls back to a P-256 key.
    #[test]
    fn hardware_without_the_composite_refuses_it_and_makes_nothing() {
        for backend in [Backend::SecureEnclave, Backend::Yubikey] {
            assert!(!backend.supports(Algorithm::EcdsaP256MlDsa65));
            let parent = tempfile::tempdir().unwrap();
            let dir = parent.path().join("device");
            let error = DeviceKey::create(backend, Algorithm::EcdsaP256MlDsa65, &dir)
                .expect_err("the composite is not supported there yet");
            let expected = format!(
                "P-256 + ML-DSA-65 keys are not supported on this device yet ({}); use --algorithm ecdsa-p256",
                backend.hardware()
            );
            assert!(error.message.ends_with(&expected), "{}", error.message);
            assert!(!dir.exists(), "{}: nothing is created", backend.as_str());
        }
        assert!(Backend::Tpm.supports(Algorithm::EcdsaP256MlDsa65));
        assert!(Backend::Software.supports(Algorithm::EcdsaP256MlDsa65));
    }

    /// Without `--algorithm`, hardware keys are P-256 (Secure Enclave and
    /// YubiKey can't hold ML-DSA; a TPM key stays P-256 for now) and software
    /// keys are the composite. Every default is one the backend can make.
    #[test]
    fn hardware_keys_default_to_p256_and_software_keys_to_the_composite() {
        for backend in [Backend::SecureEnclave, Backend::Yubikey, Backend::Tpm] {
            assert_eq!(
                backend.default_algorithm(),
                Algorithm::EcdsaP256,
                "{}",
                backend.as_str()
            );
        }
        assert_eq!(
            Backend::Software.default_algorithm(),
            Algorithm::EcdsaP256MlDsa65
        );
        for backend in Backend::ALL.into_iter().chain([Backend::Software]) {
            assert!(backend.supports(backend.default_algorithm()));
        }
    }
}
