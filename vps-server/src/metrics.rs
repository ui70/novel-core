//! Bounded, process-local counters. No paths, query strings or client IDs are retained.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::auth::unix_now_secs;

// Group by the route prefix only, including requests rejected before dispatch.
const CATEGORIES: &[(&str, &[&str])] = &[
    (
        "小说",
        &["books", "chapters", "novels", "shuqi", "articles", "items"],
    ),
    ("搜索", &["search"]),
    ("漫画", &["manga"]),
    ("音视频", &["audio", "videos", "series"]),
    ("媒体文件", &["_signed", "src"]),
    ("评论", &["comments", "forum-id"]),
    ("发现", &["recommend", "rank", "category", "authors"]),
    ("其他", &[]),
];

pub(crate) fn category(path: &str) -> &'static str {
    CATEGORIES[category_index(path)].0
}

fn category_index(path: &str) -> usize {
    let prefix = match path.strip_prefix("/api/v1/") {
        Some(api) => api,
        None if path.starts_with("/src/") || path.starts_with("/_signed/") => &path[1..],
        None => return CATEGORIES.len() - 1,
    };
    let first = prefix.split('/').next().unwrap_or_default();
    CATEGORIES
        .iter()
        .position(|(_, routes)| routes.contains(&first))
        .unwrap_or(CATEGORIES.len() - 1)
}

// Separate gateway decisions from similar status codes returned by upstreams.
#[derive(Clone, Copy)]
pub(crate) enum Outcome {
    Gateway,
    Disabled,
    Draining,
    Overloaded,
    QueueFull,
    QueueTimeout,
    ShuttingDown,
    GlobalLimit,
    InstanceLimit,
    Dispatched,
}

const MINUTES: usize = 60;
// Percentiles use the upper bound of the target bucket. Above the last boundary
// return the observed maximum instead of silently clipping large latencies.
const LATENCY_MS: &[u64] = &[
    0, 1, 2, 3, 4, 5, 6, 8, 10, 12, 15, 18, 20, 25, 30, 35, 40, 45, 50, 60, 70, 80, 90, 100, 125,
    150, 175, 200, 250, 300, 350, 400, 450, 500, 600, 700, 800, 900, 1000, 1250, 1500, 1750, 2000,
    2500, 3000, 3500, 4000, 4500, 5000, 6000, 7000, 8000, 9000, 10000, 12500, 15000, 17500, 20000,
    25000, 30000, 40000, 50000, 60000, 75000, 90000, 120000,
];

#[derive(Default, Clone, Copy)]
struct Counts {
    requests: u64,
    errors: u64,
}

impl Counts {
    fn add(&mut self, failed: bool) {
        self.requests += 1;
        self.errors += u64::from(failed);
    }
}

#[derive(Clone)]
pub(crate) struct Latency {
    pub(crate) requests: u64,
    elapsed: Duration,
    longest_ms: u64,
    histogram: [u64; LATENCY_MS.len() + 1],
}

impl Default for Latency {
    fn default() -> Self {
        Self {
            requests: 0,
            elapsed: Duration::ZERO,
            longest_ms: 0,
            histogram: [0; LATENCY_MS.len() + 1],
        }
    }
}

impl Latency {
    pub(crate) fn observe(&mut self, elapsed: Duration) {
        self.requests += 1;
        self.elapsed += elapsed;
        let ms = elapsed.as_nanos().div_ceil(1_000_000) as u64;
        self.longest_ms = self.longest_ms.max(ms);
        self.histogram[LATENCY_MS.partition_point(|&bound| bound < ms)] += 1;
    }

    pub(crate) fn average(&self) -> f64 {
        self.elapsed.as_secs_f64() * 1000.0 / self.requests.max(1) as f64
    }

    pub(crate) fn percentile(&self, percent: u64) -> u64 {
        let mut remaining = self.requests.saturating_mul(percent).div_ceil(100);
        for (&bound, &count) in LATENCY_MS.iter().zip(&self.histogram) {
            if remaining <= count {
                return bound.min(self.longest_ms);
            }
            remaining -= count;
        }
        self.longest_ms
    }
}

#[derive(Clone)]
struct Counters {
    total: Counts,
    unauthorized: u64,
    disabled: u64,
    global_limited: u64,
    instance_limited: u64,
    timeouts: u64,
    categories: [Counts; CATEGORIES.len()],
    // The absolute minute in each slot prevents stale data after idle periods.
    series: [(i64, Counts); MINUTES],
    latency: Latency,
}

impl Default for Counters {
    fn default() -> Self {
        Self {
            total: Counts::default(),
            unauthorized: 0,
            disabled: 0,
            global_limited: 0,
            instance_limited: 0,
            timeouts: 0,
            categories: [Counts::default(); CATEGORIES.len()],
            series: [(0, Counts::default()); MINUTES],
            latency: Latency::default(),
        }
    }
}

