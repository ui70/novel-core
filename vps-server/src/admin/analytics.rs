//! Live diagnostics are bounded and contain no client-supplied strings.
use super::{error, AdminState};
use crate::auth::unix_now_secs;
use crate::metrics::{category, Latency, Outcome};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{sse::Event, IntoResponse, Response, Sse},
    Json,
};
use fqapi_core::endpoints::{router::match_rest_path, Params};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const CAPACITY: usize = 200;

// Group aliases by the same operation as dispatch(). RouteMatch.api can
// only be a static name from the core, even for a rejected request.
pub(crate) fn route(path: &str) -> &'static str {
    match path {
        "/health" => "health",
        "/healthz" => "healthz",
        "/api/v1/account/fanqie/history" => "account_history",
        "/api/v1/account/fanqie/library" => "account_library",
        "/src" | "/_signed" => "media",
        p if p.starts_with("/src/") || p.starts_with("/_signed/") => "media",
        _ => match_rest_path(path, &Params::default()).map_or("unknown", |m| m.api),
    }
}

pub(crate) fn method(raw: &str) -> &'static str {
    match raw {
        "GET" => "GET",
        "POST" => "POST",
        "HEAD" => "HEAD",
        "PUT" => "PUT",
        "PATCH" => "PATCH",
        "DELETE" => "DELETE",
        "OPTIONS" => "OPTIONS",
        _ => "OTHER",
    }
}

fn reason(status: u16, outcome: Outcome) -> Option<&'static str> {
    if (200..400).contains(&status) {
        return None;
    }
    Some(match (outcome, status) {
        (Outcome::Disabled, _) => "主动停用",
        (Outcome::Draining, _) => "维护排空",
        (Outcome::Overloaded, _) => "过载保护",
        (Outcome::QueueFull, _) => "排队已满",
        (Outcome::QueueTimeout, _) => "排队超时",
        (Outcome::ShuttingDown, _) => "服务关停",
        (Outcome::GlobalLimit, _) => "全局限流",
        (Outcome::InstanceLimit, _) => "实例限流",
        (Outcome::Gateway, 401) => "鉴权失败",
        (Outcome::Gateway, 403) => "访问受限",
        (Outcome::Gateway, 408) => "请求体超时",
        (Outcome::Gateway, 503) => "网关不可用",
        (_, 404) => "资源或接口不存在",
        (_, 405) => "方法不支持",
        (_, 413) => "请求体过大",
        (_, 429) => "业务限流",
        (_, 408 | 504) => "请求超时",
        (_, 400..500) => "其他客户端错误",
        (_, 502) => "网关响应异常",
        (_, 503) => "服务不可用",
        _ => "其他服务错误",
    })
}

#[derive(Serialize)]
struct Stage {
    name: &'static str,
    elapsed_ms: f64,
}

pub(crate) struct Stages {
    active: Option<(&'static str, Instant)>,
    rows: Vec<Stage>,
}

impl Stages {
    pub(crate) fn new(started: Instant, enabled: bool) -> Self {
        Self {
            active: enabled.then_some(("入口检查", started)),
            rows: vec![],
        }
    }
    pub(crate) fn begin(&mut self, name: &'static str) {
        if self.active.is_some() {
            let now = Instant::now();
            self.end(now);
            self.active = Some((name, now));
        }
    }
    pub(crate) fn end(&mut self, now: Instant) {
        if let Some((name, at)) = self.active.take() {
            self.rows.push(Stage {
                name,
                elapsed_ms: (now - at).as_secs_f64() * 1000.0,
            });
        }
    }
}

pub(crate) struct Completed<'a> {
    pub id: &'a str,
    pub path: &'a str,
    pub method: &'a str,
    pub route: &'static str,
    pub key: Option<&'a str>,
    pub status: u16,
    pub outcome: Outcome,
    pub elapsed: Duration,
    pub stages: Stages,
    pub upstream: Value,
}

