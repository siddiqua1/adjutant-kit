//! CA certificates in the form that Android's system store expects.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use md5::{Digest as _, Md5};

const PEM_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
const PEM_END: &str = "-----END CERTIFICATE-----";
const PEM_LINE: usize = 64;

const SEQUENCE: u8 = 0x30;
/// Tag of the optional version number in front of the other certificate fields.
const VERSION: u8 = 0xa0;

/// Why a CA certificate could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CertificateError {
    /// The PEM text has no certificate in it.
    #[error("the PEM text contains no certificate")]
    Missing,
    /// The data is not a complete X.509 certificate.
    #[error("the certificate is damaged")]
    Damaged,
}

/// The CA certificate that apps on the device have to trust.
///
/// Only the certificate is kept. Anything else in a PEM file, such as a private key, never
/// reaches a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaCertificate {
    pem: String,
    subject_hash: String,
}

impl CaCertificate {
    /// Reads the first certificate from PEM text.
    pub fn from_pem(pem: &[u8]) -> Result<Self, CertificateError> {
        let pem = String::from_utf8_lossy(pem);
        let (_, body) = pem.split_once(PEM_BEGIN).ok_or(CertificateError::Missing)?;
        let (body, _) = body.split_once(PEM_END).ok_or(CertificateError::Damaged)?;
        let body: String = body.split_whitespace().collect();
        let der = STANDARD
            .decode(body)
            .map_err(|_| CertificateError::Damaged)?;
        Self::from_der(&der)
    }

    /// Reads a certificate from DER bytes.
    pub fn from_der(der: &[u8]) -> Result<Self, CertificateError> {
        let subject = subject(der).ok_or(CertificateError::Damaged)?;
        let digest = Md5::digest(subject);
        let hash = u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]]);

        let encoded = STANDARD.encode(der);
        let mut pem = format!("{PEM_BEGIN}\n");
        let mut rest = encoded.as_str();
        while !rest.is_empty() {
            let (line, tail) = rest.split_at(rest.len().min(PEM_LINE));
            pem.push_str(line);
            pem.push('\n');
            rest = tail;
        }
        pem.push_str(PEM_END);
        pem.push('\n');
        Ok(Self {
            pem,
            subject_hash: format!("{hash:08x}"),
        })
    }

    /// Returns the certificate as PEM text.
    pub(crate) fn pem(&self) -> &str {
        &self.pem
    }

    /// Returns the file name in Android's store. Certificates with the same subject have the
    /// same hash and are numbered.
    pub(crate) fn file_name(&self, number: u32) -> String {
        format!("{}.{number}", self.subject_hash)
    }

    /// Returns true for names that [`Self::file_name`] could have made.
    pub(crate) fn is_file_name(name: &str) -> bool {
        name.split_once('.').is_some_and(|(hash, number)| {
            hash.len() == 8
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                && !number.is_empty()
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
    }

    /// Returns true if Android reads exactly this certificate from the text of a file. It ignores
    /// everything after the first certificate.
    pub(crate) fn is_in(&self, file: &str) -> bool {
        Self::from_pem(file.as_bytes()).is_ok_and(|other| other == *self)
    }

    /// Returns true if a file has nothing in it but [`Self::pem`].
    pub(crate) fn is_all_of(&self, file: &str) -> bool {
        // Some devices end lines in a different way when they print a file.
        file.lines()
            .map(str::trim_end)
            .eq(self.pem.lines().map(str::trim_end))
    }
}

/// One element of DER data.
struct Element<'a> {
    tag: u8,
    whole: &'a [u8],
    content: &'a [u8],
    rest: &'a [u8],
}

impl<'a> Element<'a> {
    fn read(input: &'a [u8]) -> Option<Self> {
        let (&tag, after_tag) = input.split_first()?;
        let (&first, after_length) = after_tag.split_first()?;
        let (length, content) = if first < 0x80 {
            (usize::from(first), after_length)
        } else {
            let (length, content) = after_length.split_at_checked(usize::from(first & 0x7f))?;
            if length.is_empty() || length.len() > 4 {
                return None;
            }
            let length = length
                .iter()
                .fold(0_u64, |length, byte| (length << 8) | u64::from(*byte));
            (usize::try_from(length).ok()?, content)
        };
        let (content, rest) = content.split_at_checked(length)?;
        Some(Self {
            tag,
            whole: &input[..input.len() - rest.len()],
            content,
            rest,
        })
    }

    fn read_sequence(input: &'a [u8]) -> Option<Self> {
        Self::read(input).filter(|element| element.tag == SEQUENCE)
    }
}

