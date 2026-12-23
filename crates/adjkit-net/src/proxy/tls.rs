use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};

use adjkit_core::time::now_epoch_secs;
use rcgen::KeyPair;
use tokio_rustls::rustls::client::ClientConfig;
use tokio_rustls::rustls::crypto::{CryptoProvider, ring};
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{RootCertStore, ServerConfig};

use crate::cert::CertStore;

type BoxError = Box<dyn Error + Send + Sync>;

/// Creating a certificate takes well under a millisecond, so this only has to cover the hosts
/// that are in use.
const MAX_CACHED_HOSTS: usize = 256;

const SECONDS_PER_MONTH: u64 = 30 * 24 * 60 * 60;

/// Always passed on explicitly. The default of the process belongs to the application, and
/// asking for it panics when several providers are compiled in.
#[expect(
    deprecated,
    reason = "only because it lacks post-quantum algorithms; the other provider needs a C \
              compiler for every target, and the rest of the workspace uses this one"
)]
pub(crate) fn crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

/// Trusts the public CAs and those in `extra_roots`.
pub(super) fn client_config(extra_roots: &[Vec<u8>]) -> Result<ClientConfig, BoxError> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for root in extra_roots {
        roots.add(CertificateDer::from(root.as_slice()))?;
    }
    Ok(ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

/// Issues certificates for decrypted hosts and remembers them.
pub(super) struct HostCertificates {
    ca: CertStore,
    /// One key for all hosts, only for this process.
    key: KeyPair,
    provider: Arc<CryptoProvider>,
    /// By month and host. Starting over every month replaces certificates long before they end,
    /// and also those that were made while the clock of the computer was wrong.
    cache: Mutex<HashMap<(u64, String), Arc<ServerConfig>>>,
}

impl HostCertificates {
    pub(super) fn new(ca: CertStore) -> Result<Self, BoxError> {
        Ok(Self {
            ca,
            key: KeyPair::generate()?,
            provider: crypto_provider(),
            cache: Mutex::default(),
        })
    }

    /// Returns what is needed to answer clients in the name of `host`.
    pub(super) fn for_host(&self, host: &str) -> Result<Arc<ServerConfig>, BoxError> {
        let month = now_epoch_secs() / SECONDS_PER_MONTH;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(config) = cache.get(&(month, host.to_owned())) {
            return Ok(Arc::clone(config));
        }
        let config = Arc::new(self.create(host)?);
        if cache.len() >= MAX_CACHED_HOSTS {
            cache.clear();
        }
        cache.insert((month, host.to_owned()), Arc::clone(&config));
        Ok(config)
    }

    fn create(&self, host: &str) -> Result<ServerConfig, BoxError> {
        let certificate = CertificateDer::from(self.ca.issue(host, &self.key)?);
        let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(self.key.serialize_der()));
        let mut config = ServerConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![certificate], key)?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;
    use crate::cert::CaName;

    #[test]
    fn the_cache_does_not_grow_without_limit() {
        let dir = TempDir::new().unwrap();
        let name = CaName {
            common_name: "Sample App CA",
            organization: "Sample App",
        };
        let ca = CertStore::open_or_create(dir.path(), name).unwrap();
        let certificates = HostCertificates::new(ca).unwrap();
        for number in 0..=MAX_CACHED_HOSTS {
            let host = format!("host-{number}.example.test");
            let config = certificates.for_host(&host).unwrap();
            let again = certificates.for_host(&host).unwrap();
            assert!(Arc::ptr_eq(&config, &again));
        }
        assert!(certificates.cache.lock().unwrap().len() <= MAX_CACHED_HOSTS);
    }
}
