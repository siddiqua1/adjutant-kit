//! A server, a proxy, and clients, all on this computer.

use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use adjkit_core::{PluginId, SourceIdentity, SourceKind};
use adjkit_net::capture::{BusLimits, CaptureBus, CaptureEnvelope, CaptureEvent, CaptureReceiver};
use adjkit_net::cert::{CaName, CertStore};
use adjkit_net::pac::{HostRule, PacHostRegistry};
use adjkit_net::proxy::{InterceptingProxy, ProxyListener, ProxyOptions};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONNECTION, HOST, HeaderValue, TRANSFER_ENCODING, UPGRADE};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::CryptoProvider;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_util::sync::CancellationToken;

/// Everything here takes milliseconds, or seconds on a busy computer. Only a test that hangs gets
/// this far.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Waits for something that takes milliseconds. Fails instead of blocking all tests if it hangs.
pub async fn soon<T>(work: impl Future<Output = T>) -> T {
    timeout(PATIENCE, work)
        .await
        .expect("this should have happened long ago")
}

/// Any free port, reachable only from this computer.
pub const ANY_PORT: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// Most bytes of headers that the clients and servers here accept over HTTP/2.
pub const LARGE_HEADERS: u32 = 1024 * 1024;

/// A web server for `127.0.0.1` and `localhost`, with and without encryption.
pub struct Server {
    pub address: SocketAddr,
    pub plain_address: SocketAddr,
    pub certificate: Vec<u8>,
    /// Signals that a request for `/slow` has arrived.
    pub arrived: Arc<Notify>,
    /// Lets one request for `/slow` finish.
    pub release: Arc<Notify>,
}

impl Server {
    pub async fn start() -> Self {
        let names = ["127.0.0.1".to_owned(), "localhost".to_owned()];
        let CertifiedKey { cert, signing_key } = generate_simple_self_signed(names).unwrap();
        let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into();
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let encrypted = TcpListener::bind(ANY_PORT).await.unwrap();
        let plain = TcpListener::bind(ANY_PORT).await.unwrap();
        let server = Self {
            address: encrypted.local_addr().unwrap(),
            plain_address: plain.local_addr().unwrap(),
            certificate: cert.der().to_vec(),
            arrived: Arc::default(),
            release: Arc::default(),
        };
        let signals = (Arc::clone(&server.arrived), Arc::clone(&server.release));
        let plain_signals = signals.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = encrypted.accept().await {
                let (acceptor, signals) = (acceptor.clone(), signals.clone());
                tokio::spawn(async move {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        serve(stream, signals).await;
                    }
                });
            }
        });
        tokio::spawn(async move {
            while let Ok((stream, _)) = plain.accept().await {
                tokio::spawn(serve(stream, plain_signals.clone()));
            }
        });
        server
    }

    pub fn url(&self, path: &str) -> String {
        format!("https://{}{path}", self.address)
    }

    pub fn plain_url(&self, path: &str) -> String {
        format!("http://{}{path}", self.plain_address)
    }
}

#[expect(deprecated, reason = "only because it lacks post-quantum algorithms")]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(tokio_rustls::rustls::crypto::ring::default_provider())
}

type Signals = (Arc<Notify>, Arc<Notify>);

async fn serve(stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static, signals: Signals) {
    let service = service_fn(move |request| answer(request, signals.clone()));
    let mut builder = auto::Builder::new(TokioExecutor::new());
    builder.http2().max_header_list_size(LARGE_HEADERS);
    // Fails when a test breaks off a connection on purpose.
    let _ = builder
        .serve_connection_with_upgrades(TokioIo::new(stream), service)
        .await;
}

async fn answer(
    mut request: Request<Incoming>,
    (arrived, release): Signals,
) -> Result<Response<Full<Bytes>>, Infallible> {
    Ok(match request.uri().path() {
        "/echo" => echo(request).await,
        "/slow" => {
            arrived.notify_one();
            release.notified().await;
            Response::new(Full::from("done"))
        }
        // After the switch, it sends everything back in capital letters.
        "/socket" => {
            let upgrade = hyper::upgrade::on(&mut request);
            tokio::spawn(async move {
                let mut stream = TokioIo::new(upgrade.await.unwrap());
                let mut buffer = [0; 64];
                while let Ok(len @ 1..) = stream.read(&mut buffer).await {
                    let answer = buffer[..len].to_ascii_uppercase();
                    stream.write_all(&answer).await.unwrap();
                }
            });
            let mut response = Response::new(Full::default());
            *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            let headers = response.headers_mut();
            headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
            headers.insert(UPGRADE, request.headers()[UPGRADE].clone());
            response
        }
        _ => Response::new(Full::from("hello")),
    })
}

