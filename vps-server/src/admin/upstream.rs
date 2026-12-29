//! Transport outcomes of the actual upstream attempts under a VPS request.
//! Never infer upstream results from the HTTP response sent to the client.
mod circuit;

use circuit::Breakers;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fqapi_core::upstream::http::observer::{self, Outcome, Sample, Service};
use serde_json::{json, Value};

const MAX_DETAILS: usize = 20;

fn name(service: Service) -> &'static str {
    match service {
        Service::Novel => "小说接口",
        Service::Reading => "阅读服务",
        Service::Playback => "播放接口",
        Service::Images => "图片资源",
        Service::Video => "视频下载",
        Service::Registration => "设备注册",
        Service::Shuqi => "书旗接口",
        Service::Other => "其他",
    }
}

fn description(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Success => "成功",
        Outcome::HttpError => "HTTP 错误",
        Outcome::Network => "网络错误",
        Outcome::Timeout => "超时",
        Outcome::Cancelled => "已取消",
        Outcome::TooLarge => "响应超限",
        Outcome::LocalIo => "本地写入失败",
        Outcome::Rejected => "上游熔断",
    }
}

#[derive(Default)]
struct Counters {
    requests: u64,
    errors: u64,
    timeouts: u64,
    cancelled: u64,
    elapsed: Duration,
    consecutive_failures: u64,
    last_seen: Option<i64>,
}

impl Counters {
    fn record(&mut self, sample: Sample) {
        self.requests += 1;
        self.errors += u64::from(sample.outcome != Outcome::Success);
        self.timeouts += u64::from(sample.outcome == Outcome::Timeout);
        self.cancelled += u64::from(sample.outcome == Outcome::Cancelled);
        self.elapsed += sample.elapsed;
        match sample.outcome {
            // A local cancellation, file error or size cap says nothing about
            // reachability and must not refresh stale upstream observations.
            Outcome::Cancelled | Outcome::LocalIo | Outcome::TooLarge | Outcome::Rejected => return,
            Outcome::Success => self.consecutive_failures = 0,
            Outcome::Network | Outcome::Timeout | Outcome::HttpError => {
                self.consecutive_failures += 1;
            }
        }
        self.last_seen = Some(crate::auth::unix_now_secs());
    }
}

#[derive(Default)]
pub(crate) struct Monitor {
    totals: Arc<Mutex<BTreeMap<Service, Counters>>>,
    breakers: Arc<Breakers>,
}

impl Monitor {
    pub(super) fn configure(&self, failures: u32, cooldown_secs: u64) {
        self.breakers.configure(failures, cooldown_secs);
    }

    pub(crate) fn snapshot(&self) -> Value {
        let totals = self.totals.lock().unwrap_or_else(|e| e.into_inner());
        Value::Array(
            totals
                .iter()
                .map(|(&service, row)| {
                    let (circuit, retry_after_secs, rejected) = self.breakers.status(service);
                    json!({
                        "name":name(service),
                        "requests":row.requests,
                        "errors":row.errors,
                        "avg_ms":row.elapsed.as_secs_f64()*1000.0 / row.requests as f64,
                        "timeouts":row.timeouts,
                        "cancelled":row.cancelled,
                        "consecutive_failures":row.consecutive_failures,
                        "last_seen":row.last_seen,
                        "circuit":circuit,
                        "retry_after_secs":retry_after_secs,
                        "rejected":rejected,
                    })
                })
                .collect(),
        )
    }

