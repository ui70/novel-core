use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

pub const DEFAULT_MAX_IP_BUCKETS: usize = 50_000;
pub const DEFAULT_IDLE_EVICT_SECS: u64 = 300;
const MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Bucket key normalizing IPv6 addresses to their `/64` prefix and unwrapping
/// IPv4-mapped IPv6 addresses to IPv4.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClientKey {
    V4(Ipv4Addr),
    V6Prefix64(u64),
}

impl ClientKey {
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => ClientKey::V4(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return ClientKey::V4(v4);
                }
                let octets = v6.octets();
                let prefix = u64::from_be_bytes([
                    octets[0], octets[1], octets[2], octets[3], octets[4], octets[5], octets[6],
                    octets[7],
                ]);
                ClientKey::V6Prefix64(prefix)
            }
        }
    }
}

fn is_loopback_peer(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| v4.is_loopback())
            .unwrap_or_else(|| v6.is_loopback()),
    }
}

/// Extracts the logical client IP for rate limiting.
///
/// Proxy headers (`X-Real-IP`, then rightmost valid `X-Forwarded-For` entry)
/// are honored ONLY when `trust_proxy_headers == true` AND the TCP peer is
/// loopback (including IPv4-mapped IPv6 `::ffff:127.0.0.1`).
pub fn extract_client_ip(peer: IpAddr, headers: &HeaderMap, trust_proxy_headers: bool) -> IpAddr {
    if !trust_proxy_headers || !is_loopback_peer(peer) {
        return peer;
    }

    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        return real_ip;
    }

    // Walk X-Forwarded-For headers from rightmost header to leftmost,
    // and entries from rightmost to leftmost, picking the rightmost valid IP.
    let xff_values: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    for header_val in xff_values.into_iter().rev() {
        for part in header_val.rsplit(',') {
            if let Ok(ip) = part.trim().parse::<IpAddr>() {
                return ip;
            }
        }
    }

    peer
}

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

impl TokenBucket {
    fn new(burst: u32, now: Instant) -> Self {
        TokenBucket {
            tokens: burst as f64,
            last_refill: now,
            last_seen: now,
        }
    }

    fn try_take(&mut self, rps: u32, burst: u32, now: Instant) -> Result<(), u64> {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        let rate = rps.max(1) as f64;
        let cap = burst.max(1) as f64;
        self.tokens = (self.tokens + elapsed * rate).min(cap);
        self.last_refill = now;
        self.last_seen = now;

        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = 1.0 - self.tokens;
            let retry_after = (deficit / rate).ceil().max(1.0) as u64;
            Err(retry_after)
        }
    }
}

struct PerIpTable {
    buckets: HashMap<ClientKey, TokenBucket>,
    last_sweep: Option<Instant>,
}

pub struct RateLimiter {
    ip_rps: u32,
    ip_burst: u32,
    global_rps: u32,
    global_burst: u32,
    max_buckets: usize,
    idle_ttl: Duration,
    global: Mutex<TokenBucket>,
    per_ip: Mutex<PerIpTable>,
}

impl RateLimiter {
    pub fn new(ip_rps: u32, ip_burst: u32, global_rps: u32, global_burst: u32) -> Self {
        Self::with_limits(
            ip_rps,
            ip_burst,
            global_rps,
            global_burst,
            DEFAULT_MAX_IP_BUCKETS,
            Duration::from_secs(DEFAULT_IDLE_EVICT_SECS),
        )
    }

    pub fn with_limits(
        ip_rps: u32,
        ip_burst: u32,
        global_rps: u32,
        global_burst: u32,
        max_buckets: usize,
        idle_ttl: Duration,
    ) -> Self {
        let now = Instant::now();
        RateLimiter {
            ip_rps: ip_rps.max(1),
            ip_burst: ip_burst.max(1),
            global_rps: global_rps.max(1),
            global_burst: global_burst.max(1),
            max_buckets: max_buckets.max(1),
            idle_ttl,
            global: Mutex::new(TokenBucket::new(global_burst.max(1), now)),
            per_ip: Mutex::new(PerIpTable {
                buckets: HashMap::new(),
                last_sweep: None,
            }),
        }
    }

    /// Attempts to acquire one token for `ip`.
    ///
    /// For existing IPs, checks per-IP first so one abusive client cannot drain
    /// the global bucket. For unseen IPs, checks global FIRST so an IPv6 `/48`
    /// flood cannot fill `per_ip` with 50k buckets or trigger O(N) sweeps.
    pub fn check(&self, ip: IpAddr) -> Result<(), u64> {
        self.check_at(ip, Instant::now())
    }