/// Returns headers and body as they arrived, and describes the request in new headers.
async fn echo(request: Request<Incoming>) -> Response<Full<Bytes>> {
    let version = format!("{:?}", request.version());
    let (mut head, body) = request.into_parts();
    let host = match head.uri.authority() {
        Some(authority) => HeaderValue::from_str(authority.as_str()).unwrap(),
        None => head.headers[HOST].clone(),
    };
    head.headers.remove(HOST);
    // Describes the request only. The length of the answer is known.
    head.headers.remove(TRANSFER_ENCODING);
    head.headers.insert("x-host", host);
    head.headers
        .insert("x-version", HeaderValue::from_str(&version).unwrap());
    let body = body.collect().await.unwrap().to_bytes();
    let mut response = Response::new(Full::new(body));
    *response.headers_mut() = head.headers;
    response
}

/// A server that reads something, sends `answer`, and hangs up.
pub async fn rude_server(answer: &'static [u8]) -> SocketAddr {
    let socket = TcpListener::bind(ANY_PORT).await.unwrap();
    let address = socket.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = socket.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(answer).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    address
}

/// A proxy with one listener for the host `127.0.0.1`.
pub struct Lab {
    pub ca: CertStore,
    pub hosts: PacHostRegistry,
    pub bus: CaptureBus,
    pub events: CaptureReceiver,
    pub proxy: InterceptingProxy,
    pub listener: ProxyListener,
    _folder: TempDir,
}

impl Lab {
    pub async fn start(server: &Server) -> Self {
        Self::with_options(server, ProxyOptions::default()).await
    }

    /// Allows servers on this computer, because there are no others in these tests.
    pub async fn with_options(server: &Server, options: ProxyOptions) -> Self {
        Self::strict(server, options.with_local_servers(true)).await
    }

    /// Uses exactly these options.
    pub async fn strict(server: &Server, options: ProxyOptions) -> Self {
        let folder = TempDir::new().unwrap();
        let name = CaName {
            common_name: "Sample App CA",
            organization: "Sample App",
        };
        let ca = CertStore::open_or_create(folder.path(), name).unwrap();
        let hosts = PacHostRegistry::new();
        hosts.add(&plugin(), HostRule::exact("127.0.0.1").unwrap());
        let (bus, events) = CaptureBus::new(BusLimits::default());
        let proxy = InterceptingProxy::new(
            &ca,
            hosts.clone(),
            bus.clone(),
            options.with_upstream_root(server.certificate.clone()),
            &CancellationToken::new(),
        )
        .unwrap();
        let listener = proxy.listen(ANY_PORT, desktop()).await.unwrap();
        Self {
            ca,
            hosts,
            bus,
            events,
            proxy,
            listener,
            _folder: folder,
        }
    }

    /// Returns a client that uses the proxy and trusts only its CA.
    pub fn client(&self) -> reqwest::ClientBuilder {
        client(self.listener.local_addr(), self.ca.certificate_der())
    }

    /// Opens a connection to the proxy and asks for a tunnel to `target`.
    pub async fn tunnel(&self, target: SocketAddr) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(self.listener.local_addr())
            .await
            .unwrap();
        let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let head = read_head(&mut stream).await;
        (stream, head)
    }
}

pub fn client(proxy: SocketAddr, trusted: &[u8]) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{proxy}")).unwrap())
        .tls_built_in_root_certs(false)
        .add_root_certificate(reqwest::Certificate::from_der(trusted).unwrap())
        .no_gzip()
        .http2_max_header_list_size(LARGE_HEADERS)
        .timeout(PATIENCE)
}

/// Reads up to the empty line after the headers.
pub async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(soon(stream.read_u8()).await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

pub async fn next_exchange(events: &mut CaptureReceiver) -> CaptureEnvelope {
    match soon(events.recv()).await {
        Some(CaptureEvent::Exchange(envelope)) => *envelope,
        other => panic!("expected an exchange, not {other:?}"),
    }
}

pub fn plugin() -> PluginId {
    PluginId::new("example-plugin").unwrap()
}

pub fn desktop() -> SourceIdentity {
    SourceIdentity {
        source_kind: SourceKind::DesktopProxy,
        listener_id: "desktop".to_owned(),
        plugin_id: None,
        device_id: None,
        account_key: None,
        fencing_generation: None,
        sequence: 0,
    }
}

pub fn device(id: &str) -> SourceIdentity {
    SourceIdentity {
        source_kind: SourceKind::AndroidListener,
        listener_id: format!("listener-{id}"),
        device_id: Some(id.to_owned()),
        ..desktop()
    }
}
