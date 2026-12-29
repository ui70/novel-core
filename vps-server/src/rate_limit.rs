use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

pub const DEFAULT_MAX_INSTANCE_BUCKETS: usize = 50_000;
pub const DEFAULT_IDLE_EVICT_SECS: u64 = 300;
const MIN_SWEEP_INTERVAL: Duration = Duration::from_secs(5);

fn is_loopback_peer(peer: IpAddr) -> bool {
    match peer {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(|v4| v4.is_loopback())
            .unwrap_or_else(|| v6.is_loopback()),
    }
}

/// Extracts the logical client IP for logging only. Rate limiting is keyed
/// by install instance (plus a global bucket), never by IP: installs behind
/// one NAT must not throttle each other, and one install roaming across IPs
/// keeps a single bucket.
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

struct InstanceTable {
    buckets: HashMap<String, TokenBucket>,
    last_sweep: Option<Instant>,
}

/// Two-level limiter: one bucket per install instance plus one global
/// bucket. The global bucket is charged for every request (including
/// unauthenticated ones, so auth floods stay bounded); the instance bucket
/// is charged only after authentication succeeds, so a forged
/// `X-FQ-Instance` header or signed URL cannot burn a victim instance's
/// bucket. Signed-media requests charge the instance named in the path.
pub struct RateLimiter {
    instance_rps: u32,
    instance_burst: u32,
    global_rps: u32,
    global_burst: u32,
    max_buckets: usize,
    idle_ttl: Duration,
    global: Mutex<TokenBucket>,
    per_instance: Mutex<InstanceTable>,
}

impl RateLimiter {
    pub fn new(instance_rps: u32, instance_burst: u32, global_rps: u32, global_burst: u32) -> Self {
        Self::with_limits(
            instance_rps,
            instance_burst,
            global_rps,
            global_burst,
            DEFAULT_MAX_INSTANCE_BUCKETS,
            Duration::from_secs(DEFAULT_IDLE_EVICT_SECS),
        )
    }

    pub fn with_limits(
        instance_rps: u32,
        instance_burst: u32,
        global_rps: u32,
        global_burst: u32,
        max_buckets: usize,
        idle_ttl: Duration,
    ) -> Self {
        let now = Instant::now();
        RateLimiter {
            instance_rps: instance_rps.max(1),
            instance_burst: instance_burst.max(1),
            global_rps: global_rps.max(1),
            global_burst: global_burst.max(1),
            max_buckets: max_buckets.max(1),
            idle_ttl,
            global: Mutex::new(TokenBucket::new(global_burst.max(1), now)),
            per_instance: Mutex::new(InstanceTable {
                buckets: HashMap::new(),
                last_sweep: None,
            }),
        }
    }

    /// Charges the global bucket. Called for every request before auth.
    pub fn check_global(&self) -> Result<(), u64> {
        self.check_global_at(Instant::now())
    }

    pub fn check_global_at(&self, now: Instant) -> Result<(), u64> {
        self.global_at(now, self.global_rps, self.global_burst)
    }

    pub(crate) fn global_at(&self, now: Instant, rps: u32, burst: u32) -> Result<(), u64> {
        let mut global = self.global.lock().unwrap_or_else(|e| e.into_inner());
        global.try_take(rps, burst, now)
    }

    /// Charges `instance`'s own bucket. Called only after the request has
    /// authenticated as that instance (HMAC header or signed-media path).
    pub fn check_instance(&self, instance: &str) -> Result<(), u64> {
        self.check_instance_at(instance, Instant::now())
    }

    pub fn check_instance_at(&self, instance: &str, now: Instant) -> Result<(), u64> {
        self.instance_at(instance, now, self.instance_rps, self.instance_burst)
    }

    pub(crate) fn instance_at(
        &self,
        instance: &str,
        now: Instant,
        rps: u32,
        burst: u32,
    ) -> Result<(), u64> {
        let mut table = self.per_instance.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(bucket) = table.buckets.get_mut(instance) {
            return bucket.try_take(rps, burst, now);
        }
        // New bucket: throttled idle eviction when at capacity, then fail
        // closed rather than growing without bound. Buckets deliberately
        // outlive instance-registry eviction (idle TTL), so cycling
        // instances cannot reset a bucket instantly.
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
        let mut bucket = TokenBucket::new(burst, now);
        let res = bucket.try_take(rps, burst, now);
        table.buckets.insert(instance.to_string(), bucket);
        res
    }

    /// Global + instance in one call (the order the request path uses,
    /// split around authentication).
    pub fn check(&self, instance: &str) -> Result<(), u64> {
        self.check_global()?;
        self.check_instance(instance)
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

    const INST_A: &str = "0123456789abcdef0123456789abcdef";
    const INST_B: &str = "fedcba9876543210fedcba9876543210";
    const INST_C: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn instances_have_independent_buckets() {
        // Burst 2 per instance, generous global: exhausting A must not
        // affect B (the same-IP-different-install case at HTTP level).
        let limiter = RateLimiter::with_limits(1, 2, 100, 100, 100, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(limiter.check_instance_at(INST_A, t0).is_ok());
        assert!(limiter.check_instance_at(INST_A, t0).is_ok());
        assert!(limiter.check_instance_at(INST_A, t0).is_err());
        assert!(limiter.check_instance_at(INST_B, t0).is_ok());
        assert!(limiter.check_instance_at(INST_B, t0).is_ok());
        assert!(limiter.check_instance_at(INST_B, t0).is_err());
        // Refill is per instance too.
        let t1 = t0 + Duration::from_secs(1);
        assert!(limiter.check_instance_at(INST_A, t1).is_ok());
    }

    #[test]
    fn global_bucket_is_shared_across_instances() {
        let limiter = RateLimiter::with_limits(100, 100, 1, 2, 100, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(limiter.check_global_at(t0).is_ok());
        assert!(limiter.check_global_at(t0).is_ok());
        assert!(limiter.check_global_at(t0).is_err());
    }

    #[test]
    fn evicts_idle_buckets_and_caps_active_buckets() {
        let limiter = RateLimiter::with_limits(10, 5, 100, 100, 2, Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(limiter.check_instance_at(INST_A, t0).is_ok());
        assert!(limiter.check_instance_at(INST_B, t0).is_ok());
        // Active cap reached -> fail closed with Retry-After >= 1.
        assert_eq!(limiter.check_instance_at(INST_C, t0), Err(1));

        // After idle TTL, old buckets are evicted and INST_C succeeds.
        let t1 = t0 + Duration::from_secs(61);
        assert!(limiter.check_instance_at(INST_C, t1).is_ok());
    }
}
