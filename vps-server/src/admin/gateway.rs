//! A hub may route a narrow set of authenticated, stateless reads to explicitly
//! configured business origins. Neither a panel link nor a heartbeat supplies a URL.
use crate::auth::{self, unix_now_secs};
use crate::store::{
    fleet::{MAX_NODES, ONLINE},
    Store,
};
use axum::{
    body::Body,
    http::{header, HeaderMap, Uri},
    response::Response,
};
use fqapi_core::endpoints::Params;
use reqwest::{Client, Url};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[cfg(test)]
mod tests;

pub(crate) const HOP: &str = "x-novel-cluster-hop";
const INVALID: &str = "NOVEL_CORE_CLUSTER_BACKENDS expects unique id=https://business.example.com entries separated by commas";
const PROBE_INTERVAL: Duration = Duration::from_secs(10);
const MAX_RESPONSE: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct Gateway {
    client: Option<Client>,
    nodes: Vec<Arc<Node>>,
    refresh_lock: tokio::sync::Mutex<()>,
    cursor: AtomicU64,
    forwarded: AtomicU64,
    failovers: AtomicU64,
    local: AtomicU64,
}

struct Node {
    id: i64,
    origin: Url,
    stats: Mutex<Stats>,
}

#[derive(Default)]
struct Stats {
    seen: Option<i64>,
    boot: Option<String>,
    load: u64,
    probe: Option<Instant>,
    retry: Option<Instant>,
    latency_ms: Option<u64>,
    requests: u64,
    failures: u64,
    inflight: u64,
}

impl Stats {
    fn fresh(&self) -> bool {
        self.seen
            .is_some_and(|at| (0..ONLINE).contains(&(unix_now_secs() - at)))
    }

    fn eligible(&self) -> bool {
        self.fresh()
            && self.probe.is_some_and(|t| t.elapsed() < 3 * PROBE_INTERVAL)
            && self.retry.is_none_or(|t| t <= Instant::now())
    }

    fn score(&self) -> u64 {
        self.load + 80 * self.inflight + self.latency_ms.unwrap_or(0).min(2000) / 10
    }
}

impl Node {
    fn stats(&self) -> MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn probe(&self, client: &Client) {
        let boot = {
            let s = self.stats();
            if !s.fresh() {
                return;
            }
            s.boot.clone()
        };
        let mut url = self.origin.clone();
        url.set_path("/healthz");
        let response = client.get(url).timeout(Duration::from_secs(2)).send().await;
        let ok = match response {
            Ok(r) if r.status() == reqwest::StatusCode::OK => read_body(r, 1024)
                .await
                .and_then(|body| serde_json::from_slice::<Value>(&body).ok())
                .is_some_and(|v| v["status"] == "ok"),
            _ => false,
        };
        let mut s = self.stats();
        if s.boot == boot && s.fresh() {
            s.probe = ok.then(Instant::now);
        }
    }
}

// Drop the load reservation even on client disconnect or shutdown.
struct Lease(Arc<Node>);
impl Drop for Lease {
    fn drop(&mut self) {
        self.0.stats().inflight -= 1;
    }
}

pub(crate) struct Read {
    target: String,
    headers: HeaderMap,
}

impl Gateway {
    pub(super) fn from_env() -> Result<Self, String> {
        let value = std::env::var("NOVEL_CORE_CLUSTER_BACKENDS").unwrap_or_default();
        if !value.trim().is_empty()
            && std::env::var("NOVEL_CORE_HUB_URL").is_ok_and(|s| !s.is_empty())
        {
            return Err("a reporting member cannot also be a cluster gateway".into());
        }
        Self::configure(&value)
    }

