//! The certificate authority (CA) that signs the certificates of decrypted hosts.
//!
//! Every installation creates its own CA. Whoever has its private key can read the traffic of
//! all devices that trust it. So the key belongs in the folder that
//! [`DataDirInfo::private_dir`](adjkit_core::DataDirInfo::private_dir) returns, and it must never
//! be shared between installations.

mod trust;

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::time::now_epoch_secs;
use adjkit_core::{write_bytes_atomic, write_private_bytes_atomic};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PublicKeyData as _, SerialNumber,
};
use ring::digest::{self, Algorithm};
use ring::rand::{SecureRandom as _, SystemRandom};

pub use trust::{CommandOutput, RunCommand, SystemCommands, TrustError, TrustOutcome};

/// File name of the certificate, in PEM format.
pub const CERTIFICATE_FILE: &str = "ca.crt";
/// File name of the private key, in PEM format.
pub const KEY_FILE: &str = "ca.key";
/// Content type of the certificate. Devices offer to install it when they see this.
pub const CERTIFICATE_CONTENT_TYPE: &str = "application/x-x509-ca-cert";

/// Longest common name that X.509 allows.
const MAX_NAME_LEN: usize = 64;

/// How long the certificate of a host is valid.
///
/// Together with [`LEAF_BACKDATED`] this stays below 398 days, the longest that clients accept.
const LEAF_VALIDITY: Duration = Duration::from_hours(365 * 24);
/// Host certificates start this long ago, because the clocks of emulators are often behind.
const LEAF_BACKDATED: Duration = Duration::from_hours(30 * 24);

/// Why the certificate authority cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum CertError {
    /// A file could not be read or written.
    #[error("cannot access `{}`: {source}", path.display())]
    Io {
        /// Path of the file.
        path: PathBuf,
        /// What went wrong.
        source: io::Error,
    },
    /// Only one of the two files exists.
    ///
    /// The kit does not replace the other one, because devices may already trust this CA.
    /// Restore the missing file, or delete both to start over.
    #[error("`{}` is missing, but the other certificate authority file exists", missing.display())]
    Incomplete {
        /// The file that does not exist.
        missing: PathBuf,
    },
    /// A file exists but cannot be used. Restore it, or delete both files to start over.
    #[error("`{}` is damaged: {reason}", path.display())]
    Damaged {
        /// Path of the file.
        path: PathBuf,
        /// What is wrong with it.
        reason: &'static str,
    },
    /// The name cannot be used for a CA.
    #[error("`{0}` cannot be used as the name of a certificate authority")]
    InvalidName(String),
    /// A certificate or key could not be created.
    #[error("cannot create a certificate: {0}")]
    Create(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// The name of a new CA, as people see it in the certificate settings of their system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaName<'a> {
    /// Name of the CA, for example `Sample App CA`.
    ///
    /// It has to start with a letter, and no other application may use it, because
    /// [`CertStore::ensure_trusted`] removes older certificates with the same name.
    pub common_name: &'a str,
    /// Name of the application or its publisher.
    pub organization: &'a str,
}

/// The CA of this installation.
#[derive(Clone)]
pub struct CertStore {
    certificate_path: PathBuf,
    pem: String,
    der: Vec<u8>,
    common_name: String,
    issuer: Arc<Issuer<'static, KeyPair>>,
}

impl CertStore {
    /// Loads the CA in `dir`, or creates one when both of its files are missing.
    ///
    /// An existing CA is never replaced. Its name also stays, whatever `name` says.
    pub fn open_or_create(dir: &Path, name: CaName<'_>) -> Result<Self, CertError> {
        let certificate_path = dir.join(CERTIFICATE_FILE);
        let key_path = dir.join(KEY_FILE);
        let mut files = (read(&certificate_path)?, read(&key_path)?);
        if files == (None, None) {
            create(&certificate_path, &key_path, name)?;
            files = (read(&certificate_path)?, read(&key_path)?);
        }
        match files {
            (Some(certificate), Some(key)) => {
                Self::load(certificate_path, &certificate, &key_path, &key)
            }
            (None, _) => Err(CertError::Incomplete {
                missing: certificate_path,
            }),
            (_, None) => Err(CertError::Incomplete { missing: key_path }),
        }
    }

    fn load(
        certificate_path: PathBuf,
        certificate: &[u8],
        key_path: &Path,
        key: &[u8],
    ) -> Result<Self, CertError> {
        let damaged = |path: &Path, reason| CertError::Damaged {
            path: path.to_owned(),
            reason,
        };
        let damaged_certificate = |reason| damaged(&certificate_path, reason);

        let pem = str::from_utf8(certificate).map_err(|_| damaged_certificate("not a PEM file"))?;
        let (_, block) = x509_parser::pem::parse_x509_pem(certificate)
            .map_err(|_| damaged_certificate("not a PEM file"))?;
        let parsed = block
            .parse_x509()
            .map_err(|_| damaged_certificate("not a certificate"))?;
        if !parsed.is_ca() {
            return Err(damaged_certificate(
                "not the certificate of a certificate authority",
            ));
        }
        let common_name = parsed
            .subject()
            .iter_common_name()
            .find_map(|name| name.as_str().ok())
            .ok_or_else(|| damaged_certificate("the certificate has no name"))?
            .to_owned();

        let key = str::from_utf8(key)
            .ok()
            .and_then(|pem| KeyPair::from_pem(pem).ok())
            .ok_or_else(|| damaged(key_path, "not a private key in PKCS#8 format"))?;
        if parsed.public_key().raw != key.subject_public_key_info() {
            return Err(damaged(
                key_path,
                "the key does not belong to the certificate",
            ));
        }
        // On Windows, the folder decides who can read the key.
        #[cfg(unix)]
        restrict_to_owner(key_path).map_err(|source| io_error(key_path, source))?;

        let issuer = Issuer::from_ca_cert_der(&block.contents.as_slice().into(), key)
            .map_err(|_| damaged_certificate("the certificate has unknown contents"))?;
        Ok(Self {
            pem: pem.to_owned(),
            der: block.contents.clone(),
            common_name,
            issuer: Arc::new(issuer),
            certificate_path,
        })
    }