    pub fn check_at(&self, ip: IpAddr, now: Instant) -> Result<(), u64> {
        let key = ClientKey::from_ip(ip);

        // Fast path for already-tracked IPs: per-IP first, then global.
        let is_known = {
            let mut table = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(bucket) = table.buckets.get_mut(&key) {
                bucket.try_take(self.ip_rps, self.ip_burst, now)?;
                true
            } else {
                false
            }
        };

        // Check global before allocating any new per-IP bucket.
        {
            let mut global = self.global.lock().unwrap_or_else(|e| e.into_inner());
            global.try_take(self.global_rps, self.global_burst, now)?;
        }

        if is_known {
            return Ok(());
        }

        // Insert new bucket (with throttled idle eviction when at capacity).
        let mut table = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = table.buckets.get_mut(&key) {
            return bucket.try_take(self.ip_rps, self.ip_burst, now);
        }
        if table.buckets.len() >= self.max_buckets {
            let may_sweep = table
                .last_sweep
                .map(|last| now.saturating_duration_since(last) >= MIN_SWEEP_INTERVAL)
                .unwrap_or(true);
            if may_sweep {
                let ttl = self.idle_ttl;
                table
                    .buckets
                    .retain(|_, b| now.saturating_duration_since(b.last_seen) <= ttl);
                table.last_sweep = Some(now);
            }
        }
        if table.buckets.len() >= self.max_buckets {
            return Err(1);
        }
        let mut bucket = TokenBucket::new(self.ip_burst, now);
        let res = bucket.try_take(self.ip_rps, self.ip_burst, now);
        table.buckets.insert(key, bucket);
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn proxy_headers_trusted_only_for_loopback_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.7"));
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.1, 203.0.113.2"),
        );

        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        let loopback_v6: IpAddr = "::1".parse().unwrap();
        let mapped_loopback: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        let external: IpAddr = "192.0.2.55".parse().unwrap();

        assert_eq!(
            extract_client_ip(loopback, &headers, true),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            extract_client_ip(loopback_v6, &headers, true),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            extract_client_ip(mapped_loopback, &headers, true),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(extract_client_ip(loopback, &headers, false), loopback);
        assert_eq!(extract_client_ip(external, &headers, true), external);

        // Fallback to rightmost XFF when X-Real-IP is absent.
        headers.remove("x-real-ip");
        assert_eq!(
            extract_client_ip(loopback, &headers, true),
            "203.0.113.2".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn ipv6_addresses_share_64_prefix_bucket() {
        let a: IpAddr = "2001:db8:abcd:0012::1".parse().unwrap();
        let b: IpAddr = "2001:db8:abcd:0012:ffff::99".parse().unwrap();
        let c: IpAddr = "2001:db8:abcd:0013::1".parse().unwrap();

        assert_eq!(ClientKey::from_ip(a), ClientKey::from_ip(b));
        assert_ne!(ClientKey::from_ip(a), ClientKey::from_ip(c));

        // IPv4-mapped IPv6 maps to IPv4 key.
        let mapped: IpAddr = "::ffff:198.51.100.9".parse().unwrap();
        let plain_v4: IpAddr = "198.51.100.9".parse().unwrap();
        assert_eq!(ClientKey::from_ip(mapped), ClientKey::from_ip(plain_v4));
    }

    #[test]
    fn evicts_idle_buckets_and_caps_active_buckets() {
        let limiter = RateLimiter::with_limits(10, 5, 100, 100, 2, Duration::from_secs(60));
        let t0 = Instant::now();
        let ip1: IpAddr = "198.51.100.1".parse().unwrap();
        let ip2: IpAddr = "198.51.100.2".parse().unwrap();
        let ip3: IpAddr = "198.51.100.3".parse().unwrap();

        assert!(limiter.check_at(ip1, t0).is_ok());
        assert!(limiter.check_at(ip2, t0).is_ok());
        // Active cap reached -> fail closed with Retry-After >= 1.
        assert_eq!(limiter.check_at(ip3, t0), Err(1));

        // After idle TTL, old buckets are evicted and ip3 succeeds.
        let t1 = t0 + Duration::from_secs(61);
        assert!(limiter.check_at(ip3, t1).is_ok());
    }

    #[test]
    fn global_limit_rejects_unseen_ips_before_allocating_per_ip_bucket() {
        let limiter = RateLimiter::with_limits(10, 5, 1, 1, 2, Duration::from_secs(60));
        let t0 = Instant::now();
        let ip1: IpAddr = "198.51.100.1".parse().unwrap();
        let ip2: IpAddr = "198.51.100.2".parse().unwrap();
        let ip3: IpAddr = "198.51.100.3".parse().unwrap();

        // Exhaust global burst (1) using ip1.
        assert!(limiter.check_at(ip1, t0).is_ok());
        // Unseen ip2 is rejected by global limit without consuming a per_ip slot.
        assert!(limiter.check_at(ip2, t0).is_err());
        assert_eq!(limiter.per_ip.lock().unwrap().buckets.len(), 1);
        // Once global refills, ip3 can still allocate the second bucket slot.
        let t1 = t0 + Duration::from_secs(2);
        assert!(limiter.check_at(ip3, t1).is_ok());
        assert_eq!(limiter.per_ip.lock().unwrap().buckets.len(), 2);
    }
}