    fn configure(value: &str) -> Result<Self, String> {
        let mut gateway = Self::default();
        if value.trim().is_empty() {
            return Ok(gateway);
        }
        for entry in value.split(',') {
            let (id, raw) = entry.trim().split_once('=').ok_or(INVALID)?;
            let id = id.parse::<i64>().map_err(|_| INVALID)?;
            let origin = Url::parse(raw).map_err(|_| INVALID)?;
            if id <= 0
                || gateway.nodes.len() >= MAX_NODES
                || !origin.has_host()
                || !origin.username().is_empty()
                || origin.password().is_some()
                || origin.path() != "/"
                || origin.query().is_some()
                || origin.fragment().is_some()
                || !matches!(
                    (origin.scheme(), origin.host_str()),
                    ("https", _) | ("http", Some("127.0.0.1" | "[::1]"))
                )
                || gateway
                    .nodes
                    .iter()
                    .any(|n| n.id == id || n.origin == origin)
            {
                return Err(INVALID.into());
            }
            gateway.nodes.push(Arc::new(Node {
                id,
                origin,
                stats: Mutex::default(),
            }));
        }
        fqapi_core::upstream::http::ensure_crypto_provider();
        gateway.client = Some(
            Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(2))
                .build()
                .map_err(|_| "cannot create cluster client")?,
        );
        Ok(gateway)
    }

    pub(super) async fn refresh(&self, store: &Store) {
        if self.client.is_none() {
            return;
        }
        let _guard = self.refresh_lock.lock().await;
        let inventory = match store.routing_samples().await {
            Ok(data) => data,
            Err(e) => {
                log::warn!("cluster membership unavailable: {e}");
                Default::default()
            }
        };
        for node in &self.nodes {
            let mut s = node.stats();
            let Some((seen, m)) = inventory.get(&node.id) else {
                s.seen = None;
                s.probe = None;
                s.boot = None;
                continue;
            };
            if s.boot.as_ref() != Some(&m.boot) || !s.fresh() {
                s.boot = Some(m.boot.clone());
                s.probe = None;
                s.retry = None;
                s.latency_ms = None;
            }
            if m.disabled || m.draining || m.overloaded {
                s.seen = None;
                s.probe = None;
                continue;
            }
            s.seen = Some(*seen);
            let pressure = m.cpu.unwrap_or_default().max(m.memory.unwrap_or_default());
            s.load = u64::from(m.active) * 12
                + u64::from(m.queued) * 100
                + pressure as u64
                + m.p95_ms.unwrap_or_default().min(5000) / 50;
        }
    }

    pub(super) async fn monitor(&self, store: &Store, shutdown: &CancellationToken) {
        let Some(client) = &self.client else { return };
        let mut ticks = tokio::time::interval(PROBE_INTERVAL);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _=shutdown.cancelled()=>break,
                _=ticks.tick()=>{}
            }
            self.refresh(store).await;
            let probes =
                futures::future::join_all(self.nodes.iter().map(|node| node.probe(client)));
            tokio::select! {_=shutdown.cancelled()=>break,_=probes=>{}}
        }
    }

    pub(super) fn snapshot(&self) -> Value {
        let backends: Vec<_> = self
            .nodes
            .iter()
            .map(|n| {
                let s = n.stats();
                let cooldown = s.retry.map_or(0, |t| {
                    t.saturating_duration_since(Instant::now())
                        .as_millis()
                        .div_ceil(1000) as u64
                });
                json!({
                    "id": n.id, "eligible": s.eligible(), "inflight": s.inflight,
                    "latency_ms": s.latency_ms, "requests": s.requests,
                    "failures": s.failures, "cooldown": cooldown
                })
            })
            .collect();
        json!({
            "enabled": self.client.is_some(), "backends": backends,
            "forwarded": self.forwarded.load(Relaxed),
            "failovers": self.failovers.load(Relaxed), "local": self.local.load(Relaxed)
        })
    }

    // Called only after signature, replay, instance policy and route checks.
    pub(crate) fn prepare(&self, uri: &Uri, parsed: &auth::ParsedHmacHeaders) -> Option<Read> {
        self.client.as_ref()?;
        let path = uri.path();
        if !matches!(
            super::analytics::route(path),
            "search"
                | "search_predict"
                | "hot_search"
                | "search_cue"
                | "directory"
                | "directory_all_infos"
                | "book"
                | "book_multi_detail"
                | "book_update_query"
                | "book_detail_legacy"
                | "book_extra"
                | "novel_detail"
                | "category_front"
                | "rank_data"
                | "author_info"
                | "author_bookshelf"
                | "item_info"
        ) || Params::parse(uri.query().unwrap_or("")).contains("session_id")
        {
            return None;
        }
        let target = uri.path_and_query()?.as_str();
        // Never normalize a signed path or query when converting it to a URL.
        let check = Url::parse(&format!("https://localhost{target}")).ok()?;
        if check.as_str().strip_prefix("https://localhost")? != target {
            return None;
        }
        let mut headers = HeaderMap::new();
        for (name, value) in [
            (auth::HEADER_TIMESTAMP, parsed.timestamp_raw.as_str()),
            (auth::HEADER_NONCE, &parsed.nonce),
            (auth::HEADER_INSTANCE, &parsed.instance),
            (auth::HEADER_SIGNATURE, &hex::encode(parsed.signature)),
            (HOP, "1"),
        ] {
            headers.insert(name, value.parse().ok()?);
        }
        Some(Read {
            target: target.to_owned(),
            headers,
        })
    }

    fn reserve(&self, exclude: Option<i64>) -> Option<Lease> {
        let len = self.nodes.len();
        if len == 0 {
            return None;
        }
        let index = self.cursor.fetch_add(1, Relaxed) as usize % len;
        let node = self
            .nodes
            .iter()
            .cycle()
            .skip(index)
            .take(len)
            .filter_map(|n| {
                let s = n.stats();
                (Some(n.id) != exclude && s.eligible()).then(|| (s.score(), n))
            })
            .min_by_key(|(score, _)| *score)?
            .1;
        let mut s = node.stats();
        if !s.eligible() {
            return None;
        }
        s.inflight += 1;
        s.requests += 1;
        Some(Lease(node.clone()))
    }

    pub(crate) async fn forward(&self, request: Read, budget: Duration) -> Option<Response> {
        let client = self.client.as_ref()?;
        let mut exclude = None;
        let deadline = Instant::now() + budget;
        for _ in 0..2 {
            let Some(lease) = self.reserve(exclude) else {
                break;
            };
            let started = Instant::now();
            let timeout = (budget / 2).min(deadline.saturating_duration_since(started));
            let result = fetch(client, &lease.0.origin, &request, timeout).await;
            let mut s = lease.0.stats();
            if let Some(response) = result {
                let ms = started.elapsed().as_millis() as u64;
                s.latency_ms = Some(s.latency_ms.map_or(ms, |old| (old * 3 + ms) / 4));
                self.forwarded.fetch_add(1, Relaxed);
                return Some(response);
            }
            s.failures += 1;
            s.retry = Some(Instant::now() + Duration::from_secs(15));
            self.failovers.fetch_add(1, Relaxed);
            exclude = Some(lease.0.id);
            if Instant::now() >= deadline {
                break;
            }
        }
        self.local.fetch_add(1, Relaxed);
        None
    }
}

