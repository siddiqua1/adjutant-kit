use std::error::Error;
use std::sync::Arc;

use http_body_util::{Either, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    CONNECTION, CONTENT_TYPE, COOKIE, HOST, HeaderName, HeaderValue, PROXY_AUTHORIZATION,
    TRANSFER_ENCODING, UPGRADE,
};
use hyper::http::uri::{Authority, InvalidUriParts, PathAndQuery, Scheme};
use hyper::http::{request, uri};
use hyper::upgrade::OnUpgrade;
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};

use super::body::{ObservedBody, PendingExchange, Side};
use super::connection::{Connection, Handover};
use super::{PROXY_HOST, RequestInfo, local};
use crate::capture::{
    CapturedBody, ExchangeFailure, Headers, ObservedExchange, ObservedRequest, ObservedResponse,
};
use crate::pac::normalize_host;

pub(super) type ResponseBody = Either<Full<Bytes>, ObservedBody>;

/// A response, and what the connection is used for after it.
type Answer = (Response<ResponseBody>, Option<Handover>);

const KEEP_ALIVE: HeaderName = HeaderName::from_static("keep-alive");
const PROXY_CONNECTION: HeaderName = HeaderName::from_static("proxy-connection");

/// The server that a request goes to.
#[derive(Clone)]
pub(super) struct Origin {
    scheme: Scheme,
    authority: Authority,
    /// Host name without the port, in the form that the registry compares.
    pub(super) host: String,
}

impl Origin {
    pub(super) fn new(scheme: Scheme, authority: Authority) -> Self {
        Self {
            host: normalize_host(authority.host())
                .unwrap_or_else(|| authority.host().to_ascii_lowercase()),
            scheme,
            authority,
        }
    }

    /// Reads it from the full address that clients send to a proxy.
    fn from_uri(uri: &Uri) -> Option<Self> {
        Some(Self::new(uri.scheme()?.clone(), uri.authority()?.clone()))
    }

    /// Returns whether a `Host` header or the like means this server.
    fn is(&self, name: &[u8]) -> bool {
        let default_port = if self.scheme == Scheme::HTTPS {
            443
        } else {
            80
        };
        let port = |authority: &Authority| authority.port_u16().unwrap_or(default_port);
        Authority::try_from(name).is_ok_and(|other| {
            other.host().eq_ignore_ascii_case(self.authority.host())
                && port(&other) == port(&self.authority)
        })
    }
}

impl Connection {
    /// Answers one request. `origin` is the server that the client believes to be connected to.
    pub(super) async fn answer(
        &self,
        request: Request<Incoming>,
        origin: Option<Origin>,
    ) -> Answer {
        let is_connect = request.method() == Method::CONNECT;
        match origin.or_else(|| Origin::from_uri(request.uri())) {
            None if is_connect => self.connect(request).await,
            // There is no use for a tunnel inside a tunnel.
            Some(_) if is_connect => plain(StatusCode::METHOD_NOT_ALLOWED, "not supported"),
            Some(origin) if origin.host != PROXY_HOST => self.forward(request, origin).await,
            _ => (
                local::page(&request, &self.listener.engine, self.local),
                None,
            ),
        }
    }

    /// Prepares the way to a server that the client wants to talk to directly.
    async fn connect(&self, mut request: Request<Incoming>) -> Answer {
        let Some(target) = request.uri().authority().cloned() else {
            return plain(StatusCode::BAD_REQUEST, "the address is missing");
        };
        let client = hyper::upgrade::on(&mut request);
        let engine = &self.listener.engine;
        let is_own = target.host().eq_ignore_ascii_case(PROXY_HOST);
        let handover = if is_own || engine.hosts.contains(target.host()) {
            Handover::Intercept { client, target }
        } else {
            // Before the answer, so that the client can still be told when it fails.
            match engine.upstream.connect(&target).await {
                Ok(server) => Handover::Tunnel { client, server },
                Err(error) => {
                    tracing::debug!(host = target.host(), %error, "cannot reach a server");
                    return failed(ExchangeFailure::Unreachable);
                }
            }
        };
        (Response::new(Either::Left(Full::default())), Some(handover))
    }

