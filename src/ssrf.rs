use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use reqwest::Url;
use tracing::warn;

use crate::app::{AppState, insert_capped};
use crate::error::AitError;
use crate::middleware::CACHE_TTL;

enum SsrfDeny {
    NoHost,
    DnsFailed(String),
    Blocked,
}

/// Shared lookup + IP check. Returns the verified IP set so callers can pin
/// the outgoing connection to it (see [`pinned_client`]).
/// Logs the block on [`SsrfDeny::Blocked`].
async fn resolve_and_check(
    url: &Url,
    allowed_cidrs: &[String],
    dns_cache: &Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
    provider_name: &str,
    max_entries: usize,
) -> Result<Vec<IpAddr>, SsrfDeny> {
    let host = url.host_str().ok_or(SsrfDeny::NoHost)?;
    // `Url::host_str` renders IPv6 literals with brackets, and `lookup_host`
    // reads a bracketed string as a host name and fails, so no IPv6 upstream
    // could ever be configured. `pinned_client` expects the same bare form,
    // which keeps both on one cache key.
    let host = host.trim_start_matches('[').trim_end_matches(']');

    let ips = resolve_with_cache(host, dns_cache)
        .await
        .map_err(SsrfDeny::DnsFailed)?;

    for ip in &ips {
        if !is_allowed(ip, allowed_cidrs) {
            warn!(
                "[ssrf] blocked request to provider '{}' — {} resolves to private IP {}",
                provider_name, host, ip
            );
            return Err(SsrfDeny::Blocked);
        }
    }

    // Cached only once the addresses passed the check: caching the rejected
    // set would keep denying this host for the whole TTL after DNS was
    // corrected to a public address. A rejected host is re-resolved on the
    // next request instead, which fails closed again while it points inward.
    //
    // The deadline is re-armed only when this request actually resolved.
    // Refreshing it on a cache hit would keep an active host's entry below the
    // TTL forever, and since `pinned_client` pins DNS to exactly these
    // addresses, a provider that moved would stay unreachable until the
    // process restarted.
    let stale = dns_cache
        .get(host)
        .map(|entry| entry.1.elapsed() >= CACHE_TTL)
        .unwrap_or(true);
    if stale {
        insert_capped(dns_cache, host, (ips.clone(), Instant::now()), max_entries);
    }

    Ok(ips)
}

/// Pre-request SSRF check: opaque 502 on failure (proxy path). Returns the
/// verified IP set for connection pinning via [`pinned_client`].
pub(crate) async fn check_ssrf(
    url: &Url,
    allowed_cidrs: &[String],
    dns_cache: &Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
    provider_name: &str,
    max_entries: usize,
) -> Result<Vec<IpAddr>, (axum::http::StatusCode, axum::Json<AitError>)> {
    resolve_and_check(url, allowed_cidrs, dns_cache, provider_name, max_entries)
        .await
        .map_err(|_| AitError::upstream_error(502, "upstream request failed").into_response())
}

/// SSRF check for provider create/update: 400 with descriptive message.
pub(crate) async fn check_ssrf_config(
    url: &Url,
    allowed_cidrs: &[String],
    dns_cache: &Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
    provider_name: &str,
    max_entries: usize,
) -> Result<(), AitError> {
    match resolve_and_check(url, allowed_cidrs, dns_cache, provider_name, max_entries).await {
        Ok(_) => Ok(()),
        Err(SsrfDeny::NoHost) => Err(AitError::bad_request("base_url must include a host")),
        Err(SsrfDeny::DnsFailed(e)) => {
            warn!("[ssrf] config check DNS error: {}", e);
            Err(AitError::bad_request("base_url host could not be resolved"))
        }
        Err(SsrfDeny::Blocked) => Err(AitError::bad_request(
            "base_url resolves to a blocked address",
        )),
    }
}