async fn fetch(client: &Client, origin: &Url, read: &Read, timeout: Duration) -> Option<Response> {
    let url = origin.join(&read.target).ok()?;
    if url.origin() != origin.origin() {
        return None;
    }
    let r = client
        .get(url)
        .timeout(timeout)
        .headers(read.headers.clone())
        .send()
        .await
        .ok()?;
    let status = r.status();
    if status.is_server_error() || status.is_redirection() {
        return None;
    }
    let mut out = Response::builder()
        .status(status)
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8");
    for name in [header::RETRY_AFTER.as_str(), auth::HEADER_SERVER_TIME] {
        if let Some(val) = r.headers().get(name) {
            out = out.header(name, val)
        }
    }
    // Respect terminal policy responses even if an edge proxy replaced the JSON.
    let is_json = r
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"));
    if is_json {
        if let Some(data) = read_body(r, MAX_RESPONSE).await {
            return out.body(Body::from(data)).ok();
        }
    }
    // A rejected request must not be retried on another server if reading
    // the error body timed out, exceeded the limit or failed partway through.
    if status.is_client_error() {
        return out
            .body(Body::from(
                r#"{"success":false,"error":"request rejected by cluster member"}"#,
            ))
            .ok();
    }
    None
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response.content_length().is_some_and(|n| n > limit as u64) {
        return None;
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if data.len() + chunk.len() > limit {
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    Some(data)
}
