//! Detached pool repairs honor the caller's breaker without attributing
//! maintenance traffic to the request which picked a ready identity.
mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{pool_json, MockReply, MockUpstream, TempDir};
use fqapi_core::device::DevicePool;
use fqapi_core::upstream::http::observer::{with_gate, Gate, Sample, Service};
use tokio::sync::Notify;

#[derive(Default)]
struct ClosedGate {
    rejected: Notify,
    attempts: AtomicUsize,
}

impl Gate for ClosedGate {
    fn admit(&self, _: Service) -> Option<u64> {
        self.attempts.fetch_add(1, Ordering::Relaxed);
        self.rejected.notify_one();
        None
    }

    fn finish(&self, _: u64, _: Sample) {
        panic!("a rejected request has no ticket");
    }
}

#[tokio::test]
async fn mixed_history_background_refill_keeps_gate_but_not_request_samples() {
    let upstream = MockUpstream::start(|_| MockReply::status(503)).await;
    let dir = TempDir::new("background-gate");
    let mut seed: serde_json::Value = serde_json::from_str(&pool_json(5)).unwrap();
    seed["android"][0]["secret_key"] = serde_json::json!("");
    let path = dir.write("device_pool.json", &seed.to_string());
    let pool = DevicePool::with_mock_origin(path, upstream.origin.clone())
        .await
        .unwrap();
    let gate = Arc::new(ClosedGate::default());
    let samples = Arc::new(AtomicUsize::new(0));
    let sink = samples.clone();
    let device = with_gate(
        move |_| {
            sink.fetch_add(1, Ordering::Relaxed);
        },
        Some(gate.clone()),
        pool.get(),
    )
    .await
    .unwrap();
    assert_eq!(device.device_id, "0000000000000001");
    // The original scope has ended. A fast rejection is retained by Notify.
    tokio::time::timeout(Duration::from_secs(5), gate.rejected.notified())
        .await
        .expect("the detached repair must ask the breaker for admission");
    assert_eq!(gate.attempts.load(Ordering::Relaxed), 1);
    assert_eq!(samples.load(Ordering::Relaxed), 0);
    assert!(upstream.requests().is_empty());
    assert_eq!(pool.ready_count().await, 4);
    upstream.shutdown();
}