    async fn forward(&self, request: Request<Incoming>, origin: Origin) -> Answer {
        let exchange = self.observe(&request, &origin);
        let (mut head, body) = request.into_parts();
        let client = head.extensions.remove::<OnUpgrade>();
        let switches = wants_to_switch(&head);
        if prepare_request(&mut head, &origin, switches).is_err() {
            return plain(StatusCode::BAD_REQUEST, "the address is not valid");
        }
        let request = Request::from_parts(
            head,
            ObservedBody::new(body, exchange.as_ref(), Side::Request),
        );

        let upstream = &self.listener.engine.upstream;
        let result = if switches {
            upstream.switching_client.request(request).await
        } else {
            upstream.client.request(request).await
        };
        let mut response = match result {
            Ok(response) => response,
            Err(error) => {
                let failure = if error.is_connect() {
                    ExchangeFailure::Unreachable
                } else {
                    ExchangeFailure::Interrupted
                };
                let error: &(dyn Error + 'static) = &error;
                tracing::warn!(host = origin.host, error, "{failure}");
                if let Some(exchange) = exchange {
                    exchange.set_response(Err(failure));
                }
                return failed(failure);
            }
        };

        if let Some(exchange) = &exchange {
            exchange.set_response(Ok(ObservedResponse {
                status: response.status().as_u16(),
                headers: observed_headers(response.headers()),
                body: CapturedBody::default(),
            }));
        }
        *response.version_mut() = Version::HTTP_11;
        let mut handover = None;
        if response.status() == StatusCode::SWITCHING_PROTOCOLS {
            let server = hyper::upgrade::on(&mut response);
            handover = client.map(|client| Handover::Switched { client, server });
        } else {
            remove_connection_headers(response.headers_mut());
        }
        let response = response
            .map(|body| Either::Right(ObservedBody::new(body, exchange.as_ref(), Side::Response)));
        (response, handover)
    }

    /// Starts to capture a request, unless it is not wanted.
    fn observe(
        &self,
        request: &Request<Incoming>,
        origin: &Origin,
    ) -> Option<Arc<PendingExchange>> {
        let engine = &self.listener.engine;
        // Asked again for every request, because the connection may be older than the rules.
        if !engine.hosts.contains(&origin.host) {
            return None;
        }
        let info = RequestInfo {
            method: request.method().as_str(),
            host: &origin.host,
            path: request.uri().path(),
        };
        if let Some(filter) = &engine.options.capture_filter
            && !filter(info)
        {
            return None;
        }
        let mut observed = ObservedRequest::new(info.method, info.host, info.path);
        observed.query = request.uri().query().map(str::to_owned);
        observed.version = format!("{:?}", request.version());
        observed.headers = observed_headers(request.headers());
        let mut exchange = ObservedExchange::new(observed, Err(ExchangeFailure::Abandoned));
        exchange.client = Some(self.client);
        Some(PendingExchange::new(
            self.listener.source.clone(),
            exchange,
            engine.options.max_captured_body,
        ))
    }
}

/// Creates a response that comes from the proxy itself.
pub(super) fn respond(
    status: StatusCode,
    content_type: &'static str,
    body: impl Into<Bytes>,
) -> Response<ResponseBody> {
    let mut response = Response::new(Either::Left(Full::new(body.into())));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn plain(status: StatusCode, message: impl Into<String>) -> Answer {
    let message = format!("The proxy cannot answer this: {}.\n", message.into());
    (respond(status, "text/plain; charset=utf-8", message), None)
}

fn failed(failure: ExchangeFailure) -> Answer {
    plain(StatusCode::BAD_GATEWAY, failure.to_string())
}

fn observed_headers(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), String::from_utf8_lossy(value.as_bytes())))
        .collect()
}

/// Returns whether the client wants to use the connection for another protocol.
///
/// An offer to use HTTP/2 without encryption is ignored. Otherwise the rest of the connection
/// could not be captured.
fn wants_to_switch(head: &request::Parts) -> bool {
    head.headers
        .get(UPGRADE)
        .is_some_and(|protocol| !protocol.as_bytes().eq_ignore_ascii_case(b"h2c"))
}

/// Turns a request to the proxy into one to the server.
fn prepare_request(
    head: &mut request::Parts,
    origin: &Origin,
    switches: bool,
) -> Result<(), InvalidUriParts> {
    let headers = &mut head.headers;
    // HTTP/2 puts the name of the server into the address instead of a header.
    let named = match head.uri.authority() {
        Some(authority) => HeaderValue::from_str(authority.as_str()).ok(),
        None => headers.get(HOST).cloned(),
    };
    headers.remove(HOST);
    // Only needed if it is unusual. Otherwise the client library adds it where it belongs.
    if let Some(named) = named.filter(|named| !origin.is(named.as_bytes())) {
        headers.insert(HOST, named);
    }

    let mut address = uri::Parts::default();
    address.scheme = Some(origin.scheme.clone());
    address.authority = Some(origin.authority.clone());
    address.path_and_query = head
        .uri
        .path_and_query()
        .cloned()
        .or_else(|| Some(PathAndQuery::from_static("/")));
    head.uri = Uri::from_parts(address)?;
    head.version = Version::HTTP_11;

    let protocol = headers.get(UPGRADE).filter(|_| switches).cloned();
    remove_connection_headers(headers);
    if let Some(protocol) = protocol {
        headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
        headers.insert(UPGRADE, protocol);
    }

    // HTTP/2 clients may split cookies, but HTTP/1 servers expect a single header.
    let cookies: Vec<_> = headers
        .get_all(COOKIE)
        .iter()
        .map(HeaderValue::as_bytes)
        .collect();
    if cookies.len() > 1
        && let Ok(joined) = HeaderValue::from_bytes(&cookies.join(&b"; "[..]))
    {
        headers.insert(COOKIE, joined);
    }
    Ok(())
}