    /// Returns the path of the certificate file. The private key is not in it.
    #[must_use]
    pub fn certificate_path(&self) -> &Path {
        &self.certificate_path
    }

    /// Returns the certificate as PEM text.
    #[must_use]
    pub fn certificate_pem(&self) -> &str {
        &self.pem
    }

    /// Returns the certificate as DER bytes.
    #[must_use]
    pub fn certificate_der(&self) -> &[u8] {
        &self.der
    }

    /// Returns the SHA-256 fingerprint in the form `AB:CD:…`, which systems show to their users.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        hex(&digest::SHA256, &self.der, ":")
    }

    /// Issues a certificate for one host name or IP address.
    pub(crate) fn issue(&self, host: &str, key: &KeyPair) -> Result<Vec<u8>, CertError> {
        let mut params = CertificateParams::new([host.to_owned()]).map_err(create_error)?;
        params.distinguished_name = rcgen::DistinguishedName::new();
        // Clients look at the alternative name only, so a shortened name does no harm here.
        let common_name = host.get(..MAX_NAME_LEN).unwrap_or(host);
        params
            .distinguished_name
            .push(DnType::CommonName, common_name);
        // The default number depends on the key alone. All hosts share one key, and some clients
        // refuse two certificates with the same number.
        params.serial_number = Some(random_serial()?);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        // Tells apart two CAs with the same name, for example from before a reinstallation.
        params.use_authority_key_identifier_extension = true;
        let now = rcgen::date_time_ymd(1970, 1, 1) + Duration::from_secs(now_epoch_secs());
        params.not_before = now - LEAF_BACKDATED;
        params.not_after = now + LEAF_VALIDITY;
        let certificate = params.signed_by(key, &self.issuer).map_err(create_error)?;
        Ok(certificate.der().to_vec())
    }
}

impl fmt::Debug for CertStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CertStore")
            .field("common_name", &self.common_name)
            .field("fingerprint", &self.fingerprint())
            .finish_non_exhaustive()
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, CertError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(io_error(path, source)),
    }
}

fn create(certificate_path: &Path, key_path: &Path, name: CaName<'_>) -> Result<(), CertError> {
    if !is_printable(name.organization) {
        return Err(CertError::InvalidName(name.organization.to_owned()));
    }
    if !is_printable(name.common_name) || looks_like_an_argument(name.common_name) {
        return Err(CertError::InvalidName(name.common_name.to_owned()));
    }
    let mut params = CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, name.common_name);
    params
        .distinguished_name
        .push(DnType::OrganizationName, name.organization);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    // The default validity, from 1975 to 4096, is intended: people should have to install the CA
    // only once, and a device with a wrong clock should accept it too.
    let key = KeyPair::generate().map_err(create_error)?;
    let certificate = params.self_signed(&key).map_err(create_error)?;

    // The key comes first. A certificate that somebody could already install without its key
    // would be worse than a key without its certificate.
    write_private_bytes_atomic(key_path, key.serialize_pem().as_bytes())
        .map_err(|source| io_error(key_path, source))?;
    write_bytes_atomic(certificate_path, certificate.pem().as_bytes())
        .map_err(|source| io_error(certificate_path, source))
}

fn is_printable(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.chars().count()) && !name.chars().any(char::is_control)
}

/// The system's certificate tool gets the common name as an argument. It could take a name that
/// starts with a dash for an option, and digits for a position in the list of certificates.
fn looks_like_an_argument(name: &str) -> bool {
    !name.starts_with(|first: char| first.is_alphabetic())
        || name
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == ' ')
}

fn random_serial() -> Result<SerialNumber, CertError> {
    let mut serial = [0; 16];
    SystemRandom::new()
        .fill(&mut serial)
        .map_err(|_| CertError::Create("the system has no random numbers".into()))?;
    // Positive and never zero, as the standard demands.
    serial[0] = serial[0] & 0x7f | 0x40;
    Ok(SerialNumber::from_slice(&serial))
}

fn hex(algorithm: &'static Algorithm, data: &[u8], separator: &str) -> String {
    let digest = digest::digest(algorithm, data);
    let bytes: Vec<_> = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect();
    bytes.join(separator)
}

/// Protects a key that some other program wrote with the default permissions.
#[cfg(unix)]
fn restrict_to_owner(key_path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;

    let mut permissions = fs::metadata(key_path)?.permissions();
    let for_others = permissions.mode() & 0o077;
    if for_others == 0 {
        return Ok(());
    }
    permissions.set_mode(0o600);
    fs::set_permissions(key_path, permissions)
}

fn io_error(path: &Path, source: io::Error) -> CertError {
    CertError::Io {
        path: path.to_owned(),
        source,
    }
}

fn create_error(error: rcgen::Error) -> CertError {
    CertError::Create(error.into())
}

#[cfg(test)]
mod tests;
