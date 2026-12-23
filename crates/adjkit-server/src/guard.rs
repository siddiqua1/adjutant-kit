//! Keeps other websites away from the API.
//!
//! Every page in a browser can send requests to servers on the same computer. Without a check,
//! any website could read data and start work while the application runs. Browsers say where a
//! request comes from, so requests of other pages are refused. Programs other than browsers do
//! not send these headers and are let through.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};

use crate::ApiError;

const SEC_FETCH_SITE: HeaderName = HeaderName::from_static("sec-fetch-site");

/// Decides which pages may use an API.
#[derive(Debug, Clone)]
pub struct OriginGuard {
    is_local_only: bool,
    dev_origins: Vec<HeaderValue>,
}

impl OriginGuard {
    /// Creates a guard for a server that listens on `address`.
    #[must_use]
    pub const fn new(address: SocketAddr) -> Self {
        Self {
            is_local_only: address.ip().is_loopback(),
            dev_origins: Vec::new(),
        }
    }

    /// Also accepts a page from another address, such as `http://localhost:5173`.
    ///
    /// This is meant for development, when a tool serves the user interface. Text that is not an
    /// address of this form is ignored.
    #[must_use]
    pub fn allow_origin(mut self, origin: &str) -> Self {
        // Browsers send `null` for many pages that have nothing to do with each other.
        let parsed = parse_origin(origin.trim_end_matches('/'));
        if parsed.is_none() {
            tracing::warn!(origin, "ignored, because this is not the address of a page");
        }
        self.dev_origins.extend(parsed);
        self
    }

    /// Puts the guard in front of all routes of `api`.
    pub fn protect(self, api: Router) -> Router {
        api.layer(middleware::from_fn_with_state(Arc::new(self), check))
    }

    fn dev_origin(&self, headers: &HeaderMap) -> Option<HeaderValue> {
        let origin = headers.get(header::ORIGIN)?;
        self.dev_origins.contains(origin).then(|| origin.clone())
    }

    fn is_own_page(&self, headers: &HeaderMap) -> bool {
        // Text that is not even readable never matches anything below.
        let text = |name| headers.get(name).map(|value| value.to_str().unwrap_or("?"));
        if text(SEC_FETCH_SITE).is_some_and(|site| !matches!(site, "same-origin" | "none")) {
            return false;
        }
        let host = text(header::HOST).unwrap_or_default();
        let is_own = |origin: &HeaderValue| {
            let origin = origin.to_str().unwrap_or("?");
            origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                .is_some_and(|origin| origin.eq_ignore_ascii_case(host))
        };
        headers.get_all(header::ORIGIN).iter().all(is_own)
            && self.is_own_name(host, headers.contains_key(SEC_FETCH_SITE))
    }

    /// Checks the name in the address bar.
    ///
    /// A website can let its own name point to this computer. The browser then treats it as the
    /// same page, but the name gives it away.
    fn is_own_name(&self, host: &str, has_fetch_site: bool) -> bool {
        let host = host.to_ascii_lowercase();
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => name,
            _ => host.as_str(),
        };
        // Nobody can register these on the internet. The last one belongs to Tailscale, which
        // forwards requests from the person's other devices.
        let has_ending = |endings: &[&str]| endings.iter().any(|ending| name.ends_with(ending));
        if self.is_local_only {
            matches!(name, "" | "localhost" | "127.0.0.1" | "[::1]")
                || has_ending(&[".localhost"])
                // Whoever runs the network can let such a name point to this computer, but cannot
                // get a certificate for it. Browsers leave out this header without encryption, and
                // no page can add it.
                || (has_fetch_site && has_ending(&[".ts.net"]))
        } else {
            !name.contains('.')
                || name.parse::<std::net::IpAddr>().is_ok()
                || has_ending(&[
                    ".localhost",
                    ".local",
                    ".lan",
                    ".home.arpa",
                    ".internal",
                    ".ts.net",
                ])
        }
    }
}

/// Reads an address without a path, such as `http://localhost:5173`.
fn parse_origin(origin: &str) -> Option<HeaderValue> {
    let host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    let is_host = !host.is_empty() && !host.contains(['/', '?', '#', '@', '\\', '*', ' ']);
    HeaderValue::from_str(origin).ok().filter(|_| is_host)
}