/// Return a client whose DNS for `url.host` is pinned to `verified_ips`.
///
/// [`check_ssrf`] validates the IPs the host resolves to, but reqwest would
/// resolve DNS again when actually connecting — a window an attacker with DNS
/// control can abuse (DNS rebinding). Pinning the client to the verified set
/// closes that window. Clients are cached per `host:port` plus the verified
/// address set, and rebuilt once the cache entry ages past `CACHE_TTL`,
/// mirroring the DNS cache lifetime.
pub(crate) fn pinned_client(
    state: &AppState,
    url: &Url,
    verified_ips: &[IpAddr],
) -> Result<reqwest::Client, (axum::http::StatusCode, axum::Json<AitError>)> {
    let opaque_error = || AitError::upstream_error(502, "upstream request failed").into_response();

    let host = url.host_str().ok_or_else(opaque_error)?;
    let port = url.port_or_known_default().unwrap_or(80);
    // Url::host_str renders IPv6 hosts with brackets; reqwest's resolve
    // matches the bare address form.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    // The key carries the verified address set: a client built for the
    // addresses an earlier request checked would connect to hosts this one
    // never validated, so a DNS change must miss. Sorted, because lookup
    // order varies between resolutions of the same name.
    let mut pinned_ips = verified_ips.to_vec();
    pinned_ips.sort_unstable();
    let pinned_ips = pinned_ips
        .iter()
        .map(IpAddr::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let cache_key = format!("{host}:{port}:{pinned_ips}");

    // Reuse while fresh; drop the guard before any later insert on the same
    // map (parking_lot RwLock is not reentrant).
    if let Some(entry) = state.pinned_clients.get(&cache_key) {
        if entry.1.elapsed() < CACHE_TTL {
            let client = entry.0.clone();
            drop(entry);
            return Ok(client);
        }
        drop(entry);
    }

    if verified_ips.is_empty() {
        // A pinned client without verified addresses would silently fall back
        // to real DNS at connect time, defeating the SSRF check.
        return Err(opaque_error());
    }

    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(state.config.proxy.connect_timeout_secs))
        .tcp_keepalive(Some(Duration::from_secs(60)));
    for ip in verified_ips {
        builder = builder.resolve(host, SocketAddr::new(*ip, port));
    }
    let client = builder.build().map_err(|e| {
        warn!("[ssrf] pinned client build failed: {e}");
        opaque_error()
    })?;

    // Each entry owns a connection pool, so this cache is capped like the
    // others rather than left to grow until the periodic cleanup reaps it.
    insert_capped(
        &state.pinned_clients,
        &cache_key,
        (client.clone(), Instant::now()),
        state.config.server.cache_max_entries as usize,
    );
    Ok(client)
}

/// Drop the pinned clients cached for `host`.
///
/// A provider edit only invalidates the host it named; every other provider
/// keeps its pooled connections. Entries for a host that stops being used are
/// reaped by the periodic cleanup (see `spawn_caches_cleanup`).
pub(crate) fn evict_pinned_clients(state: &AppState, host: &str) {
    // `Url::host_str` renders IPv6 literals with brackets, and `pinned_client`
    // builds its key from the bare form.
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let prefix = format!("{host}:");
    state
        .pinned_clients
        .retain(|key, _| !key.starts_with(&prefix));
}

/// Resolve `host`, serving the DNS cache while it is fresh. Callers decide
/// whether the result is worth caching — see [`resolve_and_check`].
async fn resolve_with_cache(
    host: &str,
    cache: &Arc<DashMap<String, (Vec<IpAddr>, Instant)>>,
) -> Result<Vec<IpAddr>, String> {
    if let Some(entry) = cache.get(host)
        && entry.1.elapsed() < CACHE_TTL
    {
        return Ok(entry.0.clone());
    }

    let ips: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| format!("DNS lookup failed: {}", e))?
        .map(|addr| addr.ip())
        .collect();

    Ok(ips)
}

fn is_allowed(ip: &IpAddr, allowed_cidrs: &[String]) -> bool {
    let ip = normalize_ip(ip);
    for cidr in allowed_cidrs {
        if ip_in_cidr(&ip, cidr) {
            return true;
        }
    }
    !is_blocked_ip(&ip)
}

/// Canonicalize IPv6 forms that embed an IPv4 address into plain IPv4, so
/// blocked/CIDR checks see the address the connection actually reaches.
///
/// RFC 4291 IPv4-mapped `::ffff:a.b.c.d` and the deprecated IPv4-compatible
/// `::a.b.c.d` are both covered by [`Ipv6Addr::to_ipv4`]; the latter matters
/// because `::` maps to `0.0.0.0` and connecting to the unspecified address
/// reaches loopback on Linux. RFC 6052 NAT64 `64:ff9b::/96` and 6to4
/// `2002::/16` (RFC 3056) are decoded by hand below.
fn normalize_ip(ip: &IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => *ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return IpAddr::V4(v4);
            }
            let s = v6.segments();
            if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 {
                return IpAddr::V4(Ipv4Addr::new(
                    (s[6] >> 8) as u8,
                    (s[6] & 0xff) as u8,
                    (s[7] >> 8) as u8,
                    (s[7] & 0xff) as u8,
                ));
            }
            // 6to4 (RFC 3056): the embedded IPv4 sits in the 32 bits after
            // the prefix, which `to_ipv4` does not cover.
            if s[0] == 0x2002 {
                return IpAddr::V4(Ipv4Addr::new(
                    (s[1] >> 8) as u8,
                    (s[1] & 0xff) as u8,
                    (s[2] >> 8) as u8,
                    (s[2] & 0xff) as u8,
                ));
            }
            IpAddr::V6(*v6)
        }
    }
}

fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_blocked_v4(ip),
        IpAddr::V6(ip) => is_blocked_v6(ip),
    }
}

/// IPv4 blocks an upstream must not reach, as `(prefix, prefix_len)`.
///
/// Table-driven rather than a `match` on the leading octet: the special-use
/// registry contains entries a leading-octet match cannot express (a /15, a
/// /24 inside an otherwise public /16), and every one it missed was a hole.
///
/// Addresses reach this list already canonicalized by [`normalize_ip`], so an
/// IPv4-mapped (`::ffff:`) or 6to4 (`2002:`) peer is checked as IPv4.
const BLOCKED_V4: &[(Ipv4Addr, u8)] = &[
    (Ipv4Addr::new(0, 0, 0, 0), 8),      // "this network" (RFC 1122)
    (Ipv4Addr::new(10, 0, 0, 0), 8),     // private (RFC 1918)
    (Ipv4Addr::new(100, 64, 0, 0), 10),  // carrier NAT (RFC 6598)
    (Ipv4Addr::new(127, 0, 0, 0), 8),    // loopback
    (Ipv4Addr::new(169, 254, 0, 0), 16), // link-local
    (Ipv4Addr::new(172, 16, 0, 0), 12),  // private (RFC 1918)
    (Ipv4Addr::new(192, 0, 0, 0), 24),   // IETF protocol assignments
    (Ipv4Addr::new(192, 88, 99, 0), 24), // 6to4 relay anycast (RFC 7526)
    (Ipv4Addr::new(192, 168, 0, 0), 16), // private (RFC 1918)
    (Ipv4Addr::new(198, 18, 0, 0), 15),  // benchmarking (RFC 2544)
    (Ipv4Addr::new(224, 0, 0, 0), 4),    // multicast
    (Ipv4Addr::new(240, 0, 0, 0), 4),    // reserved, incl. broadcast
                                         // The three documentation ranges (192.0.2.0/24, 198.51.100.0/24,
                                         // 203.0.113.0/24) are deliberately absent: they route nowhere an attacker
                                         // wants to reach, and 192.0.2.0/24 is what the tests use as a DNS-free
                                         // "public" literal.
];

/// IPv6 blocks an upstream must not reach.
///
/// `::1` and `::` never arrive here: both lie in `::/96` and [`normalize_ip`]
/// has already mapped them to IPv4, which [`BLOCKED_V4`] rejects.
const BLOCKED_V6: &[(Ipv6Addr, u8)] = &[
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7), // unique local (RFC 4193)
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10), // link-local
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8), // multicast
    // Local-use NAT64 (RFC 8215): distinct from the `64:ff9b::/96` prefix
    // `normalize_ip` decodes into an IPv4 address.
    (Ipv6Addr::new(0x0064, 0xff9b, 0x0001, 0, 0, 0, 0, 0), 48),
    // Teredo (RFC 4380). 2001:0::/32 only - it does not reach the
    // documentation range 2001:db8::/32, which is a different /32 under the
    // same first group, so that one is still reachable as it is for IPv4.
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 32),
];

fn is_blocked_v4(ip: &Ipv4Addr) -> bool {
    BLOCKED_V4
        .iter()
        .any(|(prefix, len)| ipv4_in_prefix(ip, prefix, *len))
}

fn is_blocked_v6(ip: &Ipv6Addr) -> bool {
    BLOCKED_V6
        .iter()
        .any(|(prefix, len)| ipv6_in_prefix(ip, prefix, *len))
}

/// Check whether `ip` falls inside the CIDR range described by `cidr_str`.
///
/// A bare IP without a prefix length is treated as a /32 (IPv4) or /128 (IPv6).
pub(crate) fn ip_in_cidr(ip: &IpAddr, cidr_str: &str) -> bool {
    let (addr_str, prefix_len) = match cidr_str.split_once('/') {
        Some((a, p)) => (a, Some(p)),
        None => (cidr_str, None),
    };

    let cidr_addr = match IpAddr::from_str(addr_str) {
        Ok(a) => a,
        Err(_) => return false,
    };

    // The default (and cap) follow the CIDR's own address family. Falling back
    // to a bare 32 would turn an IPv6 entry with an unparseable prefix into a
    // /32, matching far more than intended; such an entry fails closed.
    let family_max = match cidr_addr {
        IpAddr::V4(_) => 32u8,
        IpAddr::V6(_) => 128u8,
    };
    let prefix_len = match prefix_len {
        Some(p) => match p.parse::<u8>() {
            Ok(len) if len <= family_max => len,
            _ => return false,
        },
        None => family_max,
    };

    ip_in_prefix(ip, &cidr_addr, prefix_len)
}

