//! A proxy that captures the traffic of registered hosts.
//!
//! What happens to a request depends on where it goes:
//!
//! - **Hosts in the [`PacHostRegistry`]** are decrypted, forwarded, and published on the
//!   [`CaptureBus`]. The client has to trust the CA in the [`CertStore`].
//! - **All other hosts** are passed on. Encrypted connections stay encrypted from end to end.
//! - **This computer** is out of reach. An app on a connected device could otherwise use services
//!   that trust every program on this computer, see [`ProxyOptions::with_local_servers`].
//! - **The proxy itself** offers [`HEALTH_PATH`], [`PAC_PATH`], and [`CERTIFICATE_PATH`], for
//!   example at `http://127.0.0.1:8080/health`. Clients that already use the proxy also find
//!   them at [`PROXY_HOST`].
//!
//! Bodies are copied while they pass through, so capturing does not delay them. WebSocket and
//! other upgraded connections work, but only the request that starts them is captured.

mod body;
mod connection;
mod forward;
mod local;
mod tasks;
mod tls;
mod upstream;

use std::error::Error;
use std::fmt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::SourceIdentity;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::capture::{CaptureBus, CaptureSource};
use crate::cert::CertStore;
use crate::pac::PacHostRegistry;
use connection::Connection;
use tasks::Tasks;
use tls::HostCertificates;
use upstream::Upstream;

pub use local::{CERTIFICATE_PATH, HEALTH_PATH, PAC_PATH, PROXY_HOST};
#[cfg(test)]
pub(crate) use tls::crypto_provider;

/// Most bytes of headers in one HTTP/2 message. A larger one ends the whole connection, and the
/// default of 16 KB is less than some servers and browsers use.
const MAX_HTTP2_HEADERS: u32 = 1024 * 1024;

/// Pause after a failed accept, for example when the process has too many open files.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Why the proxy could not start.
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    /// The address cannot be used, for example because another program has the port.
    #[error("cannot listen on {address}: {source}")]
    Listen {
        /// The requested address.
        address: SocketAddr,
        /// What went wrong.
        source: io::Error,
    },
    /// The encryption could not be set up.
    #[error("cannot set up the encryption: {0}")]
    Encryption(#[source] Box<dyn Error + Send + Sync>),
}

/// What a capture filter knows about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestInfo<'a> {
    /// Method, for example `GET`.
    pub method: &'a str,
    /// Host name in lowercase, without the port.
    pub host: &'a str,
    /// Path without the query.
    pub path: &'a str,
}

type CaptureFilter = Arc<dyn Fn(RequestInfo<'_>) -> bool + Send + Sync>;

/// Settings of an [`InterceptingProxy`].
#[derive(Clone)]
pub struct ProxyOptions {
    max_captured_body: usize,
    shutdown_grace: Duration,
    capture_filter: Option<CaptureFilter>,
    upstream_roots: Vec<Vec<u8>>,
    local_servers: bool,
}

impl ProxyOptions {
    /// Sets how many bytes of one body are captured at most, 16 MiB by default.
    ///
    /// Longer bodies are still forwarded completely, but marked as truncated in the capture.
    #[must_use]
    pub const fn with_max_captured_body(mut self, bytes: usize) -> Self {
        self.max_captured_body = bytes;
        self
    }

    /// Sets how long running requests may take to finish when the proxy stops, 3 seconds by
    /// default.
    #[must_use]
    pub const fn with_shutdown_grace(mut self, grace: Duration) -> Self {
        self.shutdown_grace = grace;
        self
    }

    /// Captures only requests for which `filter` returns true, for example to leave out images.
    /// All others are still forwarded.
    #[must_use]
    pub fn with_capture_filter(
        mut self,
        filter: impl Fn(RequestInfo<'_>) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.capture_filter = Some(Arc::new(filter));
        self
    }

    /// Accepts servers whose certificates were signed by this CA, given in DER format.
    ///
    /// Public CAs are always accepted. Others are needed for test servers, or in networks whose
    /// firewall decrypts the traffic.
    #[must_use]
    pub fn with_upstream_root(mut self, certificate: impl Into<Vec<u8>>) -> Self {
        self.upstream_roots.push(certificate.into());
        self
    }

    /// Chooses whether clients can reach servers on this computer, which they cannot by default.
    ///
    /// Every app on a connected device can use the proxy, and many local services do not ask for
    /// a password: the server of `adb`, a database, or the pages of the application itself. So
    /// allow this only while no device is connected, for example to capture the traffic of a
    /// local test server.
    #[must_use]
    pub const fn with_local_servers(mut self, allowed: bool) -> Self {
        self.local_servers = allowed;
        self
    }
}

impl Default for ProxyOptions {
    fn default() -> Self {
        Self {
            max_captured_body: 16 * 1024 * 1024,
            shutdown_grace: Duration::from_secs(3),
            capture_filter: None,
            upstream_roots: Vec::new(),
            local_servers: false,
        }
    }
}

impl fmt::Debug for ProxyOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProxyOptions")
            .field("max_captured_body", &self.max_captured_body)
            .field("shutdown_grace", &self.shutdown_grace)
            .field("has_capture_filter", &self.capture_filter.is_some())
            .field("upstream_roots", &self.upstream_roots.len())
            .field("local_servers", &self.local_servers)
            .finish()
    }
}

