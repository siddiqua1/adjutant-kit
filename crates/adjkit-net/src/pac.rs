//! Rules for which hosts the proxy handles, and the PAC script that sends only those hosts to it.
//!
//! A PAC script is a small JavaScript file that tells a browser or operating system which proxy
//! to use for which host.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard};

use adjkit_core::PluginId;
use tokio::sync::watch;

/// Content type of a PAC script.
pub const PAC_CONTENT_TYPE: &str = "application/x-ns-proxy-autoconfig";

/// Why a host rule was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostRuleError {
    /// The text is not a host name or IP address.
    ///
    /// Names with other than ASCII letters have to be given in their `xn--` form.
    #[error("`{0}` is not a host name")]
    InvalidHost(String),
    /// A suffix rule for a whole top-level domain, or for an IP address.
    #[error("a suffix rule needs a domain with at least two parts, not `{0}`")]
    TooBroad(String),
}

/// Names one host, or a domain with everything below it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostRule {
    host: String,
    with_subdomains: bool,
}

impl HostRule {
    /// Matches this host only.
    pub fn exact(host: &str) -> Result<Self, HostRuleError> {
        Ok(Self {
            host: normalize_host(host)
                .ok_or_else(|| HostRuleError::InvalidHost(host.to_owned()))?,
            with_subdomains: false,
        })
    }

    /// Matches this domain and all its subdomains. A leading dot is ignored.
    pub fn suffix(domain: &str) -> Result<Self, HostRuleError> {
        let rule = Self::exact(domain.trim().trim_start_matches('.'))?;
        // `com` would decrypt half the internet, which nobody does on purpose.
        if !rule.host.contains('.') || rule.host.parse::<IpAddr>().is_ok() {
            return Err(HostRuleError::TooBroad(domain.to_owned()));
        }
        Ok(Self {
            with_subdomains: true,
            ..rule
        })
    }

    /// Matches the host in a URL only, for example a server address found in a response.
    pub fn from_url(url: &str) -> Result<Self, HostRuleError> {
        let url = url.trim();
        let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
        let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        Self::exact(host)
    }

    fn matches(&self, normalized: &str) -> bool {
        match normalized.strip_suffix(self.host.as_str()) {
            Some("") => true,
            Some(before) => self.with_subdomains && before.ends_with('.'),
            None => false,
        }
    }

    /// Returns a JavaScript condition for the variable `host`.
    ///
    /// Nothing needs escaping, because a normalized host has no quotes, backslashes, or line
    /// breaks. Windows runs these scripts with an old engine, so newer functions such as
    /// `endsWith` would break them.
    fn condition(&self) -> String {
        let host = &self.host;
        if self.with_subdomains {
            format!("host == \"{host}\" || dnsDomainIs(host, \".{host}\")")
        } else {
            format!("host == \"{host}\"")
        }
    }
}

/// The hosts that the proxy may decrypt, contributed by any number of plugins.
///
/// Clones share the same rules. Changes take effect with the next connection. One that is already
/// decrypted stays so, but requests to removed hosts are no longer captured.
#[derive(Debug, Clone, Default)]
pub struct PacHostRegistry {
    shared: Arc<Shared>,
}

#[derive(Debug, Default)]
struct Shared {
    rules: RwLock<Rules>,
    script_changed: watch::Sender<()>,
}

type Rules = BTreeMap<PluginId, BTreeSet<HostRule>>;

impl PacHostRegistry {
    /// Creates a registry without rules.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a rule for a plugin. Several plugins can have the same rule.
    pub fn add(&self, owner: &PluginId, rule: HostRule) {
        self.change(|rules| {
            rules.entry(owner.clone()).or_default().insert(rule);
        });
    }

    /// Removes a rule of a plugin. Other plugins keep theirs.
    pub fn remove(&self, owner: &PluginId, rule: &HostRule) {
        self.change(|rules| {
            if let Some(rules) = rules.get_mut(owner) {
                rules.remove(rule);
            }
        });
    }