impl Counters {
    fn record(
        &mut self,
        minute: i64,
        category: usize,
        status: StatusCode,
        outcome: Outcome,
        elapsed: Duration,
    ) {
        let failed = !(status.is_success() || status.is_redirection());
        self.total.add(failed);
        self.categories[category].add(failed);
        let slot = &mut self.series[minute as usize % MINUTES];
        if slot.0 != minute {
            *slot = (minute, Counts::default());
        }
        slot.1.add(failed);
        match outcome {
            Outcome::Disabled => self.disabled += 1,
            Outcome::GlobalLimit => self.global_limited += 1,
            Outcome::InstanceLimit => self.instance_limited += 1,
            Outcome::Gateway if status == StatusCode::UNAUTHORIZED => self.unauthorized += 1,
            _ => {}
        }
        if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT
        ) {
            self.timeouts += 1;
        }
        self.latency.observe(elapsed);
    }

    fn series(&self, now_minute: i64) -> Vec<Value> {
        (now_minute + 1 - MINUTES as i64..=now_minute)
            .map(|minute| {
                let (at, counts) = self.series[minute as usize % MINUTES];
                let data = if at == minute {
                    counts
                } else {
                    Counts::default()
                };
                json!({"minute": minute * 60, "requests": data.requests, "errors": data.errors})
            })
            .collect()
    }
}

#[derive(Default)]
pub struct Metrics {
    counters: Mutex<Counters>,
    media_bytes: AtomicU64,
}

impl Metrics {
    pub(crate) fn record(
        &self,
        path: &str,
        status: StatusCode,
        outcome: Outcome,
        elapsed: Duration,
    ) {
        if path != "/healthz" {
            let category = category_index(path);
            self.counters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record(unix_now_secs() / 60, category, status, outcome, elapsed);
        }
    }

    pub(crate) fn add_media_bytes(&self, bytes: usize) {
        self.media_bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> Value {
        // Build the JSON outside the lock, including the zero-filled idle minutes.
        let data = self
            .counters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let requests = data.total.requests;
        let categories: Vec<_> = CATEGORIES.iter().zip(data.categories).map(|((name, _), counts)| {
            json!({"name": name, "requests": counts.requests, "errors": counts.errors})
        }).collect();
        json!({
            "requests": requests,
            "success": requests - data.total.errors,
            "errors": data.total.errors,
            "unauthorized": data.unauthorized,
            "global_limited": data.global_limited,
            "instance_limited": data.instance_limited,
            "timeouts": data.timeouts,
            "disabled": data.disabled,
            "avg_ms": data.latency.average(),
            "p50_ms": data.latency.percentile(50),
            "p95_ms": data.latency.percentile(95),
            "p99_ms": data.latency.percentile(99),
            "media_bytes": self.media_bytes.load(Ordering::Relaxed),
            "series": data.series(unix_now_secs() / 60),
            "categories": categories,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minute_ring_drops_stale_counts_without_resetting_totals() {
        let mut counts = Counters::default();
        for _ in 0..19 {
            counts.record(
                120,
                0,
                StatusCode::OK,
                Outcome::Dispatched,
                Duration::from_millis(10),
            );
        }
        counts.record(
            121,
            0,
            StatusCode::GATEWAY_TIMEOUT,
            Outcome::Dispatched,
            Duration::from_secs(30),
        );
        assert_eq!(counts.latency.percentile(95), 10);
        assert_eq!(counts.timeouts, 1);
        assert_eq!(counts.series(121)[58]["requests"], 19);
        assert_eq!(counts.series(121)[59]["errors"], 1);
        assert!(counts.series(181).iter().all(|slot| slot["requests"] == 0));
        counts.record(181, 0, StatusCode::OK, Outcome::Dispatched, Duration::ZERO);
        assert_eq!(counts.series(181)[59]["requests"], 1);
        assert_eq!(counts.series(181)[59]["errors"], 0);
        assert_eq!(counts.total.requests, 21);
        assert_eq!(counts.total.errors, 1);
    }

    #[test]
    fn global_percentiles_share_the_same_request_population() {
        let metrics = Metrics::default();
        for i in 1..=100 {
            let ms = match i {
                1..=50 => 10,
                51..=95 => 100,
                96..=99 => 800,
                _ => 1500,
            };
            metrics.record(
                "/",
                StatusCode::OK,
                Outcome::Dispatched,
                Duration::from_millis(ms),
            );
        }
        let report = metrics.snapshot();
        assert_eq!(report["p50_ms"], 10);
        assert_eq!(report["p95_ms"], 100);
        assert_eq!(report["p99_ms"], 800);
    }
}
