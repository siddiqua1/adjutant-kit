use std::collections::HashSet;

use rcgen::KeyIdMethod;
use tempfile::TempDir;
use tokio_rustls::rustls::RootCertStore;
use tokio_rustls::rustls::client::WebPkiServerVerifier;
use tokio_rustls::rustls::client::danger::ServerCertVerifier as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::ParsedExtension;

use super::*;
use crate::proxy::crypto_provider;

const NAME: CaName<'_> = CaName {
    common_name: "Sample App CA",
    organization: "Sample App",
};

/// Writes a CA that another program made. Its lines end as on Windows, and its key has another
/// kind of identifier than the keys of [`CertStore`].
fn write_foreign_ca(dir: &Path) {
    let mut params = CertificateParams::default();
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(DnType::CommonName, NAME.common_name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_identifier_method = KeyIdMethod::Sha384;
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    for (file, pem) in [
        (CERTIFICATE_FILE, certificate.pem()),
        (KEY_FILE, key.serialize_pem()),
    ] {
        let lines: Vec<_> = pem.lines().collect();
        fs::write(dir.join(file), lines.join("\r\n")).unwrap();
    }
}

fn contents(dir: &Path) -> [Option<Vec<u8>>; 2] {
    [CERTIFICATE_FILE, KEY_FILE].map(|file| fs::read(dir.join(file)).ok())
}

/// Checks a certificate the way a client that trusts only `store` does.
fn client_accepts(store: &CertStore, host: &str, certificate: &[u8]) -> bool {
    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(store.certificate_der()))
        .unwrap();
    let verifier = WebPkiServerVerifier::builder_with_provider(roots.into(), crypto_provider())
        .build()
        .unwrap();
    verifier
        .verify_server_cert(
            &CertificateDer::from(certificate),
            &[],
            &ServerName::try_from(host.to_owned()).unwrap(),
            &[],
            UnixTime::now(),
        )
        .is_ok()
}

/// Returns whether a certificate names the key of `store`. Windows looks for the issuer that way.
fn names_the_key_of(store: &CertStore, certificate: &X509Certificate<'_>) -> bool {
    let (_, ca) = x509_parser::parse_x509_certificate(store.certificate_der()).unwrap();
    let own = ca
        .iter_extensions()
        .find_map(|extension| match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => Some(id.0),
            _ => None,
        });
    let issuer =
        certificate
            .iter_extensions()
            .find_map(|extension| match extension.parsed_extension() {
                ParsedExtension::AuthorityKeyIdentifier(issuer) => issuer.key_identifier.as_ref(),
                _ => None,
            });
    own.is_some() && own == issuer.map(|id| id.0)
}

#[test]
fn a_ca_is_created_once_and_then_reused() {
    let dir = TempDir::new().unwrap();
    let certs = dir.path().join("certs");
    let created = CertStore::open_or_create(&certs, NAME).unwrap();
    let files = contents(&certs);

    let renamed = CaName {
        common_name: "Other CA",
        ..NAME
    };
    let reopened = CertStore::open_or_create(&certs, renamed).unwrap();
    assert_eq!(reopened.fingerprint(), created.fingerprint());
    assert_eq!(reopened.certificate_pem(), created.certificate_pem());
    assert_eq!(reopened.certificate_der(), created.certificate_der());
    assert_eq!(reopened.common_name, "Sample App CA");
    assert_eq!(contents(&certs), files);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |file| fs::metadata(certs.join(file)).unwrap().permissions().mode();
        assert_eq!(mode(KEY_FILE) & 0o777, 0o600);
        assert_eq!(mode("") & 0o777, 0o700);
    }

    let other = CertStore::open_or_create(&dir.path().join("other"), NAME).unwrap();
    assert_ne!(other.fingerprint(), created.fingerprint());
}