    /// Removes all rules of a plugin, for example when it is disabled.
    pub fn withdraw(&self, owner: &PluginId) {
        self.change(|rules| {
            rules.remove(owner);
        });
    }

    /// Returns a receiver that is notified when the PAC script has changed.
    ///
    /// Windows keeps a copy of the script. Whoever sets the system proxy has to call
    /// [`SystemProxyGuard::announce`](crate::system_proxy::SystemProxyGuard::announce) then.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.shared.script_changed.subscribe()
    }

    /// Returns whether a rule covers `host`. A port is ignored.
    #[must_use]
    pub fn contains(&self, host: &str) -> bool {
        normalize_host(host).is_some_and(|host| {
            self.rules()
                .values()
                .flatten()
                .any(|rule| rule.matches(&host))
        })
    }

    /// Returns a script that sends the registered hosts to `proxy` and everything else directly
    /// to its destination.
    ///
    /// When the proxy does not answer, the registered hosts are reached directly as well.
    #[must_use]
    pub fn pac_script(&self, proxy: SocketAddr) -> String {
        self.pac_script_for(&proxy.to_string())
    }

    /// `proxy` has to be a valid address with port, because it is not escaped.
    pub(crate) fn pac_script_for(&self, proxy: &str) -> String {
        let rules = effective(&self.rules());
        let mut script = String::from(
            "function FindProxyForURL(url, host) {\n    \
             host = host.toLowerCase().replace(/^\\[|\\]$|\\.$/g, \"\");\n",
        );
        for rule in rules {
            // Writing to a string cannot fail.
            let _ = writeln!(
                script,
                "    if ({}) return \"PROXY {proxy}; DIRECT\";",
                rule.condition()
            );
        }
        script.push_str("    return \"DIRECT\";\n}\n");
        script
    }

    fn rules(&self) -> RwLockReadGuard<'_, Rules> {
        self.shared
            .rules
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Rules)) {
        let mut rules = self
            .shared
            .rules
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        let before = effective(&rules);
        change(&mut rules);
        let has_changed = effective(&rules) != before;
        drop(rules);
        // Making all programs load the script again has a cost, so only when it is different.
        if has_changed {
            self.shared.script_changed.send_replace(());
        }
    }
}

fn effective(rules: &Rules) -> BTreeSet<HostRule> {
    rules.values().flatten().cloned().collect()
}

