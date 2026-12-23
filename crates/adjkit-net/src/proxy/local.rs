use std::net::{IpAddr, SocketAddr};

use hyper::body::Bytes;
use hyper::header::{
    CACHE_CONTROL, CONNECTION, HOST, HeaderName, HeaderValue, X_CONTENT_TYPE_OPTIONS,
};
use hyper::http::uri::Authority;
use hyper::{Method, Request, Response, StatusCode};

use super::Engine;
use super::forward::{ResponseBody, respond};
use crate::cert::CERTIFICATE_CONTENT_TYPE;
use crate::pac::{PAC_CONTENT_TYPE, normalize_host};

/// Host name that exists only inside the proxy.
///
/// A device that can open `http://adjutant-kit.invalid/health` sends its traffic to the proxy. If
/// it can open the same address with `https`, it also trusts the CA. PAC scripts do not contain
/// this name.
pub const PROXY_HOST: &str = "adjutant-kit.invalid";
/// Path that answers `{"ok":true}` while the proxy runs.
pub const HEALTH_PATH: &str = "/health";
/// Path of the PAC script for the registered hosts.
pub const PAC_PATH: &str = "/proxy.pac";
/// Path of the CA certificate, ready to be installed on a device.
pub const CERTIFICATE_PATH: &str = "/ca.crt";

const JSON: &str = "application/json";
const RESOURCE_POLICY: HeaderName = HeaderName::from_static("cross-origin-resource-policy");

/// Endings of names that exist only in local networks. Nobody can register such a name.
const LOCAL_ENDINGS: [&str; 8] = [
    "corp",
    "home",
    "internal",
    "invalid",
    "lan",
    "local",
    "localhost",
    "test",
];

/// Answers a request to the proxy itself. `local` is where the client connected to.
pub(super) fn page<B>(
    request: &Request<B>,
    engine: &Engine,
    local: SocketAddr,
) -> Response<ResponseBody> {
    let path = match *request.method() {
        Method::GET | Method::HEAD => request.uri().path(),
        _ => "",
    };
    let mut response = match path {
        _ if requested(request).is_some_and(|(host, _)| is_public_name(&host)) => respond(
            StatusCode::MISDIRECTED_REQUEST,
            "text/plain; charset=utf-8",
            Bytes::from_static(b"Use the IP address of this computer instead of its name.\n"),
        ),
        HEALTH_PATH => respond(StatusCode::OK, JSON, Bytes::from_static(b"{\"ok\":true}")),
        PAC_PATH => {
            let script = engine.hosts.pac_script_for(&proxy_address(request, local));
            respond(StatusCode::OK, PAC_CONTENT_TYPE, script)
        }
        CERTIFICATE_PATH => respond(
            StatusCode::OK,
            CERTIFICATE_CONTENT_TYPE,
            engine.ca_certificate.clone(),
        ),
        _ => respond(
            StatusCode::NOT_FOUND,
            JSON,
            Bytes::from_static(b"{\"ok\":false}"),
        ),
    };
    let headers = response.headers_mut();
    // The rules can change at any time.
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // Each health check has to show that a new connection works.
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    // A website could otherwise load the script like one of its own and see the captured hosts.
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(RESOURCE_POLICY, HeaderValue::from_static("same-origin"));
    response
}

/// Returns the host and port that the client asked for, if it is a plain name or address.
fn requested<B>(request: &Request<B>) -> Option<(String, u16)> {
    let header = request.headers().get(HOST)?;
    let address = Authority::try_from(header.as_bytes()).ok()?;
    let host = normalize_host(address.host())?;
    Some((host, address.port_u16().unwrap_or(80)))
}

/// Returns whether anyone could own this name.
///
/// The owner of a name can let it lead to this computer. For a browser, the pages here would then
/// belong to the website of that name, which could read them.
fn is_public_name(host: &str) -> bool {
    let Some((_, ending)) = host.rsplit_once('.') else {
        return false;
    };
    host.parse::<IpAddr>().is_err()
        && !LOCAL_ENDINGS.contains(&ending)
        && !host.ends_with(".home.arpa")
}

/// Returns the address of the proxy as the client knows it.
///
/// That can differ from `local`, for example when an emulator or cable forwards the port.
fn proxy_address<B>(request: &Request<B>, local: SocketAddr) -> String {
    let named = || {
        // Clients that already use the proxy send `PROXY_HOST`, which means nothing outside of it.
        let (host, port) = requested(request).filter(|(host, _)| host != PROXY_HOST)?;
        Some(if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        })
    };
    named().unwrap_or_else(|| local.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_script_names_the_proxy_as_the_client_knows_it() {
        let local = SocketAddr::from(([127, 0, 0, 1], 8080));
        for (host, expected) in [
            ("10.0.2.2:9000", "10.0.2.2:9000"),
            ("Sample-PC:8080", "sample-pc:8080"),
            ("sample-pc", "sample-pc:80"),
            ("[::1]:8080", "[::1]:8080"),
            ("x\";alert(1);\":80", "127.0.0.1:8080"),
            ("user@example.test:80", "example.test:80"),
            ("Adjutant-Kit.invalid", "127.0.0.1:8080"),
        ] {
            let request = Request::builder()
                .uri(PAC_PATH)
                .header(HOST, host)
                .body(())
                .unwrap();
            assert_eq!(proxy_address(&request, local), expected, "{host}");
        }
    }

    #[test]
    fn names_that_a_website_can_have_are_recognized() {
        for name in ["example.com", "pc.example.com", "corp.example.com"] {
            assert!(is_public_name(name), "{name}");
        }
        for name in [
            "127.0.0.1",
            "::1",
            "localhost",
            "sample-pc",
            "sample-pc.local",
            "sample-pc.home.arpa",
            PROXY_HOST,
        ] {
            assert!(!is_public_name(name), "{name}");
        }
    }
}