/// Forwards requests and captures those to registered hosts.
///
/// It does nothing until [`Self::listen`] is called. Any number of listeners can run at once.
///
/// To end it, call [`Self::shutdown`]. Cancelling the token or dropping the proxy also stops
/// everything, but nobody waits for the running requests then.
pub struct InterceptingProxy {
    engine: Arc<Engine>,
    bus: CaptureBus,
    stop: CancellationToken,
    listeners: TaskTracker,
}

/// What all listeners share.
struct Engine {
    ca_certificate: Vec<u8>,
    certificates: HostCertificates,
    hosts: PacHostRegistry,
    options: ProxyOptions,
    upstream: Upstream,
}

/// A listener as its connections see it.
struct Listener {
    engine: Arc<Engine>,
    source: CaptureSource,
    stop: CancellationToken,
    tasks: Tasks,
}

impl InterceptingProxy {
    /// Prepares a proxy that decrypts the hosts in `hosts` and publishes on `bus`.
    ///
    /// It stops when `cancel` is cancelled.
    pub fn new(
        ca: &CertStore,
        hosts: PacHostRegistry,
        bus: CaptureBus,
        options: ProxyOptions,
        cancel: &CancellationToken,
    ) -> Result<Self, ProxyError> {
        let upstream = Upstream::new(&options).map_err(ProxyError::Encryption)?;
        Ok(Self {
            engine: Arc::new(Engine {
                ca_certificate: ca.certificate_der().to_vec(),
                certificates: HostCertificates::new(ca.clone()).map_err(ProxyError::Encryption)?,
                hosts,
                options,
                upstream,
            }),
            bus,
            stop: cancel.child_token(),
            listeners: TaskTracker::new(),
        })
    }

    /// Accepts connections on `address`. Everything captured there gets `identity`, which tells
    /// apart the traffic of several devices.
    ///
    /// Port 0 lets the system choose a free port. That is also the way out when this fails with
    /// [`io::ErrorKind::AddrInUse`].
    ///
    /// On an address other than `127.0.0.1`, everyone in the network can use the proxy, also to
    /// reach servers that only this computer can reach, such as those in a VPN.
    pub async fn listen(
        &self,
        address: SocketAddr,
        identity: SourceIdentity,
    ) -> Result<ProxyListener, ProxyError> {
        let failed = |source| ProxyError::Listen { address, source };
        let socket = TcpListener::bind(address).await.map_err(failed)?;
        let local_addr = socket.local_addr().map_err(failed)?;
        tracing::info!(%local_addr, listener = identity.listener_id, "the proxy is listening");
        if !local_addr.ip().is_loopback() {
            tracing::warn!(%local_addr, "everyone in the network can use the proxy");
        }

        let stop = self.stop.child_token();
        let listener = Listener {
            engine: Arc::clone(&self.engine),
            source: self.bus.source(identity),
            stop: stop.clone(),
            tasks: Tasks::default(),
        };
        Ok(ProxyListener {
            local_addr,
            stop: stop.drop_guard(),
            task: self.listeners.spawn(accept(socket, Arc::new(listener))),
        })
    }

    /// Stops all listeners and waits until everything has ended.
    ///
    /// Running requests may finish within the time set by [`ProxyOptions::with_shutdown_grace`].
    /// If the system uses the proxy, restore its settings first.
    pub async fn shutdown(self) {
        self.stop.cancel();
        self.listeners.close();
        self.listeners.wait().await;
        self.engine.upstream.shutdown().await;
    }
}

impl Drop for InterceptingProxy {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl fmt::Debug for InterceptingProxy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InterceptingProxy")
            .field("options", &self.engine.options)
            .field("listeners", &self.listeners.len())
            .finish_non_exhaustive()
    }
}

/// A running listener of an [`InterceptingProxy`].
#[derive(Debug)]
#[must_use = "the listener stops as soon as this is dropped"]
pub struct ProxyListener {
    local_addr: SocketAddr,
    stop: DropGuard,
    task: JoinHandle<()>,
}

impl ProxyListener {
    /// Returns the address that clients connect to, with the real port.
    #[must_use]
    pub const fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Stops only this listener and waits until its connections have ended.
    ///
    /// Running requests may finish within the time set by [`ProxyOptions::with_shutdown_grace`].
    pub async fn stop(self) {
        drop(self.stop);
        // It only fails after a panic, which has been reported already.
        let _ = self.task.await;
    }
}

async fn accept(socket: TcpListener, listener: Arc<Listener>) {
    let stop = &listener.stop;
    while let Some(accepted) = stop.run_until_cancelled(socket.accept()).await {
        match accepted {
            Ok((stream, client)) => {
                let connection = Connection::new(Arc::clone(&listener), &stream, client);
                listener.tasks.spawn(connection.run(stream));
            }
            Err(error) => {
                tracing::warn!(%error, "cannot accept a connection");
                stop.run_until_cancelled(sleep(ACCEPT_RETRY_DELAY)).await;
            }
        }
    }
    // Free the port right away, not only after the last request.
    drop(socket);
    let grace = listener.engine.options.shutdown_grace;
    listener.tasks.finish(grace).await;
}