async fn check(State(guard): State<Arc<OriginGuard>>, request: Request, next: Next) -> Response {
    if let Some(origin) = guard.dev_origin(request.headers()) {
        let mut response = if request.method() == Method::OPTIONS {
            StatusCode::NO_CONTENT.into_response()
        } else {
            next.run(request).await
        };
        response.headers_mut().extend([
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, origin),
            (header::VARY, HeaderValue::from_static("Origin")),
            (
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, PUT, PATCH, DELETE"),
            ),
            (
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            ),
        ]);
        response
    } else if guard.is_own_page(request.headers()) {
        next.run(request).await
    } else {
        ApiError::new(StatusCode::FORBIDDEN, "request from another website").into_response()
    }
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::routing::post;
    use tower::ServiceExt as _;

    use super::*;

    const LOCAL: &str = "127.0.0.1:8790";
    const NETWORK: &str = "0.0.0.0:8790";

    async fn send(address: &str, method: Method, headers: &[(&str, &str)]) -> Response {
        let api = Router::new().route("/run", post(async || "done"));
        let guard = OriginGuard::new(address.parse().expect("address"))
            .allow_origin("http://localhost:5173/");
        let mut request = Request::builder().method(method).uri("/run");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = request.body(Body::empty()).expect("request");
        guard.protect(api).oneshot(request).await.expect("response")
    }

    async fn is_allowed(address: &str, headers: &[(&str, &str)]) -> bool {
        let status = send(address, Method::POST, headers).await.status();
        assert!(matches!(status, StatusCode::OK | StatusCode::FORBIDDEN));
        status == StatusCode::OK
    }

    #[tokio::test]
    async fn own_pages_and_other_programs_are_allowed() {
        for headers in [
            &[][..],
            &[("host", "127.0.0.1:8790")],
            &[("host", "localhost:8790"), ("sec-fetch-site", "none")],
            &[
                ("host", "localhost:8790"),
                ("origin", "http://localhost:8790"),
                ("sec-fetch-site", "same-origin"),
            ],
            &[("host", "[::1]:8790"), ("origin", "http://[::1]:8790")],
            &[
                ("host", "app.localhost"),
                ("origin", "http://app.localhost"),
            ],
            &[
                ("host", "my-pc.example.ts.net"),
                ("origin", "https://my-pc.example.ts.net"),
                ("sec-fetch-site", "same-origin"),
            ],
        ] {
            assert!(is_allowed(LOCAL, headers).await, "{headers:?}");
            assert!(is_allowed(NETWORK, headers).await, "{headers:?}");
        }
    }

    #[tokio::test]
    async fn other_websites_are_refused() {
        for headers in [
            &[("host", "localhost:8790"), ("sec-fetch-site", "cross-site")][..],
            // Another server on the same computer.
            &[("host", "localhost:8790"), ("sec-fetch-site", "same-site")],
            &[
                ("host", "localhost:8790"),
                ("origin", "http://localhost:3000"),
            ],
            &[("host", "localhost:8790"), ("origin", "https://evil.test")],
            &[("host", "localhost:8790"), ("origin", "null")],
            &[
                ("host", "localhost:8790"),
                ("origin", "http://localhost:8790"),
                ("origin", "https://evil.test"),
            ],
            // The name of a website that points to this computer.
            &[
                ("host", "evil.test:8790"),
                ("origin", "http://evil.test:8790"),
            ],
            &[("host", "evil.test")],
            &[("host", "localhost.evil.test")],
            &[("host", "127.0.0.1.evil.test")],
        ] {
            assert!(!is_allowed(LOCAL, headers).await, "{headers:?}");
            assert!(!is_allowed(NETWORK, headers).await, "{headers:?}");
        }
    }

    #[tokio::test]
    async fn a_forwarded_name_only_counts_with_encryption() {
        // Whoever runs a public network can answer for this name, but only without encryption.
        let headers = [
            ("host", "evil.example.ts.net:8790"),
            ("origin", "http://evil.example.ts.net:8790"),
        ];
        assert!(!is_allowed(LOCAL, &headers).await);
        assert!(!is_allowed(LOCAL, &headers[..1]).await);
    }

    #[tokio::test]
    async fn names_in_the_home_network_need_a_server_that_is_open_to_it() {
        for host in [
            "192.168.1.7:8790",
            "my-pc:8790",
            "my-pc.local",
            "MY-PC.LAN:80",
        ] {
            assert!(!is_allowed(LOCAL, &[("host", host)]).await, "{host}");
            assert!(is_allowed(NETWORK, &[("host", host)]).await, "{host}");
        }
    }

    #[test]
    fn a_development_page_has_a_complete_address() {
        let address = LOCAL.parse().expect("address");
        for (origin, is_valid) in [
            ("http://localhost:5173", true),
            ("https://my-pc.local/", true),
            // Every website can send requests with this origin.
            ("null", false),
            ("", false),
            ("localhost:5173", false),
            ("http://", false),
            ("http://*", false),
            ("http://localhost:5173/page", false),
            ("http://user@localhost:5173", false),
        ] {
            let guard = OriginGuard::new(address).allow_origin(origin);
            assert_eq!(guard.dev_origins.len(), usize::from(is_valid), "{origin}");
        }
    }

    #[tokio::test]
    async fn a_development_page_gets_permission_from_the_browser() {
        let headers = [
            ("host", "localhost:8790"),
            ("origin", "http://localhost:5173"),
            ("sec-fetch-site", "same-site"),
        ];
        for (method, status) in [
            (Method::OPTIONS, StatusCode::NO_CONTENT),
            (Method::POST, StatusCode::OK),
        ] {
            let response = send(LOCAL, method, &headers).await;
            assert_eq!(response.status(), status);
            let allowed = &response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN];
            assert_eq!(allowed, "http://localhost:5173");
        }
        let response = send(LOCAL, Method::POST, &[]).await;
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }
}
