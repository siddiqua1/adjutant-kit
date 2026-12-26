use std::error::Error;
use std::future::poll_fn;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper::Uri;
use hyper::http::uri::{Authority, Scheme};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::TcpStream;
use tower_service::Service;

use super::body::ObservedBody;
use super::tasks::Tasks;
use super::tls::client_config;
use super::{MAX_HTTP2_HEADERS, ProxyOptions};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const TCP_KEEPALIVE: Duration = Duration::from_secs(30);
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(20);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);

type BoxError = Box<dyn Error + Send + Sync>;

pub(super) type HttpClient = Client<HttpsConnector<Connector>, ObservedBody>;

/// Connections to servers.
pub(super) struct Upstream {
    connector: Connector,
    /// Keeps connections open for the next request, with HTTP/2 where possible.
    pub(super) client: HttpClient,
    /// For requests that switch to another protocol, which only HTTP/1.1 can do.
    pub(super) switching_client: HttpClient,
    tasks: Tasks,
}

impl Upstream {
    pub(super) fn new(options: &ProxyOptions) -> Result<Self, BoxError> {
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_connect_timeout(Some(CONNECT_TIMEOUT));
        tcp.set_keepalive(Some(TCP_KEEPALIVE));
        let connector = Connector {
            tcp,
            local_servers: options.local_servers,
        };

        let tasks = Tasks::default();
        let mut client = Client::builder(tasks.clone());
        client
            .timer(TokioTimer::new())
            .pool_timer(TokioTimer::new())
            .pool_idle_timeout(POOL_IDLE_TIMEOUT)
            // Some servers wrongly depend on the usual spelling of header names.
            .http1_title_case_headers(true)
            .http1_preserve_header_case(true)
            .http2_adaptive_window(true)
            .http2_keep_alive_interval(HTTP2_KEEP_ALIVE_INTERVAL)
            .http2_keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
            .http2_keep_alive_while_idle(true)
            .http2_max_header_list_size(MAX_HTTP2_HEADERS);
        let tls = client_config(&options.upstream_roots)?;
        let https = || {
            HttpsConnectorBuilder::new()
                .with_tls_config(tls.clone())
                .https_or_http()
        };
        let any_version = https()
            .enable_all_versions()
            .wrap_connector(connector.clone());
        let only_http1 = https().enable_http1().wrap_connector(connector.clone());
        Ok(Self {
            client: client.build(any_version),
            switching_client: client.build(only_http1),
            connector,
            tasks,
        })
    }

    /// Opens a plain connection for traffic that is passed on unread.
    pub(super) async fn connect(&self, target: &Authority) -> Result<TcpStream, BoxError> {
        let port = target.port_u16().unwrap_or(443);
        let address = Uri::builder()
            .scheme(Scheme::HTTP)
            .authority(format!("{}:{port}", target.host()))
            .path_and_query("/")
            .build()?;
        let mut connector = self.connector.clone();
        poll_fn(|context| connector.poll_ready(context)).await?;
        Ok(connector.call(address).await?.into_inner())
    }

    /// Closes the connections that were kept open. Call this after all requests have ended.
    pub(super) async fn shutdown(&self) {
        self.tasks.finish(Duration::ZERO).await;
    }
}

/// Opens connections, but none to this computer unless that is wanted.
#[derive(Clone)]
pub(super) struct Connector {
    tcp: HttpConnector,
    local_servers: bool,
}

/// The server is on this computer, see [`ProxyOptions::with_local_servers`].
#[derive(Debug, thiserror::Error)]
#[error("servers on this computer are not available through the proxy")]
struct LocalServer;

impl Service<Uri> for Connector {
    type Response = TokioIo<TcpStream>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        self.tcp.poll_ready(context).map_err(Into::into)
    }

    fn call(&mut self, address: Uri) -> Self::Future {
        let connecting = self.tcp.call(address.clone());
        let local_servers = self.local_servers;
        Box::pin(async move {
            let stream = connecting.await?;
            // Names can lead anywhere, so only the finished connection tells.
            if !local_servers && is_local(stream.inner())? {
                tracing::warn!(
                    host = address.host(),
                    port = address.port_u16(),
                    "refused to connect a client to this computer"
                );
                return Err(LocalServer.into());
            }
            Ok(stream)
        })
    }
}

/// Returns whether the other end of a connection is on this computer as well.
fn is_local(stream: &TcpStream) -> io::Result<bool> {
    Ok(is_same_computer(
        stream.peer_addr()?.ip(),
        stream.local_addr()?.ip(),
    ))
}

/// `own` is the address that this computer uses to reach `other`. If they are equal, the
/// connection never leaves it.
fn is_same_computer(other: IpAddr, own: IpAddr) -> bool {
    let other = other.to_canonical();
    other.is_loopback() || other == own.to_canonical()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_computer_is_recognized_by_all_its_addresses() {
        for (other, own, expected) in [
            ("127.0.0.1", "127.0.0.1", true),
            ("127.1.2.3", "127.0.0.1", true),
            ("::1", "::1", true),
            ("::ffff:127.0.0.1", "::ffff:127.0.0.1", true),
            ("192.0.2.10", "192.0.2.10", true),
            ("::ffff:192.0.2.10", "192.0.2.10", true),
            ("2001:db8::1", "2001:db8::1", true),
            ("192.0.2.11", "192.0.2.10", false),
            ("2001:db8::2", "2001:db8::1", false),
        ] {
            let address = |text: &str| text.parse().unwrap();
            assert_eq!(
                is_same_computer(address(other), address(own)),
                expected,
                "{other}"
            );
        }
    }
}