    /// Each retry counts in totals. Keep only the first 20 completions for
    /// the individual request, even if a chapter fans out into many images.
    pub(crate) async fn observe<T>(&self, work: impl Future<Output = T>) -> (T, Value) {
        let totals = self.totals.clone();
        let samples = Arc::new(Mutex::new(Vec::new()));
        let sink = samples.clone();
        let output = observer::with_gate(
            move |sample| {
                crate::pool_observation::finished(sample);
                if sample.outcome != Outcome::Rejected {
                    totals
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .entry(sample.service)
                        .or_default()
                        .record(sample);
                }
                let mut rows = sink.lock().unwrap_or_else(|e| e.into_inner());
                if rows.len() < MAX_DETAILS {
                    rows.push(sample);
                }
            },
            Some(self.breakers.clone()),
            work,
        )
        .await;
        let mut samples = samples.lock().unwrap_or_else(|e| e.into_inner());
        let rows = samples
            .drain(..)
            .map(|sample| {
                json!({
                    "name":name(sample.service),
                    "status":sample.status,
                    "elapsed_ms":sample.elapsed.as_millis() as u64,
                    "result":description(sample.outcome),
                })
            })
            .collect();
        (output, Value::Array(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fqapi_core::upstream::{HttpTransport, TransportError};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // A loopback origin with a truncated body, a deliberately stalled body,
    // and ordinary complete responses. No third-party service is contacted.
    async fn origin() -> (String, tokio::task::JoinHandle<()>, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let received = count.clone();
        let task = tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                received.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = socket.read(&mut buf).await.unwrap();
                    let request = &buf[..n];
                    let stall = request.starts_with(b"GET /stall");
                    let partial = stall || request.starts_with(b"GET /partial");
                    let status = if request.starts_with(b"GET /missing") {
                        "404 Missing"
                    } else if request.starts_with(b"GET /failure") {
                        "503 Unavailable"
                    } else {
                        "200 OK"
                    };
                    let len = if partial { 200 } else { 2 };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {len}\r\n\r\nok"
                    );
                    if socket.write_all(response.as_bytes()).await.is_ok() && stall {
                        let _ = socket.read(&mut buf).await;
                    }
                });
            }
        });
        (format!("http://{addr}"), task, count)
    }

    #[tokio::test]
    async fn open_circuit_blocks_before_connecting_and_does_not_inflate_attempts() {
        let (url, server, count) = origin().await;
        let client = HttpTransport::new(5).unwrap();
        let monitor = Monitor::default();
        monitor.configure(2, 30);
        let failure = format!("{url}/failure");
        for _ in 0..2 {
            let (result, _) = monitor
                .observe(client.request("GET", &failure, &[], None, None))
                .await;
            assert_eq!(result.unwrap().status, 503);
        }
        let get = || client.request("GET", &url, &[], None, None);
        let (result, rows) = monitor.observe(get()).await;
        assert!(matches!(result, Err(TransportError::CircuitOpen(_))));
        assert_eq!(rows[0]["result"], "上游熔断");
        let snapshot = monitor.snapshot();
        assert_eq!(snapshot[0]["circuit"], "open");
        assert!(snapshot[0]["retry_after_secs"].as_u64().unwrap() > 0);
        assert_eq!(snapshot[0]["requests"], 2);
        assert_eq!(snapshot[0]["errors"], 2);
        assert_eq!(snapshot[0]["rejected"], 1);
        assert_eq!(count.load(Ordering::Relaxed), 2);
        assert_eq!(get().await.unwrap().status, 200);
        monitor.configure(0, 30);
        assert_eq!(monitor.observe(get()).await.0.unwrap().status, 200);
        assert_eq!(monitor.snapshot()[0]["requests"], 3);
        assert_eq!(count.load(Ordering::Relaxed), 4);
        server.abort();
    }

    #[tokio::test]
    async fn cancelled_half_open_exchange_releases_the_probe() {
        let (url, server, count) = origin().await;
        let client = HttpTransport::new(5).unwrap();
        let monitor = Monitor::default();
        monitor.configure(1, 0);
        let failure = format!("{url}/failure");
        let stall = format!("{url}/stall");
        let (result, _) = monitor
            .observe(client.request("GET", &failure, &[], None, None))
            .await;
        assert_eq!(result.unwrap().status, 503);
        assert_eq!(monitor.snapshot()[0]["circuit"], "half_open");
        let probe = monitor.observe(client.request("GET", &stall, &[], None, None));
        tokio::select! {
            _ = probe => panic!("probe should remain in flight"),
            result = tokio::time::timeout(Duration::from_secs(2), async {
                while count.load(Ordering::Relaxed) < 2 {
                    tokio::task::yield_now().await;
                }
                let (result, _) = monitor.observe(client.request("GET", &url, &[], None, None)).await;
                assert!(matches!(result, Err(TransportError::CircuitOpen(_))));
            }) => result.expect("probe must reach origin and concurrent request must fail fast")
        }
        assert_eq!(monitor.snapshot()[0]["rejected"], 1);
        assert_eq!(monitor.snapshot()[0]["cancelled"], 1);
        let (result, _) = monitor
            .observe(client.request("GET", &url, &[], None, None))
            .await;
        assert_eq!(result.unwrap().status, 200);
        assert_eq!(monitor.snapshot()[0]["circuit"], "closed");
        assert_eq!(count.load(Ordering::Relaxed), 3);
        server.abort();
    }

    #[tokio::test]
    async fn attempts_are_scoped_redacted_and_bounded() {
        let (url, server, _) = origin().await;
        let client = HttpTransport::new(5).unwrap();
        let monitor = Monitor::default();
        let other = Monitor::default();
        let private = format!("{url}/private?query=private");
        let missing = format!("{url}/missing");
        let partial = format!("{url}/partial");
        let get = |url: String| {
            let client = &client;
            async move { client.request("GET", &url, &[], None, None).await }
        };
        get(private.clone()).await.unwrap();
        assert_eq!(monitor.snapshot(), json!([]));
        let ((_, rows), (result, other_rows)) = tokio::join!(
            monitor.observe(async {
                for _ in 0..21 {
                    get(private.clone()).await.unwrap();
                }
                assert!(get(partial).await.is_err());
            }),
            other.observe(get(missing))
        );
        assert_eq!(rows.as_array().unwrap().len(), 20);
        assert_eq!(rows[0]["status"], 200);
        assert_eq!(rows[0]["result"], "成功");
        assert!(!rows.to_string().contains("private"));
        assert!(!rows.to_string().contains("127.0.0.1"));
        assert_eq!(monitor.snapshot()[0]["requests"], 22);
        assert_eq!(monitor.snapshot()[0]["errors"], 1);
        assert_eq!(result.unwrap().status, 404);
        assert_eq!(other_rows[0]["status"], 404);
        assert_eq!(other.snapshot()[0]["errors"], 1);
        assert_eq!(other.snapshot()[0]["consecutive_failures"], 1);
        other.observe(get(private)).await.0.unwrap();
        assert_eq!(other.snapshot()[0]["consecutive_failures"], 0);
        assert!(other.snapshot()[0]["last_seen"].is_number());
        server.abort();
    }

    #[tokio::test]
    async fn body_timeouts_are_distinct_from_cancellation() {
        let (url, server, _) = origin().await;
        let url = format!("{url}/stall");
        let client = HttpTransport::new(10).unwrap();
        let monitor = Monitor::default();
        let budget = Duration::from_millis(500);
        let (timed, rows) = monitor
            .observe(client.request("GET", &url, &[], None, Some(budget)))
            .await;
        assert!(timed.is_err());
        assert_eq!(rows[0]["result"], "超时");
        let (dropped, rows) = monitor
            .observe(tokio::time::timeout(
                budget,
                client.request("GET", &url, &[], None, None),
            ))
            .await;
        assert!(dropped.is_err());
        assert_eq!(rows[0]["result"], "已取消");
        assert_eq!(monitor.snapshot()[0]["timeouts"], 1);
        assert_eq!(monitor.snapshot()[0]["cancelled"], 1);
        assert_eq!(monitor.snapshot()[0]["errors"], 2);
        assert_eq!(monitor.snapshot()[0]["consecutive_failures"], 1);
        server.abort();
    }
}