#[test]
fn clients_accept_issued_certificates_for_their_host_only() {
    let dir = TempDir::new().unwrap();
    let store = CertStore::open_or_create(dir.path(), NAME).unwrap();
    let key = KeyPair::generate().unwrap();
    let long_host = format!("{}.{}.example.test", "a".repeat(63), "b".repeat(63));
    let mut serials = HashSet::new();
    for host in ["api.example.test", "127.0.0.1", "::1", &long_host] {
        let certificate = store.issue(host, &key).unwrap();
        assert!(client_accepts(&store, host, &certificate), "{host}");
        assert!(!client_accepts(&store, "other.test", &certificate));
        let (_, parsed) = x509_parser::parse_x509_certificate(&certificate).unwrap();
        assert!(serials.insert(parsed.raw_serial().to_vec()));
        assert!(names_the_key_of(&store, &parsed));

        let start = parsed.validity().not_before.timestamp();
        let end = parsed.validity().not_after.timestamp();
        let day = 24 * 60 * 60;
        let now = i64::try_from(now_epoch_secs()).unwrap();
        assert!(now - start > 7 * day, "a clock that is behind");
        assert!(end - start < 398 * day, "the longest that clients accept");
    }

    let stranger = CertStore::open_or_create(&dir.path().join("other"), NAME).unwrap();
    let certificate = store.issue("api.example.test", &key).unwrap();
    assert!(!client_accepts(&stranger, "api.example.test", &certificate));
}

#[test]
fn a_ca_of_another_program_works() {
    let dir = TempDir::new().unwrap();
    write_foreign_ca(dir.path());
    let files = contents(dir.path());

    let store = CertStore::open_or_create(dir.path(), NAME).unwrap();
    let key = KeyPair::generate().unwrap();
    let certificate = store.issue("api.example.test", &key).unwrap();
    assert!(client_accepts(&store, "api.example.test", &certificate));
    let (_, parsed) = x509_parser::parse_x509_certificate(&certificate).unwrap();
    assert!(names_the_key_of(&store, &parsed));
    assert_eq!(contents(dir.path()), files);
}

#[test]
fn an_existing_ca_is_never_replaced() {
    let dir = TempDir::new().unwrap();
    let path = |file| dir.path().join(file);
    let open = || {
        let before = contents(dir.path());
        let error = CertStore::open_or_create(dir.path(), NAME).unwrap_err();
        assert_eq!(contents(dir.path()), before, "{error}");
        error
    };

    for file in [CERTIFICATE_FILE, KEY_FILE] {
        write_foreign_ca(dir.path());
        fs::remove_file(path(file)).unwrap();
        assert!(matches!(open(), CertError::Incomplete { missing } if missing == path(file)));

        for damage in ["", "no pem", "-----BEGIN CERTIFICATE-----\nAAAA"] {
            write_foreign_ca(dir.path());
            fs::write(path(file), damage).unwrap();
            let error = open();
            assert!(
                matches!(&error, CertError::Damaged { path: damaged, .. } if *damaged == path(file)),
                "{error}"
            );
        }
    }

    write_foreign_ca(dir.path());
    fs::write(path(KEY_FILE), KeyPair::generate().unwrap().serialize_pem()).unwrap();
    assert!(open().to_string().contains("does not belong"));

    // The certificate of a host can be mistaken for the CA.
    let key = KeyPair::generate().unwrap();
    let not_a_ca = CertificateParams::new(["example.test".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    fs::write(path(CERTIFICATE_FILE), not_a_ca.pem()).unwrap();
    fs::write(path(KEY_FILE), key.serialize_pem()).unwrap();
    assert!(open().to_string().contains("not the certificate of a"));
}

#[test]
fn names_that_system_tools_could_misread_are_refused() {
    let dir = TempDir::new().unwrap();
    let long = "x".repeat(65);
    for common_name in ["", "-f", "1", "0", "C0 FF EE", "a\nb", &long] {
        let name = CaName {
            common_name,
            ..NAME
        };
        assert!(
            matches!(
                CertStore::open_or_create(dir.path(), name),
                Err(CertError::InvalidName(refused)) if refused == common_name
            ),
            "{common_name}"
        );
    }
    assert_eq!(contents(dir.path()), [None, None]);
}

#[test]
fn fingerprints_look_like_those_of_other_tools() {
    let known = "BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:\
                 B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD";
    assert_eq!(hex(&digest::SHA256, b"abc", ":"), known);
}

#[test]
fn debug_output_hides_the_key() {
    let dir = TempDir::new().unwrap();
    write_foreign_ca(dir.path());
    let store = CertStore::open_or_create(dir.path(), NAME).unwrap();
    assert_eq!(
        format!("{store:?}"),
        format!(
            "CertStore {{ common_name: \"Sample App CA\", fingerprint: \"{}\", .. }}",
            store.fingerprint()
        )
    );
}
