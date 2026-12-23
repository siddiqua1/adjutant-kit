//! Limits how often the same sender can send something.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

use crate::lock;

/// Senders to remember before looking for ones that can be forgotten.
const PURGE_AT: usize = 1_024;
const MINUTE: Duration = Duration::from_secs(60);

/// Allows a number of requests per minute for each sender.
///
/// They may all come at once. After that, one more is allowed each time its share of a minute
/// has passed.
#[derive(Debug)]
pub(crate) struct RateLimiter {
    /// Time that each request costs.
    cost: Duration,
    senders: Mutex<Senders>,
    hasher: RandomState,
}

#[derive(Debug)]
struct Senders {
    /// When each sender has a full minute's worth of requests again.
    ///
    /// The key is a hash that only this process can calculate, so there are no addresses even in
    /// a memory dump.
    full_at: HashMap<u64, Instant>,
    purge_at: usize,
}

impl RateLimiter {
    pub(crate) fn new(requests_per_minute: u32) -> Self {
        Self {
            cost: MINUTE / requests_per_minute.max(1),
            senders: Mutex::new(Senders {
                full_at: HashMap::new(),
                purge_at: PURGE_AT,
            }),
            hasher: RandomState::new(),
        }
    }

    /// Returns whether the sender may send another request. Unknown senders count as one.
    pub(crate) fn allow(&self, sender: Option<IpAddr>, now: Instant) -> bool {
        let key = self.hasher.hash_one(sender.map(network));
        let mut senders = lock(&self.senders);
        if senders.full_at.len() >= senders.purge_at {
            senders.full_at.retain(|_, full_at| *full_at > now);
            senders.purge_at = PURGE_AT.max(senders.full_at.len() * 2);
        }
        let full_at = senders.full_at.entry(key).or_insert(now);
        let next = (*full_at).max(now) + self.cost;
        let is_allowed = next.duration_since(now) <= MINUTE;
        if is_allowed {
            *full_at = next;
        }
        is_allowed
    }
}

/// Returns what one sender can hardly change. Homes get billions of IPv6 addresses at once.
fn network(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let [a, b, c, d, ..] = address.segments();
            IpAddr::from([a, b, c, d, 0, 0, 0, 0])
        }
        address @ IpAddr::V4(_) => address,
    }
}

/// Finds out who sent a request that came through `trusted_proxies` reverse proxies.
///
/// Every proxy adds the address that it sees to the end of `X-Forwarded-For`. The sender can put
/// anything at the start, so only the entries that our own proxies added count.
pub(crate) fn sender(
    headers: &HeaderMap,
    peer: Option<SocketAddr>,
    trusted_proxies: usize,
) -> Option<IpAddr> {
    let peer = peer.map(|peer| peer.ip());
    let Some(skipped) = trusted_proxies.checked_sub(1) else {
        return peer;
    };
    let forwarded = headers.get_all("x-forwarded-for").iter();
    let forwarded = forwarded.filter_map(|value| value.to_str().ok());
    let entries: Vec<&str> = forwarded.flat_map(|value| value.split(',')).collect();
    let entry = entries.iter().rev().nth(skipped);
    entry.and_then(|entry| parse_address(entry)).or(peer)
}

/// Some proxies add the port to the address.
fn parse_address(text: &str) -> Option<IpAddr> {
    let text = text.trim();
    let with_port = || text.parse().ok().map(|address: SocketAddr| address.ip());
    text.parse().ok().or_else(with_port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minute_has_only_so_many_requests() {
        let limiter = RateLimiter::new(3);
        let start = Instant::now();
        let allow = |sender, seconds| limiter.allow(sender, start + Duration::from_secs(seconds));
        let [first, second] = [1, 2].map(|id| Some(IpAddr::from([192, 0, 2, id])));
        let five = [(); 5].map(|()| allow(first, 0));
        assert_eq!(five, [true, true, true, false, false]);
        assert!(allow(second, 0), "others are not affected");
        assert!(!allow(first, 19));
        assert!(allow(first, 20), "refused requests cost nothing");
        assert!(!allow(first, 21));
        for sender in [first, None] {
            let four = [(); 4].map(|()| allow(sender, 100));
            assert_eq!(four, [true, true, true, false]);
        }
    }

    #[test]
    fn changing_the_address_within_a_network_does_not_help() {
        let limiter = RateLimiter::new(1);
        let now = Instant::now();
        let allow = |text: &str| limiter.allow(Some(text.parse().expect("address")), now);
        assert!(allow("2001:db8:0:1::1"));
        assert!(!allow("2001:db8:0:1:ffff::2"));
        assert!(allow("2001:db8:0:2::1"));
        assert!(allow("192.0.2.1"));
        assert!(
            !allow("::ffff:192.0.2.1"),
            "the same address in another form"
        );
    }

    #[test]
    fn idle_senders_are_forgotten() {
        let limiter = RateLimiter::new(60);
        let start = Instant::now();
        let addresses = |count: u32| (0..count).map(|id| Some(IpAddr::from(id.to_be_bytes())));
        for sender in addresses(5_000) {
            assert!(limiter.allow(sender, start));
        }
        // All of them are still active, so nothing can be forgotten.
        assert_eq!(lock(&limiter.senders).full_at.len(), 5_000);
        for sender in addresses(5_000) {
            limiter.allow(sender, start + MINUTE);
        }
        let later = start + MINUTE * 3;
        lock(&limiter.senders).purge_at = PURGE_AT;
        limiter.allow(None, later);
        assert_eq!(lock(&limiter.senders).full_at.len(), 1);
    }

    #[test]
    fn only_our_own_proxies_are_believed() {
        let peer = Some("10.0.0.1:5000".parse().expect("address"));
        let sender = |headers: &[(&'static str, &str)], proxies| {
            let headers = headers.iter().map(|(name, value)| {
                let name = axum::http::HeaderName::from_static(name);
                (name, value.parse().expect("header"))
            });
            sender(&headers.collect(), peer, proxies)
                .expect("known")
                .to_string()
        };
        let forged = [
            ("x-forwarded-for", "198.51.100.1, 192.0.2.7"),
            // Many proxies pass this on without a change.
            ("x-real-ip", "198.51.100.2"),
        ];
        assert_eq!(sender(&forged, 0), "10.0.0.1");
        assert_eq!(sender(&forged, 1), "192.0.2.7");
        assert_eq!(sender(&forged, 2), "198.51.100.1");
        // This request did not come through three proxies.
        assert_eq!(sender(&forged, 3), "10.0.0.1");
        assert_eq!(sender(&[], 1), "10.0.0.1");
        assert_eq!(sender(&[("x-forwarded-for", "unknown")], 1), "10.0.0.1");
        let lines = [
            ("x-forwarded-for", "192.0.2.7"),
            ("x-forwarded-for", "[2001:db8::1]:80"),
        ];
        assert_eq!(sender(&lines, 1), "2001:db8::1");
        assert_eq!(sender(&lines, 2), "192.0.2.7");
        assert_eq!(
            sender(&[("x-forwarded-for", "192.0.2.7:1234")], 1),
            "192.0.2.7"
        );
    }
}