/// Returns the host in lowercase without port, brackets, and trailing dots.
///
/// Returns `None` for anything that is not a plain host name or IP address. The PAC script and
/// the certificates rely on that.
pub(crate) fn normalize_host(host: &str) -> Option<String> {
    let host = host.trim();
    if let Some(after_bracket) = host.strip_prefix('[') {
        let (address, port) = after_bracket.split_once(']')?;
        return (port.is_empty() || is_port(port.strip_prefix(':')?))
            .then(|| address.parse::<Ipv6Addr>().ok())?
            .map(|address| address.to_string());
    }
    if let Ok(address) = host.parse::<Ipv6Addr>() {
        return Some(address.to_string());
    }
    let name = match host.split_once(':') {
        Some((name, port)) if is_port(port) => name,
        Some(_) => return None,
        None => host,
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    let is_valid = name.len() <= 253 && name.split('.').all(is_label);
    is_valid.then_some(name)
}

fn is_port(text: &str) -> bool {
    // `parse` alone would accept `+80`.
    text.bytes().all(|byte| byte.is_ascii_digit()) && text.parse::<u16>().is_ok()
}

fn is_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(id: &str) -> PluginId {
        PluginId::new(id).unwrap()
    }

    #[test]
    fn hosts_are_compared_in_one_form() {
        for (input, expected) in [
            ("API.Example.Test", "api.example.test"),
            (" api.example.test.:443 ", "api.example.test"),
            ("127.0.0.1:8080", "127.0.0.1"),
            ("[::1]:443", "::1"),
            ("[0:0::1]", "::1"),
            ("::1", "::1"),
            ("my_host", "my_host"),
        ] {
            assert_eq!(normalize_host(input).as_deref(), Some(expected), "{input}");
        }
        for input in [
            "",
            ".",
            "a..b",
            "a b",
            "a/b",
            "a\\b",
            "a\"b",
            "a\nb",
            "a'b",
            "a:b",
            "a:+80",
            "a:99999",
            "[::1",
            "[::1]x",
            "[api.example.test]",
            "ex\u{e4}mple.test",
            &"a".repeat(64),
            &"a.".repeat(130),
        ] {
            assert_eq!(normalize_host(input), None, "{input}");
        }
    }

    #[test]
    fn suffix_rules_stop_at_label_borders() {
        let registry = PacHostRegistry::new();
        let owner = plugin("example-plugin");
        registry.add(&owner, HostRule::suffix(".Example.Test").unwrap());
        registry.add(&owner, HostRule::exact("status.sample.test").unwrap());

        assert!(registry.contains("example.test"));
        assert!(registry.contains("a.b.EXAMPLE.test:443"));
        assert!(!registry.contains("badexample.test"));
        assert!(!registry.contains("example.test.evil.test"));
        assert!(registry.contains("status.sample.test"));
        assert!(!registry.contains("x.status.sample.test"));
        assert!(!registry.contains("not a host"));
    }

    #[test]
    fn suffix_rules_cannot_cover_everything() {
        for domain in ["test", ".com", "127.0.0.1", "::1"] {
            assert_eq!(
                HostRule::suffix(domain),
                Err(HostRuleError::TooBroad(domain.to_owned()))
            );
        }
        assert!(matches!(
            HostRule::suffix(""),
            Err(HostRuleError::InvalidHost(_))
        ));
    }

    #[test]
    fn a_rule_can_come_from_a_url() {
        for url in [
            "https://api.example.test/v1?next=https://other.test/",
            "http://user:pass@API.example.test:8443#top",
            "api.example.test",
        ] {
            assert_eq!(
                HostRule::from_url(url),
                HostRule::exact("api.example.test"),
                "{url}"
            );
        }
        assert!(HostRule::from_url("https:///path").is_err());
        assert!(HostRule::from_url("").is_err());
    }

    #[test]
    fn a_shared_rule_stays_until_its_last_owner_leaves() {
        let registry = PacHostRegistry::new();
        let mut changes = registry.subscribe();
        let mut has_changed = || {
            let has_changed = changes.has_changed().unwrap();
            changes.mark_unchanged();
            has_changed
        };
        let (first, second) = (plugin("first-plugin"), plugin("second-plugin"));
        let rule = HostRule::exact("api.example.test").unwrap();

        registry.add(&first, rule.clone());
        assert!(has_changed());
        registry.add(&first, rule.clone());
        registry.add(&second, rule.clone());
        registry.withdraw(&first);
        registry.remove(&first, &rule);
        assert!(!has_changed());
        assert!(registry.contains("api.example.test"));

        registry.remove(&second, &rule);
        assert!(has_changed());
        assert!(!registry.contains("api.example.test"));
        registry.withdraw(&second);
        assert!(!has_changed());
    }

    #[test]
    fn the_script_lists_the_rules_and_falls_back_to_direct() {
        let registry = PacHostRegistry::new();
        let proxy = SocketAddr::from(([127, 0, 0, 1], 8080));
        assert!(!registry.pac_script(proxy).contains("PROXY"));

        registry.add(
            &plugin("example-plugin"),
            HostRule::exact("api.example.test").unwrap(),
        );
        registry.add(
            &plugin("other-plugin"),
            HostRule::suffix("sample.test").unwrap(),
        );
        assert_eq!(
            registry.pac_script(proxy),
            "function FindProxyForURL(url, host) {\n    \
             host = host.toLowerCase().replace(/^\\[|\\]$|\\.$/g, \"\");\n    \
             if (host == \"api.example.test\") \
             return \"PROXY 127.0.0.1:8080; DIRECT\";\n    \
             if (host == \"sample.test\" || dnsDomainIs(host, \".sample.test\")) \
             return \"PROXY 127.0.0.1:8080; DIRECT\";\n    \
             return \"DIRECT\";\n}\n"
        );
    }
}