#[derive(Clone, Default)]
struct Performance {
    latency: Latency,
    errors: u64,
}

#[derive(Default)]
struct Data {
    routes: BTreeMap<&'static str, Performance>,
    errors: BTreeMap<&'static str, (u64, i64)>,
    rows: VecDeque<Arc<Value>>,
}

pub(crate) struct Analytics {
    data: Mutex<Data>,
    events: broadcast::Sender<Arc<Value>>,
}

impl Default for Analytics {
    fn default() -> Self {
        Self {
            data: Mutex::default(),
            events: broadcast::channel(CAPACITY).0,
        }
    }
}

impl Analytics {
    pub(crate) fn record(&self, r: Completed<'_>) {
        let now = unix_now_secs();
        let cause = reason(r.status, r.outcome);
        let row = Arc::new(json!({
            "time":now,"id":r.id,"method":method(r.method),"route":r.route,
            "category":category(r.path),"key":r.key,"status":r.status,"reason":cause,
            "elapsed_ms":r.elapsed.as_secs_f64()*1000.0,"stages":r.stages.rows,"upstream":r.upstream,
        }));
        let mut data = self.data.lock().unwrap_or_else(|e| e.into_inner());
        let perf = data.routes.entry(r.route).or_default();
        perf.latency.observe(r.elapsed);
        if let Some(reason) = cause {
            perf.errors += 1;
            let entry = data.errors.entry(reason).or_default();
            entry.0 += 1;
            entry.1 = now;
        }
        if data.rows.len() == CAPACITY {
            data.rows.pop_back();
        }
        data.rows.push_front(row.clone());
        // Send under the same lock as subscribe() so there is no gap or
        // duplicated event between a snapshot and the next live record.
        let _ = self.events.send(row);
    }
    pub(super) fn recent(&self) -> Vec<Value> {
        let rows = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows
            .clone();
        rows.into_iter().map(|v| (*v).clone()).collect()
    }
    fn subscribe(&self) -> (broadcast::Receiver<Arc<Value>>, Event) {
        let (rx, rows) = {
            let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            (self.events.subscribe(), data.rows.clone())
        };
        let refs: Vec<_> = rows.iter().map(Arc::as_ref).collect();
        (
            rx,
            Event::default()
                .event("reset")
                .json_data(refs)
                .expect("valid JSON rows"),
        )
    }
    pub(super) fn recent_failures(&self) -> Vec<Value> {
        let rows = self
            .data
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rows
            .clone();
        rows.iter()
            .filter(|r| r["status"].as_u64().is_some_and(|s| s >= 400))
            .take(20)
            .map(|r| {
                let mut record = request_summary(r);
                record["reason"] = r["reason"].clone();
                record
            })
            .collect()
    }

    pub(super) fn snapshot(&self) -> Value {
        let (routes, errors, rows) = {
            let data = self.data.lock().unwrap_or_else(|e| e.into_inner());
            (data.routes.clone(), data.errors.clone(), data.rows.clone())
        };
        let mut routes:Vec<_>=routes.into_iter().map(|(name,p)|json!({
            "route":name,"requests":p.latency.requests,"errors":p.errors,
            "avg_ms":p.latency.average(),"p95_ms":p.latency.percentile(95),"p99_ms":p.latency.percentile(99)
        })).collect();
        routes.sort_by_key(|r| std::cmp::Reverse(r["requests"].as_u64()));
        let mut errors: Vec<_> = errors
            .into_iter()
            .map(|(reason, (count, last))| json!({"reason":reason,"count":count,"last_seen":last}))
            .collect();
        errors.sort_by_key(|e| std::cmp::Reverse(e["count"].as_u64()));
        let mut rows = Vec::from(rows);
        rows.sort_by(|a, b| {
            b["elapsed_ms"]
                .as_f64()
                .unwrap_or_default()
                .total_cmp(&a["elapsed_ms"].as_f64().unwrap_or_default())
        });
        let slow: Vec<_> = rows.iter().take(5).map(|r| request_summary(r)).collect();
        json!({"routes":routes,"errors":errors,"slow":slow})
    }
}