/// Whether `ip` falls inside `prefix/len`.
///
/// Address families are compared as written and only canonicalized when they
/// disagree (see [`normalize_ip`]), so an IPv4-mapped peer still matches a
/// plain IPv4 prefix. Canonicalizing up front would collapse a `::` prefix to
/// `0.0.0.0` and stop matching IPv6 entirely, including `::/0`.
pub(crate) fn ip_in_prefix(ip: &IpAddr, prefix: &IpAddr, len: u8) -> bool {
    match (ip, prefix) {
        (IpAddr::V4(ip), IpAddr::V4(prefix)) => ipv4_in_prefix(ip, prefix, len.min(32)),
        (IpAddr::V6(ip), IpAddr::V6(prefix)) => ipv6_in_prefix(ip, prefix, len.min(128)),
        _ => match (normalize_ip(ip), normalize_ip(prefix)) {
            (IpAddr::V4(ip), IpAddr::V4(prefix)) => ipv4_in_prefix(&ip, &prefix, len.min(32)),
            (IpAddr::V6(ip), IpAddr::V6(prefix)) => ipv6_in_prefix(&ip, &prefix, len.min(128)),
            _ => false,
        },
    }
}

fn ipv4_in_prefix(ip: &Ipv4Addr, prefix: &Ipv4Addr, len: u8) -> bool {
    if len == 0 {
        return true;
    }
    let ip_bits = u32::from(*ip);
    let prefix_bits = u32::from(*prefix);
    let mask = !0u32 << (32 - len);
    (ip_bits & mask) == (prefix_bits & mask)
}

