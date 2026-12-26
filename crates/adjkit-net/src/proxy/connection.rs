use std::convert::Infallible;
use std::io::Cursor;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};

use hyper::http::uri::{Authority, Scheme};
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, copy_bidirectional_with_sizes};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;

use super::forward::Origin;
use super::{Listener, MAX_HTTP2_HEADERS};

const RELAY_BUFFER_BYTES: usize = 64 * 1024;

/// One client connection. It runs in a single task from its first request to its end.
#[derive(Clone)]
pub(super) struct Connection {
    pub(super) listener: Arc<Listener>,
    pub(super) client: SocketAddr,
    /// Where the client connected to. The listener itself may use all addresses at once.
    pub(super) local: SocketAddr,
}

/// What follows on a connection after its last HTTP response.
pub(super) enum Handover {
    /// The client asked for a host that is not registered.
    Tunnel {
        client: OnUpgrade,
        server: TcpStream,
    },
    /// The client asked for a registered host, or for the proxy itself.
    Intercept {
        client: OnUpgrade,
        target: Authority,
    },
    /// Client and server switched to another protocol.
    Switched {
        client: OnUpgrade,
        server: OnUpgrade,
    },
}

impl Connection {
    pub(super) fn new(listener: Arc<Listener>, stream: &TcpStream, client: SocketAddr) -> Self {
        Self {
            listener,
            client,
            // Can only fail when the client has already left again.
            local: stream.local_addr().unwrap_or(client),
        }
    }

    pub(super) async fn run(self, stream: TcpStream) {
        // Handshakes and small requests should not wait for more data. Works without it, too.
        let _ = stream.set_nodelay(true);
        let mut handover = self.serve(stream, None).await;
        if let Some(Handover::Intercept { client, target }) = handover {
            handover = self.intercept(client, target).await;
        }
        let copy = async {
            match handover {
                Some(Handover::Tunnel { client, server }) => {
                    if let Ok(client) = client.await {
                        relay(TokioIo::new(client), server).await;
                    }
                }
                Some(Handover::Switched { client, server }) => {
                    if let Ok((client, server)) = tokio::try_join!(client, server) {
                        relay(TokioIo::new(client), TokioIo::new(server)).await;
                    }
                }
                Some(Handover::Intercept { .. }) | None => {}
            }
        };
        // Unread traffic has no good point to stop at, so this ends at once.
        self.listener.stop.run_until_cancelled(copy).await;
    }