fn request_summary(r: &Value) -> Value {
    json!({
        "time":r["time"], "method":r["method"], "route":r["route"],
        "status":r["status"], "elapsed_ms":r["elapsed_ms"]
    })
}

pub(super) async fn summary(State(state): State<Arc<AdminState>>) -> Response {
    let mut report = state.control.analytics.snapshot();
    report["upstream"] = state.control.upstream.snapshot();
    report["series"] = state.app.metrics.snapshot()["series"].take();
    if let Some(series) = report["series"].as_array_mut() {
        state.control.store.attach_traffic_minutes(series);
    }
    Json(report).into_response()
}

pub(super) async fn stream(State(state): State<Arc<AdminState>>, headers: HeaderMap) -> Response {
    let Some(id) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请先登录");
    };
    let (rx, first) = state.control.analytics.subscribe();
    // Hold only the public session handle. Recheck on every delivery, and
    // periodically while idle so revocation and shutdown close quiet streams.
    let events = futures::stream::unfold(
        (state, id, rx, Some(first)),
        |(state, id, mut rx, first)| async move {
            let event = if let Some(first) = first {
                first
            } else {
                tokio::select! {
                    biased;
                    _=state.app.shutdown.cancelled()=>return None,
                    row=rx.recv()=>match row {
                        Ok(row)=>Event::default().data(row.to_string()),
                        Err(broadcast::error::RecvError::Closed)=>return None,
                        Err(broadcast::error::RecvError::Lagged(_))=>{
                            let (next,reset)=state.control.analytics.subscribe();
                            rx=next;
                            reset
                        }
                    },
                    _=tokio::time::sleep(Duration::from_secs(5))=>{
                        Event::default().comment("keep-alive")
                    }
                }
            };
            if state.app.shutdown.is_cancelled() || !state.auth.is_active(&id) {
                return None;
            }
            Some((Ok::<_, Infallible>(event), (state, id, rx, None)))
        },
    );
    ([("x-accel-buffering", "no")], Sse::new(events)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_route_names_and_percentiles_survive_log_rotation() {
        let events = Analytics::default();
        let (mut rx, _) = events.subscribe();
        let path = "/api/v1/chapters/private-id";
        for i in 0..300 {
            let ms = match i % 100 {
                0..=94 => 10,
                95..=98 => 100,
                _ => 120_001,
            };
            events.record(Completed {
                id: &i.to_string(),
                path,
                route: route(path),
                method: "CUSTOM-PRIVATE",
                key: None,
                status: 200,
                outcome: Outcome::Dispatched,
                elapsed: Duration::from_millis(ms),
                stages: Stages::new(Instant::now(), false),
                upstream: json!([]),
            });
        }
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(_))
        ));
        let rows = events.recent();
        assert_eq!(rows.len(), CAPACITY);
        assert_eq!(rows[0]["id"], "299");
        assert_eq!(rows.last().unwrap()["id"], "100");
        assert_eq!(rows[0]["method"], "OTHER");
        assert!(!rows[0].to_string().contains("private"));
        let data = events.snapshot();
        assert_eq!(data["slow"].as_array().unwrap().len(), 5);
        assert_eq!(data["slow"][0]["elapsed_ms"], 120001.0);
        assert!(data["slow"][0].get("id").is_none());
        let entry = &data["routes"][0];
        assert_eq!(entry["requests"], 300);
        assert_eq!(entry["p95_ms"], 10);
        assert_eq!(entry["p99_ms"], 100);
        assert_eq!(route("/_signed/private"), "media");
        assert_eq!(route("/src/private.mp4"), "media");
        assert_eq!(route("/private"), "unknown");
    }
}
