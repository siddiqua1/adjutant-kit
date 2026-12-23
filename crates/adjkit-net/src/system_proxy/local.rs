//! Proxies and scripts that a program on this computer offers. They are gone when it ends.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use super::{ProxySetting, ProxySettings, SettingValue, SystemProxyTarget};

/// Returns whether `value` leads to a program on this computer that does not run any more.
///
/// Also true for `own`, the target of this application. It still runs, but not for long when the
/// old settings come back.
pub(super) fn is_dead(
    settings: &dyn ProxySettings,
    setting: ProxySetting,
    value: Option<&SettingValue>,
    own: Option<&SystemProxyTarget>,
) -> bool {
    let Some(SettingValue::Text(value)) = value else {
        return false;
    };
    let own_addresses = match own {
        Some(SystemProxyTarget::Pac { url }) if url == value => return true,
        Some(SystemProxyTarget::Pac { url }) => on_this_computer(url),
        Some(SystemProxyTarget::AllTraffic { proxy }) => vec![*proxy],
        None => Vec::new(),
    };
    let is_dead = |address: &str| {
        let addresses = on_this_computer(address);
        let is_ours = addresses.iter().any(|one| own_addresses.contains(one));
        let answers = || addresses.iter().any(|one| settings.answers(*one));
        !addresses.is_empty() && (is_ours || !answers())
    };
    match setting {
        ProxySetting::AutoConfigUrl => is_dead(value),
        // One address, or a list such as `http=127.0.0.1:8080;https=127.0.0.1:8080`.
        _ => value.split([';', ' ']).any(|entry| {
            let address = entry.split_once('=').map_or(entry, |(_, address)| address);
            is_dead(address)
        }),
    }
}

/// Returns where to find `[scheme://][user@]host[:port][/path]` if that is on this computer.
///
/// The name `localhost` can mean two addresses, and a program may use only one of them.
fn on_this_computer(address: &str) -> Vec<SocketAddr> {
    let (scheme, address) = address.split_once("://").unwrap_or(("http", address));
    let address = address.split(['/', '?', '#']).next().unwrap_or_default();
    let address = address.rsplit_once('@').map_or(address, |(_, host)| host);
    if let Ok(address) = address.parse::<SocketAddr>() {
        return of_loopback(address.ip(), address.port());
    }
    let (host, port) = match address.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (host, port.parse().ok()),
        _ => (address.trim_matches(['[', ']']), None),
    };
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let port = port.unwrap_or(default_port);
    if host.eq_ignore_ascii_case("localhost") {
        let both: [IpAddr; 2] = [Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()];
        return both.map(|ip| (ip, port).into()).to_vec();
    }
    host.parse()
        .map_or_else(|_| Vec::new(), |ip| of_loopback(ip, port))
}

fn of_loopback(ip: IpAddr, port: u16) -> Vec<SocketAddr> {
    let ip = ip.to_canonical();
    let address = ip.is_loopback().then(|| SocketAddr::new(ip, port));
    address.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_of_this_computer_are_recognized() {
        for (address, expected) in [
            ("127.0.0.1:8888", "127.0.0.1:8888"),
            ("127.8.9.1:1", "127.8.9.1:1"),
            ("http://127.0.0.1:8888", "127.0.0.1:8888"),
            (
                "http://127.0.0.1:8888/proxy.pac?a=b;c@d:1",
                "127.0.0.1:8888",
            ),
            ("http://user:pass@127.0.0.1:8888/x", "127.0.0.1:8888"),
            ("127.0.0.1", "127.0.0.1:80"),
            ("HTTPS://127.0.0.1/proxy.pac", "127.0.0.1:443"),
            ("[::1]:8888", "[::1]:8888"),
            ("http://[::1]/proxy.pac", "[::1]:80"),
            ("::1", "[::1]:80"),
            ("[::ffff:127.0.0.1]:8888", "127.0.0.1:8888"),
            ("localhost:8888", "127.0.0.1:8888 [::1]:8888"),
            ("http://LocalHost/proxy.pac", "127.0.0.1:80 [::1]:80"),
            ("proxy.example.test:8888", ""),
            ("http://localhost.example.test:8888/proxy.pac", ""),
            ("http://127.0.0.1@example.test/proxy.pac", ""),
            ("192.0.2.7:8888", ""),
            ("[2001:db8::1]:8888", ""),
            ("file://C:/proxy.pac", ""),
            ("http://", ""),
            ("", ""),
        ] {
            let found = on_this_computer(address);
            let found: Vec<_> = found.iter().map(SocketAddr::to_string).collect();
            assert_eq!(found.join(" "), expected, "{address}");
        }
    }
}