fn ipv6_in_prefix(ip: &Ipv6Addr, prefix: &Ipv6Addr, len: u8) -> bool {
    if len == 0 {
        return true;
    }
    let ip_bits = u128::from(*ip);
    let prefix_bits = u128::from(*prefix);
    let mask = !0u128 << (128 - len);
    (ip_bits & mask) == (prefix_bits & mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// High enough that the tests not about eviction never hit it.
    const TEST_CACHE_MAX_ENTRIES: usize = 1000;

    fn allowed(ip: &str) -> bool {
        is_allowed(&ip.parse().unwrap(), &[])
    }

    #[test]
    fn v4_loopback_blocked() {
        assert!(!allowed("127.0.0.1"));
    }

    #[test]
    fn v6_loopback_blocked() {
        assert!(!allowed("::1"));
    }

    #[test]
    fn v6_unspecified_blocked() {
        // Connecting to `::` reaches loopback on Linux, so it must not be
        // treated as a public address.
        assert!(!allowed("::"));
    }

    #[test]
    fn ipv4_compatible_loopback_blocked() {
        // IPv4-compatible `::a.b.c.d` embeds 127.0.0.1.
        assert!(!allowed("::7f00:1"));
    }

    #[test]
    fn ipv4_compatible_metadata_blocked() {
        assert!(!allowed("::a9fe:a9fe"));
    }

    #[test]
    fn public_ipv4_allowed() {
        assert!(allowed("8.8.8.8"));
    }

    #[test]
    fn public_ipv6_allowed() {
        assert!(allowed("2001:db8::1"));
    }

    #[test]
    fn v6_teredo_blocked() {
        // 2001::/32 (RFC 4380) is a tunnel: where such an address leads is
        // decided by the tunnel endpoint, not by the routing table. It is the
        // /32 next to the documentation range rather than a parent of it, so
        // 2001:db8::/32 stays reachable - asserted here because the two are
        // easy to confuse from their first group alone.
        assert!(!allowed("2001::1"));
        assert!(!allowed("2001:0:4136:e378:8000:63bf:3fff:fdd2"));
        assert!(allowed("2001:db8::1"));
    }

    #[test]
    fn ipv4_mapped_loopback_blocked() {
        assert!(!allowed("::ffff:127.0.0.1"));
    }

    #[test]
    fn ipv4_mapped_metadata_blocked() {
        assert!(!allowed("::ffff:a9fe:a9fe"));
    }

    #[test]
    fn ipv4_mapped_public_allowed() {
        assert!(allowed("::ffff:8.8.8.8"));
    }

    #[test]
    fn nat64_metadata_blocked() {
        assert!(!allowed("64:ff9b::a9fe:a9fe"));
    }

    #[test]
    fn nat64_public_allowed() {
        assert!(allowed("64:ff9b::808:808"));
    }

    #[test]
    fn six_to_four_metadata_blocked() {
        // 6to4 embeds the IPv4 address in the 32 bits after the prefix.
        assert!(!allowed("2002:a9fe:a9fe::"));
    }

    #[test]
    fn six_to_four_public_allowed() {
        assert!(allowed("2002:808:808::"));
    }

    #[test]
    fn mapped_matches_v4_cidr_whitelist() {
        assert!(is_allowed(
            &"::ffff:192.168.3.130".parse().unwrap(),
            &["192.168.3.130".to_string()]
        ));
    }

    // ── is_blocked_v4 remaining arms ──

    #[test]
    fn v4_0_network_blocked() {
        assert!(!allowed("0.0.0.0"));
    }

    #[test]
    fn v4_10_private_blocked() {
        assert!(!allowed("10.0.0.1"));
    }

    #[test]
    fn v4_172_16_private_blocked() {
        assert!(!allowed("172.16.0.1"));
    }

    #[test]
    fn v4_172_31_private_blocked() {
        assert!(!allowed("172.31.255.255"));
    }

    #[test]
    fn v4_192_168_private_blocked() {
        assert!(!allowed("192.168.1.1"));
    }

    #[test]
    fn v4_100_64_carrier_nat_blocked() {
        assert!(!allowed("100.64.0.1"));
    }

    #[test]
    fn v4_198_18_testing_blocked() {
        assert!(!allowed("198.18.0.1"));
    }

    #[test]
    fn v4_169_254_linklocal_blocked() {
        assert!(!allowed("169.254.1.1"));
    }

    #[test]
    fn v4_special_use_blocks_outside_the_rfc1918_ranges() {
        // Each of these sat outside the old leading-octet match: a /24 inside
        // an otherwise public /16, two documentation ranges, multicast and the
        // reserved block.
        for ip in [
            "192.0.0.1",   // IETF protocol assignments
            "192.88.99.1", // 6to4 relay anycast
            "198.19.0.1",  // benchmarking, second half of 198.18.0.0/15
            "224.0.0.1",   // multicast
            "239.255.0.1", // administratively scoped multicast
            "240.0.0.1",   // reserved
            "255.255.255.255",
        ] {
            assert!(!allowed(ip), "{ip} must be blocked");
        }
    }

    #[test]
    fn v4_public_addresses_stay_allowed() {
        // The widened ranges must not swallow routable space, and the
        // documentation ranges stay reachable on purpose.
        for ip in [
            "8.8.8.8",
            "1.1.1.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "172.32.0.1", // just outside 172.16.0.0/12
        ] {
            assert!(allowed(ip), "{ip} must stay reachable");
        }
    }

    // ── is_blocked_v6 remaining arms ──

    #[test]
    fn v6_unique_local_blocked() {
        assert!(!allowed("fc00::1"));
    }

    #[test]
    fn v6_fd00_unique_local_blocked() {
        assert!(!allowed("fd12:3456:789a::1"));
    }

    #[test]
    fn v6_link_local_blocked() {
        assert!(!allowed("fe80::1"));
    }

    #[test]
    fn v6_multicast_and_local_nat64_blocked() {
        // Neither was covered before: `ff00::/8` had no arm at all, and
        // `64:ff9b:1::/48` slipped past because `normalize_ip` only decodes
        // the `64:ff9b::/96` form into an IPv4 address.
        assert!(!allowed("ff02::1"));
        assert!(!allowed("64:ff9b:1::c0a8:1"));
        // Documentation space stays reachable, as it does for IPv4: Teredo is
        // the /32 next to it, not a parent of it.
        assert!(allowed("2001:db8::1"));
    }

    // ── ip_in_cidr / ipv4_in_prefix / ipv6_in_prefix ──

    #[test]
    fn ipv4_in_prefix_len_0_matches_all() {
        assert!(ip_in_cidr(&"8.8.8.8".parse().unwrap(), "0.0.0.0/0"));
    }

    #[test]
    fn ipv6_in_prefix_matches() {
        assert!(ip_in_cidr(&"2001:db8::1".parse().unwrap(), "2001:db8::/32"));
    }

    #[test]
    fn ipv6_in_prefix_mismatch() {
        assert!(!ip_in_cidr(
            &"2001:dead::1".parse().unwrap(),
            "2001:db8::/32"
        ));
    }

    #[test]
    fn ipv6_bare_ip_treated_as_128() {
        assert!(ip_in_cidr(&"2001:db8::1".parse().unwrap(), "2001:db8::1"));
        assert!(!ip_in_cidr(&"2001:db8::2".parse().unwrap(), "2001:db8::1"));
    }

    #[test]
    fn ip_in_cidr_prefix_follows_cidr_family() {
        // An unparseable or out-of-range prefix fails closed instead of
        // degrading to an IPv4 /32, which would widen an IPv6 entry a lot.
        assert!(!ip_in_cidr(
            &"2001:db8::1".parse().unwrap(),
            "2001:db8::/abc"
        ));
        assert!(!ip_in_cidr(&"10.0.0.1".parse().unwrap(), "10.0.0.0/abc"));
        assert!(!ip_in_cidr(&"10.0.0.1".parse().unwrap(), "10.0.0.0/33"));
        // A bare IPv6 address defaults to /128, not /32.
        assert!(ip_in_cidr(&"2001:db8::1".parse().unwrap(), "2001:db8::1"));
        assert!(!ip_in_cidr(&"2001:db8::2".parse().unwrap(), "2001:db8::1"));
    }

    #[test]
    fn ip_in_cidr_invalid_cidr_returns_false() {
        assert!(!ip_in_cidr(
            &"8.8.28"
                .parse::<IpAddr>()
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            "not-an-ip"
        ));
    }

    #[test]
    fn ip_in_cidr_v4_v6_mismatch_returns_false() {
        assert!(!ip_in_cidr(&"8.8.8.8".parse().unwrap(), "2001:db8::/32"));
    }

    #[test]
    fn ipv6_in_prefix_len_0_matches_all() {
        assert!(ip_in_cidr(&"2001:db8::1".parse().unwrap(), "::/0"));
    }

    // ── check_ssrf / check_ssrf_config ──

    #[tokio::test]
    async fn check_ssrf_config_no_host_returns_bad_request() {
        let dns_cache = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http:///no-host").unwrap();
        let result = check_ssrf_config(
            &url,
            &["127.0.0.1/8".to_string()],
            &dns_cache,
            "test",
            TEST_CACHE_MAX_ENTRIES,
        )
        .await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("host"));
    }

    #[tokio::test]
    async fn check_ssrf_config_blocked_returns_bad_request() {
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        dns_cache.insert(
            "internal.test".to_string(),
            (vec!["10.0.0.1".parse().unwrap()], Instant::now()),
        );
        let url = reqwest::Url::parse("http://internal.test/api").unwrap();
        let result = check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.message.contains("blocked"));
    }

    /// The verdict is not sticky: the gate runs against the addresses held for
    /// the name on every request, so one request being allowed does not let a
    /// later one through.
    ///
    /// Both entries are written by hand, nothing here resolves - no test drives
    /// `lookup_host`, and whether a repointed name is ever *noticed* is decided
    /// by the cache TTL. What is testable without a resolver is this half
    /// only: the check is neither cached nor skipped once a name has passed.
    #[tokio::test]
    async fn an_earlier_allow_does_not_carry_over_to_a_private_answer() {
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http://rebind.test/api").unwrap();

        dns_cache.insert(
            "rebind.test".to_string(),
            (vec!["192.0.2.1".parse().unwrap()], Instant::now()),
        );
        let before = check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES).await;
        assert!(before.is_ok(), "the first answer is public");

        // Same name, private addresses now - what a re-resolution leaves
        // behind after the entry aged out.
        dns_cache.insert(
            "rebind.test".to_string(),
            (vec!["127.0.0.1".parse().unwrap()], Instant::now()),
        );
        let after = check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES).await;
        assert!(after.is_err(), "a private answer must still be refused");
        assert!(after.unwrap_err().message.contains("blocked"));
    }

    #[tokio::test]
    async fn check_ssrf_blocked_returns_502() {
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        dns_cache.insert(
            "internal.test".to_string(),
            (vec!["10.0.0.1".parse().unwrap()], Instant::now()),
        );
        let url = reqwest::Url::parse("http://internal.test/api").unwrap();
        let result = check_ssrf(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES).await;
        assert!(result.is_err());
        let (status, _) = result.unwrap_err();
        assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn check_ssrf_config_rejects_encoded_ipv4_loopback() {
        // The URL parser folds every IPv4 shorthand into a dotted quad, so
        // decimal, hex, octal and short forms have to land on the blocked
        // address instead of reaching the IP check as a bare host name.
        for raw in [
            "http://2130706433/api",
            "http://0x7f.0.0.1/api",
            "http://0177.0.0.1/api",
            "http://127.1/api",
            "http://127.0.0.1/api",
        ] {
            let url = reqwest::Url::parse(raw).unwrap();
            assert_eq!(url.host_str(), Some("127.0.0.1"), "{raw} must normalize");
            let dns_cache = Arc::new(DashMap::new());
            let err = check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES)
                .await
                .expect_err("{raw} must be rejected");
            assert!(err.message.contains("blocked"), "{raw}: {err:?}");
        }
    }

    #[tokio::test]
    async fn check_ssrf_config_rejects_ipv4_mapped_ipv6_literal() {
        let dns_cache = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http://[::ffff:127.0.0.1]/api").unwrap();
        let err = check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES)
            .await
            .unwrap_err();
        assert!(err.message.contains("blocked"));
    }

    #[tokio::test]
    async fn check_ssrf_config_resolves_ipv6_literal() {
        // Regression: the bracketed host_str used to be handed to lookup_host
        // as-is, which failed for every IPv6 literal and made those providers
        // impossible to create.
        let dns_cache = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http://[2001:db8::1]:11434/v1").unwrap();
        assert_eq!(url.host_str(), Some("[2001:db8::1]"));
        check_ssrf_config(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES)
            .await
            .expect("a public IPv6 literal must resolve");
    }

    #[tokio::test]
    async fn check_ssrf_config_allowed_returns_ok() {
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        dns_cache.insert(
            "allowed.test".to_string(),
            (vec!["127.0.0.1".parse().unwrap()], Instant::now()),
        );
        let url = reqwest::Url::parse("http://allowed.test/api").unwrap();
        let result = check_ssrf_config(
            &url,
            &["127.0.0.1/8".to_string()],
            &dns_cache,
            "test",
            TEST_CACHE_MAX_ENTRIES,
        )
        .await;
        assert!(result.is_ok());
    }

    // ── DNS cache contents ──

    #[tokio::test]
    async fn blocked_resolution_is_not_cached() {
        // A literal IP needs no DNS, so the check runs offline. Caching the
        // rejected set would keep denying the host for a full TTL after DNS
        // was repointed at a public address.
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http://127.0.0.1/api").unwrap();
        let result = check_ssrf(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES).await;
        assert!(result.is_err());
        assert!(dns_cache.is_empty(), "blocked host must not be cached");
    }

    #[tokio::test]
    async fn dns_cache_ttl_is_only_rearmed_when_the_entry_is_stale() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let cache = &state.ssrf_dns_cache;
        // A literal IP needs no DNS, so the check runs offline.
        let url = reqwest::Url::parse("http://192.0.2.1/api").unwrap();
        check_ssrf(&url, &[], cache, "t", TEST_CACHE_MAX_ENTRIES)
            .await
            .unwrap();
        assert!(cache.contains_key("192.0.2.1"));

        // A hit on a fresh entry must not push the deadline out: re-arming on
        // every request would keep an active host pinned to the address it
        // resolved to on first use for the lifetime of the process.
        let backdated = Instant::now() - Duration::from_secs(10);
        if let Some(mut entry) = cache.get_mut("192.0.2.1") {
            entry.1 = backdated;
        }
        check_ssrf(&url, &[], cache, "t", TEST_CACHE_MAX_ENTRIES)
            .await
            .unwrap();
        let age = cache.get("192.0.2.1").unwrap().1.elapsed();
        assert!(
            age >= Duration::from_secs(10),
            "hit re-armed the TTL: {age:?}"
        );

        // Once the entry is past the TTL the next check resolves again, and
        // only then is the deadline re-armed.
        let expired = Instant::now() - CACHE_TTL - Duration::from_secs(1);
        if let Some(mut entry) = cache.get_mut("192.0.2.1") {
            entry.1 = expired;
        }
        check_ssrf(&url, &[], cache, "t", TEST_CACHE_MAX_ENTRIES)
            .await
            .unwrap();
        let age = cache.get("192.0.2.1").unwrap().1.elapsed();
        assert!(
            age < Duration::from_secs(10),
            "stale entry was not re-armed: {age:?}"
        );
    }

    #[tokio::test]
    async fn allowed_resolution_is_cached() {
        // 192.0.2.0/24 is reserved for documentation: a literal, DNS-free
        // address that the blocked ranges do not cover.
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        let url = reqwest::Url::parse("http://192.0.2.1/api").unwrap();
        let ips = check_ssrf(&url, &[], &dns_cache, "test", TEST_CACHE_MAX_ENTRIES)
            .await
            .unwrap();
        assert_eq!(ips, vec!["192.0.2.1".parse::<IpAddr>().unwrap()]);
        assert!(dns_cache.contains_key("192.0.2.1"));
    }

    #[tokio::test]
    async fn dns_cache_evicts_the_oldest_past_the_cap() {
        // A bare insert left this cache to grow until the periodic sweep next
        // ran; every other bounded cache evicts on insert.
        let dns_cache: Arc<DashMap<String, (Vec<IpAddr>, Instant)>> = Arc::new(DashMap::new());
        for i in 0..8 {
            let url = reqwest::Url::parse(&format!("http://192.0.2.{}/api", i + 1)).unwrap();
            check_ssrf(&url, &[], &dns_cache, "t", 4).await.unwrap();
        }

        assert!(
            dns_cache.len() <= 4,
            "dns cache grew past the cap: {}",
            dns_cache.len()
        );
        assert!(
            !dns_cache.contains_key("192.0.2.1"),
            "the oldest entry must be the one dropped"
        );
        assert!(
            dns_cache.contains_key("192.0.2.8"),
            "the newest entry must be kept"
        );
    }

    // ── pinned_client ──

    #[test]
    fn pinned_client_caches_per_host_and_port() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let ips = vec!["127.0.0.1".parse().unwrap()];

        let url = reqwest::Url::parse("http://upstream.test/api").unwrap();
        let _first = pinned_client(&state, &url, &ips).unwrap();
        let _second = pinned_client(&state, &url, &ips).unwrap();
        assert_eq!(state.pinned_clients.len(), 1, "same host:port is reused");

        let url_8080 = reqwest::Url::parse("http://upstream.test:8080/api").unwrap();
        let _third = pinned_client(&state, &url_8080, &ips).unwrap();
        assert_eq!(
            state.pinned_clients.len(),
            2,
            "different port gets its own entry"
        );
    }

    #[test]
    fn pinned_client_rebuilds_when_verified_ips_change() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let url = reqwest::Url::parse("http://upstream.test/api").unwrap();
        let first: Vec<IpAddr> = vec!["192.0.2.1".parse().unwrap()];
        let second: Vec<IpAddr> = vec!["192.0.2.2".parse().unwrap()];

        let _ = pinned_client(&state, &url, &first).unwrap();
        assert_eq!(state.pinned_clients.len(), 1);

        // Same host:port, different verified set: reusing the old client would
        // connect to addresses this request never checked.
        let _ = pinned_client(&state, &url, &second).unwrap();
        assert_eq!(state.pinned_clients.len(), 2);

        // An earlier set is still a hit, so a single host does not leak one
        // client per request.
        let _ = pinned_client(&state, &url, &first).unwrap();
        assert_eq!(state.pinned_clients.len(), 2);
    }

    #[tokio::test]
    async fn pinned_client_reaches_host_only_through_the_pin() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A real server on loopback, addressed by a name no resolver knows
        // (`.invalid` is reserved by RFC 2606). The request can only succeed
        // through the pinned mapping - which is exactly the split a rebinding
        // attack targets: the connection is placed by address, not by name.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (host_tx, host_rx) = tokio::sync::oneshot::channel();

        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 2048];
            let read = socket.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..read]).to_string();
            let host = request
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("host:")
                        .map(|value| value.trim().to_string())
                })
                .unwrap_or_default();
            let _ = host_tx.send(host);
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await;
        });

        let (state, _dir) = crate::test_utils::create_test_state();
        let url = reqwest::Url::parse(&format!("http://pinned.invalid:{port}/api")).unwrap();
        let verified = vec![IpAddr::from_str("127.0.0.1").unwrap()];

        let client = pinned_client(&state, &url, &verified).unwrap();
        let response = client.get(url.clone()).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);

        // The socket was placed on the verified address while HTTP still
        // addressed the original name.
        assert_eq!(host_rx.await.unwrap(), format!("pinned.invalid:{port}"));
    }

    #[test]
    fn pinned_client_strips_ipv6_brackets() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let url = reqwest::Url::parse("http://[::1]/api").unwrap();
        let ips = vec!["::1".parse().unwrap()];
        let _ = pinned_client(&state, &url, &ips).unwrap();
        // The cache key must use the bare address form; a bracketed key would
        // miss on subsequent lookups and rebuild a client per request.
        assert_eq!(state.pinned_clients.len(), 1);
    }

    #[test]
    fn pinned_client_is_bounded_like_the_other_caches() {
        // Each entry owns a connection pool, so this cache has to honour the
        // same cap instead of growing until the periodic cleanup reaps it.
        let (mut state, _dir) = crate::test_utils::create_test_state();
        Arc::make_mut(&mut state.config).server.cache_max_entries = 4;
        let ips = vec!["192.0.2.1".parse().unwrap()];
        for i in 0..8 {
            let url = reqwest::Url::parse(&format!("http://upstream{i}.test/api")).unwrap();
            let _ = pinned_client(&state, &url, &ips).unwrap();
        }
        assert!(
            state.pinned_clients.len() <= 4,
            "pinned clients grew past the cap: {}",
            state.pinned_clients.len()
        );
    }

    #[test]
    fn evict_pinned_clients_drops_only_the_named_host() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let ips = vec!["192.0.2.1".parse().unwrap()];
        for host in ["keep.test", "drop.test"] {
            let url = reqwest::Url::parse(&format!("http://{host}/api")).unwrap();
            let _ = pinned_client(&state, &url, &ips).unwrap();
        }
        evict_pinned_clients(&state, "drop.test");
        assert_eq!(state.pinned_clients.len(), 1);
        assert!(
            state
                .pinned_clients
                .iter()
                .all(|e| e.key().starts_with("keep.test:")),
            "the other provider must keep its pooled client"
        );
    }

    #[test]
    fn pinned_client_without_verified_ips_is_rejected() {
        let (state, _dir) = crate::test_utils::create_test_state();
        let url = reqwest::Url::parse("http://upstream.test/api").unwrap();
        let result = pinned_client(&state, &url, &[]);
        assert!(result.is_err(), "must not fall back to real DNS");
        assert!(state.pinned_clients.is_empty());
    }
}