/// Removes the headers that only concern the connection they arrived on.
fn remove_connection_headers(headers: &mut HeaderMap) {
    let named: Vec<HeaderName> = headers
        .get_all(CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|name| name.trim().parse().ok())
        .collect();
    let known = [
        CONNECTION,
        KEEP_ALIVE,
        PROXY_CONNECTION,
        PROXY_AUTHORIZATION,
        UPGRADE,
    ];
    for name in named.into_iter().chain(known) {
        // hyper takes care of this one. Without it, hyper would lose the body of some requests.
        if name != TRANSFER_ENCODING {
            headers.remove(name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepared(
        request: request::Builder,
        origin: &str,
        switches: bool,
    ) -> (String, Vec<(String, String)>) {
        let origin = Origin::from_uri(&origin.parse().unwrap()).unwrap();
        let (mut head, ()) = request.body(()).unwrap().into_parts();
        prepare_request(&mut head, &origin, switches).unwrap();
        assert_eq!(head.version, Version::HTTP_11);
        let mut headers: Vec<_> = observed_headers(&head.headers)
            .fields()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        headers.sort();
        (head.uri.to_string(), headers)
    }

    fn header(name: &str, value: &str) -> (String, String) {
        (name.to_owned(), value.to_owned())
    }

    #[test]
    fn the_connection_decides_where_a_request_goes() {
        let origin = "https://api.example.test:443/";
        for (uri, host) in [
            ("/v1?x=1", Some("API.example.test")),
            ("/v1?x=1", Some("api.example.test:443")),
            ("/v1?x=1", None),
            ("https://api.example.test/v1?x=1", None),
        ] {
            let mut request = Request::builder().uri(uri);
            if let Some(host) = host {
                request = request.header(HOST, host);
            }
            assert_eq!(
                prepared(request, origin, false),
                ("https://api.example.test:443/v1?x=1".to_owned(), vec![])
            );
        }

        // The server still gets to see a name that it would not expect.
        for request in [
            Request::builder().uri("/").header(HOST, "other.test"),
            Request::builder().uri("https://other.test/"),
        ] {
            assert_eq!(
                prepared(request, origin, false),
                (
                    "https://api.example.test:443/".to_owned(),
                    vec![header("host", "other.test")]
                )
            );
        }
    }

    #[test]
    fn headers_of_the_connection_are_not_forwarded() {
        let request = Request::builder()
            .uri("http://api.example.test/")
            .header("Connection", "keep-alive, X-Private")
            .header("X-Private", "1")
            .header("Keep-Alive", "timeout=5")
            .header("Proxy-Connection", "keep-alive")
            .header("Proxy-Authorization", "Basic abc")
            .header("Upgrade", "h2c")
            .header("Transfer-Encoding", "chunked")
            .header("Cookie", "a=1")
            .header("Cookie", "b=2")
            .header("X-Kept", "1");
        assert_eq!(
            prepared(request, "http://api.example.test/", false).1,
            [
                header("cookie", "a=1; b=2"),
                header("transfer-encoding", "chunked"),
                header("x-kept", "1"),
            ]
        );
    }

    #[test]
    fn an_offer_of_plain_http2_is_ignored() {
        for (protocol, expected) in [("websocket", true), ("H2C", false)] {
            let request = Request::builder().header("Upgrade", protocol);
            let (head, ()) = request.body(()).unwrap().into_parts();
            assert_eq!(wants_to_switch(&head), expected, "{protocol}");
        }
    }

    #[test]
    fn a_change_of_protocol_reaches_the_server() {
        let request = Request::builder()
            .uri("/socket")
            .header("Connection", "keep-alive, Upgrade")
            .header("Upgrade", "websocket");
        assert_eq!(
            prepared(request, "https://api.example.test/", true).1,
            [
                header("connection", "Upgrade"),
                header("upgrade", "websocket")
            ]
        );
    }
}