/// Returns the encoded subject of a certificate, or `None` if the data is damaged.
fn subject(der: &[u8]) -> Option<&[u8]> {
    let certificate = Element::read_sequence(der).filter(|element| element.rest.is_empty())?;
    let fields = Element::read_sequence(certificate.content)?.content;
    let version = Element::read(fields)?;
    let mut rest = if version.tag == VERSION {
        version.rest
    } else {
        fields
    };
    // Serial number, signature algorithm, issuer, and validity come first.
    for _ in 0..4 {
        rest = Element::read(rest)?.rest;
    }
    Element::read_sequence(rest).map(|subject| subject.whole)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Made for these tests; its key was thrown away.
    pub(crate) const SAMPLE_CA: &str = "\
-----BEGIN CERTIFICATE-----
MIIBtjCCAV2gAwIBAgIUJBz1yOLFeOaZFg3rrsX6qSMlSIswCgYIKoZIzj0EAwIw
MDEVMBMGA1UECgwMZXhhbXBsZS50ZXN0MRcwFQYDVQQDDA5TYW1wbGUgUm9vdCBD
QTAgFw0yNjEyMjMwODE5MTZaGA8yMTI2MTEyOTA4MTkxNlowMDEVMBMGA1UECgwM
ZXhhbXBsZS50ZXN0MRcwFQYDVQQDDA5TYW1wbGUgUm9vdCBDQTBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABF/vx37j1/QDK8dGjkqBMAxyuS0SV5yfVsd5IUAEa/t/
I3//LP7Y5/vnvw7SHZbrzddPAY5YvMGSkNTltVxiWFGjUzBRMB0GA1UdDgQWBBSx
o78vDfEL7I7ftT8OBAvrpvbgLjAfBgNVHSMEGDAWgBSxo78vDfEL7I7ftT8OBAvr
pvbgLjAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0cAMEQCIAGUywLXnZeZ
BQs9ZgCfX6E4yUXqvITqdJacZavWrgRqAiBr2OxIJGHTFVR6iyp+B8L0TlYhS9Z5
0fInRlSYTxqAPg==
-----END CERTIFICATE-----
";
    /// Same subject as [`SAMPLE_CA`], but another key.
    pub(crate) const RENEWED_CA: &str = "\
-----BEGIN CERTIFICATE-----
MIIBtzCCAV2gAwIBAgIUGb9zC4dAs03h4zEw6gbEW3Jf+EgwCgYIKoZIzj0EAwIw
MDEVMBMGA1UECgwMZXhhbXBsZS50ZXN0MRcwFQYDVQQDDA5TYW1wbGUgUm9vdCBD
QTAgFw0yNjEyMjMwODE5MTdaGA8yMTI2MTEyOTA4MTkxN1owMDEVMBMGA1UECgwM
ZXhhbXBsZS50ZXN0MRcwFQYDVQQDDA5TYW1wbGUgUm9vdCBDQTBZMBMGByqGSM49
AgEGCCqGSM49AwEHA0IABFE98TCF3FpyfY4Qb+rkIuujSzBFgf28UZDpZbY0ZSXx
dbt84MzKYg9qZrdJK5Z6Bo8LVJAyQrLEHYgSmmQ0bpGjUzBRMB0GA1UdDgQWBBQ4
LTiSQX2V/n49XHiWAgbAlU0TTTAfBgNVHSMEGDAWgBQ4LTiSQX2V/n49XHiWAgbA
lU0TTTAPBgNVHRMBAf8EBTADAQH/MAoGCCqGSM49BAMCA0gAMEUCICLEU9vQ0QuN
nlCwrD0oHRKyF7opIkEqUbjY/HkZf7HIAiEAzHmXXA5JDxZIF7RC2SdkdILeWpjQ
AW5zr3wnwIc3w9g=
-----END CERTIFICATE-----
";

    fn der() -> Vec<u8> {
        let body: String = SAMPLE_CA
            .lines()
            .filter(|line| !line.starts_with('-'))
            .collect();
        STANDARD.decode(body).expect("sample is base64")
    }

    #[test]
    fn file_name_is_the_one_android_looks_for() {
        // Printed by `openssl x509 -noout -subject_hash_old`.
        let sample = CaCertificate::from_pem(SAMPLE_CA.as_bytes()).expect("sample");
        assert_eq!(sample.file_name(0), "392ec51b.0");
        let renewed = CaCertificate::from_pem(RENEWED_CA.as_bytes()).expect("renewed");
        assert_eq!(renewed.file_name(1), "392ec51b.1");
        assert_ne!(sample, renewed);
    }

    #[test]
    fn only_the_certificate_is_kept() {
        let file = format!("notes\n-----BEGIN KEY-----\nAAAA\n-----END KEY-----\n{SAMPLE_CA}more");
        let windows_file = file.replace('\n', "\r\n");
        for file in [file, windows_file] {
            let certificate = CaCertificate::from_pem(file.as_bytes()).expect("certificate");
            assert_eq!(certificate.pem(), SAMPLE_CA);
            assert!(certificate.is_in(&file));
        }
        assert_eq!(
            CaCertificate::from_der(&der()).expect("der").pem(),
            SAMPLE_CA
        );
    }

    #[test]
    fn other_certificates_are_not_mistaken_for_this_one() {
        let sample = CaCertificate::from_pem(SAMPLE_CA.as_bytes()).expect("sample");
        assert!(!sample.is_in(RENEWED_CA));
        assert!(!sample.is_in(""));
    }

    #[test]
    fn damaged_data_is_refused() {
        let missing = CaCertificate::from_pem(b"no certificate here");
        assert_eq!(missing, Err(CertificateError::Missing));
        let cut = SAMPLE_CA.split_at(300).0;
        assert_eq!(
            CaCertificate::from_pem(cut.as_bytes()),
            Err(CertificateError::Damaged)
        );

        let der = der();
        for length in 0..der.len() {
            assert_eq!(
                CaCertificate::from_der(&der[..length]),
                Err(CertificateError::Damaged)
            );
        }
        let mut long = der.clone();
        long.push(0);
        assert_eq!(
            CaCertificate::from_der(&long),
            Err(CertificateError::Damaged)
        );
        let huge_length = [0x30, 0x84, 0xff, 0xff, 0xff, 0xff, 0x00];
        assert_eq!(
            CaCertificate::from_der(&huge_length),
            Err(CertificateError::Damaged)
        );
    }
}