    /// Answers requests until the connection ends or is used for something else.
    ///
    /// `origin` is the server that the client believes to be connected to, if any.
    async fn serve<S>(&self, stream: S, origin: Option<Origin>) -> Option<Handover>
    where
        S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
    {
        let mut builder = auto::Builder::new(self.listener.tasks.clone());
        builder
            .http1()
            .title_case_headers(true)
            .preserve_header_case(true);
        builder
            .http2()
            .adaptive_window(true)
            .max_header_list_size(MAX_HTTP2_HEADERS);
        if origin.is_none() {
            builder = builder.http1_only();
        }

        let handover = Arc::new(Mutex::new(None));
        let service = {
            let connection = self.clone();
            let handover = Arc::clone(&handover);
            service_fn(move |request| {
                let connection = connection.clone();
                let origin = origin.clone();
                let handover = Arc::clone(&handover);
                async move {
                    let (response, next) = connection.answer(request, origin).await;
                    if next.is_some() {
                        *handover.lock().unwrap_or_else(PoisonError::into_inner) = next;
                    }
                    Ok::<_, Infallible>(response)
                }
            })
        };

        let mut serving =
            pin!(builder.serve_connection_with_upgrades(TokioIo::new(stream), service));
        let result = tokio::select! {
            result = serving.as_mut() => result,
            () = self.listener.stop.cancelled() => {
                serving.as_mut().graceful_shutdown();
                serving.await
            }
        };
        if let Err(error) = result {
            // Normal when the client leaves in the middle of something.
            tracing::debug!(%error, "a client connection broke");
        }
        handover
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// Finds out what the client speaks, and pretends to be the server if it is HTTP.
    async fn intercept(&self, client: OnUpgrade, target: Authority) -> Option<Handover> {
        let Listener { engine, stop, .. } = &*self.listener;
        let mut stream = TokioIo::new(stop.run_until_cancelled(client).await?.ok()?);
        let mut start = [0; 16];
        let len = stop
            .run_until_cancelled(stream.read(&mut start))
            .await?
            .ok()?;
        let start = &start[..len];
        let protocol = Protocol::guess(start)?;
        let (reader, writer) = tokio::io::split(stream);
        let stream = tokio::io::join(Cursor::new(start.to_vec()).chain(reader), writer);

        match protocol {
            Protocol::Http => {
                let origin = Origin::new(Scheme::HTTP, target);
                self.serve(stream, Some(origin)).await
            }
            Protocol::Tls => {
                let origin = Origin::new(Scheme::HTTPS, target);
                let config = engine
                    .certificates
                    .for_host(&origin.host)
                    .inspect_err(|error| {
                        tracing::error!(host = origin.host, %error, "cannot issue a certificate");
                    })
                    .ok()?;
                let accept = TlsAcceptor::from(config).accept(stream);
                let stream = stop
                    .run_until_cancelled(accept)
                    .await?
                    .inspect_err(|error| {
                        tracing::warn!(
                            host = origin.host,
                            %error,
                            "a client refused the connection; does it trust the CA?"
                        );
                    })
                    .ok()?;
                self.serve(stream, Some(origin)).await
            }
            Protocol::Other => {
                tracing::debug!(host = target.host(), "passing on an unknown protocol");
                let copy = async {
                    match engine.upstream.connect(&target).await {
                        Ok(server) => relay(stream, server).await,
                        Err(error) => tracing::debug!(%error, "cannot reach a server"),
                    }
                };
                stop.run_until_cancelled(copy).await;
                None
            }
        }
    }
}

/// Copies in both directions until both sides have closed.
async fn relay(
    mut client: impl AsyncRead + AsyncWrite + Unpin,
    mut server: impl AsyncRead + AsyncWrite + Unpin,
) {
    // An error only means that one side closed without saying goodbye.
    let _ = copy_bidirectional_with_sizes(
        &mut client,
        &mut server,
        RELAY_BUFFER_BYTES,
        RELAY_BUFFER_BYTES,
    )
    .await;
}

/// What a client speaks inside a tunnel.
#[derive(Debug, PartialEq, Eq)]
enum Protocol {
    Tls,
    Http,
    Other,
}

impl Protocol {
    /// Looks at the first bytes. Returns `None` if there are none.
    fn guess(start: &[u8]) -> Option<Self> {
        const TLS_HANDSHAKE: u8 = 0x16;
        const METHODS: [&[u8]; 8] = [
            b"GET ",
            b"HEAD ",
            b"POST ",
            b"PUT ",
            b"DELETE ",
            b"OPTIONS ",
            b"PATCH ",
            b"TRACE ",
        ];
        let is_http = |method: &&[u8]| start.starts_with(method) || method.starts_with(start);
        Some(match start {
            [] => return None,
            [TLS_HANDSHAKE, ..] => Self::Tls,
            _ if METHODS.iter().any(is_http) => Self::Http,
            _ => Self::Other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_bytes_tell_the_protocol() {
        for (start, expected) in [
            (&b""[..], None),
            (b"\x16\x03\x01\x02\x00\x01", Some(Protocol::Tls)),
            (b"\x16", Some(Protocol::Tls)),
            (b"GET / HTTP/1.1\r\n", Some(Protocol::Http)),
            (b"PATCH /v1/items ", Some(Protocol::Http)),
            (b"PO", Some(Protocol::Http)),
            (b"GETTER", Some(Protocol::Other)),
            (b"SSH-2.0-sample", Some(Protocol::Other)),
            (b"\x00\x00\x00\x10", Some(Protocol::Other)),
        ] {
            assert_eq!(Protocol::guess(start), expected, "{start:?}");
        }
    }
}
