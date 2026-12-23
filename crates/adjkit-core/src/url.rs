//! Addresses of servers.

use std::net::IpAddr;

/// Returns whether nobody on the way to a server can read or change what is sent.
///
/// That is the case for `https://`, and for `http://` if the server is on this computer, such as
/// `http://localhost:8790`.
#[must_use]
pub fn is_secure_url(url: &str) -> bool {
    if !url.bytes().all(|byte| byte.is_ascii_graphic()) {
        return false;
    }
    if let Some(rest) = url.strip_prefix("https://") {
        return rest.starts_with(|first: char| first.is_ascii_alphanumeric() || first == '[');
    }
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let server = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match server.rsplit_once(':') {
        // Anything but a port could be a trick: `localhost:80@example.com` is `example.com`.
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => server,
    };
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

#[cfg(test)]
mod tests {
    use super::is_secure_url;

    #[test]
    fn only_this_computer_may_do_without_encryption() {
        for url in [
            "https://releases.example.com",
            "https://192.0.2.7:8443/path?query",
            "https://[2001:db8::7]/",
            "http://localhost",
            "http://localhost:8790/",
            "http://127.0.0.1:80/path",
            "http://127.8.9.10?query",
            "http://[::1]",
            "http://[::1]:8790#part",
        ] {
            assert!(is_secure_url(url), "{url}");
        }
        for url in [
            "",
            "localhost",
            "https://",
            "https:///path",
            "https://exam ple.com",
            "ftp://localhost",
            "file:///data",
            "http://",
            "http://example.com",
            "http://192.0.2.7",
            "http://0.0.0.0:8790",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "http://localhost@example.com",
            "http://localhost:80@example.com",
            r"http://localhost\@example.com",
            r"http://example.com\localhost",
            "http://example.com#@localhost",
            "http://example.com/http://localhost",
        ] {
            assert!(!is_secure_url(url), "{url}");
        }
    }
}
