use super::*;
use futures::poll;

#[tokio::test]
async fn fifo_and_hot_limits_preserve_active_slots_and_oldest_waiters() {
    let gate = Admission::default();
    let stop = CancellationToken::new();
    gate.configure(1, 3, 3000);
    let first = gate.acquire(false, &stop).await.unwrap();
    let mut second = Box::pin(gate.acquire(false, &stop));
    let mut third = Box::pin(gate.acquire(false, &stop));
    let mut fourth = Box::pin(gate.acquire(false, &stop));
    assert!(poll!(&mut second).is_pending());
    assert!(poll!(&mut third).is_pending());
    assert!(poll!(&mut fourth).is_pending());
    assert_eq!(gate.snapshot()["queued"], 3);
    assert_eq!(
        gate.acquire(false, &stop).await.err(),
        Some(Denial::QueueFull)
    );
    gate.configure(2, 1, 3000);
    let second = second.await.unwrap();
    assert!(second.was_queued());
    assert_eq!(fourth.await.err(), Some(Denial::QueueFull));
    assert!(poll!(&mut third).is_pending());
    gate.configure(1, 1, 3000);
    drop(first);
    assert!(poll!(&mut third).is_pending());
    drop(second);
    let third = third.await.unwrap();
    assert_eq!(gate.snapshot()["active"], 1);
    gate.configure(0, 0, 3000);
    let unlimited = gate.acquire(false, &stop).await.unwrap();
    assert_eq!(gate.snapshot()["active"], 2);
    drop((third, unlimited));
    assert_eq!(gate.snapshot()["active"], 0);
    assert_eq!(gate.snapshot()["rejected"], 2);
}

#[tokio::test]
async fn cancellation_before_and_after_handoff_releases_slots() {
    let gate = Admission::default();
    let stop = CancellationToken::new();
    gate.configure(1, 2, 3000);
    let first = gate.acquire(false, &stop).await.unwrap();
    let mut cancelled = Box::pin(gate.acquire(false, &stop));
    assert!(poll!(&mut cancelled).is_pending());
    drop(cancelled);
    assert_eq!(gate.snapshot()["queued"], 0);
    let mut assigned = Box::pin(gate.acquire(false, &stop));
    let mut next = Box::pin(gate.acquire(false, &stop));
    assert!(poll!(&mut assigned).is_pending());
    assert!(poll!(&mut next).is_pending());
    drop(first);
    assert_eq!(gate.snapshot()["queued"], 1);
    drop(assigned);
    let next = next.await.unwrap();
    let mut last = Box::pin(gate.acquire(false, &stop));
    assert!(poll!(&mut last).is_pending());
    stop.cancel();
    assert_eq!(last.await.err(), Some(Denial::ShuttingDown));
    assert_eq!(gate.snapshot()["queued"], 0);
    drop(next);
    assert_eq!(gate.snapshot()["active"], 0);
}

#[tokio::test]
async fn overload_preserves_health_and_drain_releases_all_waiters() {
    let gate = Admission::default();
    let stop = CancellationToken::new();
    gate.configure(1, 2, 3000);
    let first = gate.acquire(false, &stop).await.unwrap();
    let mut queued = Box::pin(gate.acquire(false, &stop));
    let mut health = Box::pin(gate.acquire(true, &stop));
    assert!(poll!(&mut queued).is_pending());
    assert!(poll!(&mut health).is_pending());
    gate.set_overloaded(true);
    assert_eq!(queued.await.err(), Some(Denial::Overloaded));
    assert!(poll!(&mut health).is_pending());
    assert_eq!(
        gate.acquire(false, &stop).await.err(),
        Some(Denial::Overloaded)
    );
    gate.set_draining(true);
    assert_eq!(health.await.err(), Some(Denial::Draining));
    assert_eq!(gate.snapshot()["queued"], 0);
    assert_eq!(gate.snapshot()["active"], 1);
    drop(first);
    assert_eq!(
        gate.acquire(true, &stop).await.err(),
        Some(Denial::Draining)
    );
    gate.set_draining(false);
    drop(gate.acquire(true, &stop).await.unwrap());
    gate.set_overloaded(false);
    drop(gate.acquire(false, &stop).await.unwrap());
    assert_eq!(gate.snapshot()["active"], 0);
}

#[tokio::test]
async fn streamed_media_holds_capacity_and_rejections_do_not_dispatch() {
    use crate::admin::Control;
    use crate::app::{build_router_with_state, AppState};
    use crate::auth::{compute_hmac_hex, instance_dir_key, signed_src_message, unix_now_secs};
    use crate::config::ServerConfig;
    use crate::instances::InstanceRegistry;
    use axum::body::{to_bytes, Body};
    use axum::extract::ConnectInfo;
    use axum::http::{Request, StatusCode};
    use std::net::SocketAddr;
    use tower::ServiceExt;

    let dir = std::env::temp_dir().join(format!("admission-{}", rand::random::<u64>()));
    let id = "0123456789abcdef0123456789abcdef";
    let filename = format!("img_{}.jpg", "a".repeat(64));
    let src = dir.join("instances").join(instance_dir_key(id)).join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join(&filename), b"test image").unwrap();
    let secret = "media-control-test";
    let mut cfg = ServerConfig::for_test(secret);
    cfg.data_dir = dir.clone();
    let registry = Arc::new(InstanceRegistry::for_test(dir.clone(), 1, None));
    let mut app = AppState::new(registry.clone(), cfg, CancellationToken::new());
    let control = Control::open(&app).await.unwrap();
    app.control = Some(control.clone());
    let gate = &control.admission;
    gate.configure(1, 0, 3000);
    let router = build_router_with_state(app);
    let exp = (unix_now_secs() + 300).to_string();
    let sig = compute_hmac_hex(secret, &signed_src_message(&exp, id));
    let path = format!("/_signed/{exp}/{id}/{sig}/src/{filename}");
    let get = |uri: &str| {
        let req = Request::get(uri)
            .extension(ConnectInfo(
                "127.0.0.1:12001".parse::<SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap();
        router.clone().oneshot(req)
    };
    let first = get(&path).await.unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(gate.snapshot()["active"], 1);
    assert_eq!(
        get("/health").await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let full = get(&path).await.unwrap();
    assert_eq!(full.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(full.headers()["retry-after"], "1");
    drop(full);
    gate.configure(1, 1, 10);
    let timeout = get(&path).await.unwrap();
    assert_eq!(timeout.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(timeout.headers()["retry-after"], "1");
    drop(timeout);
    assert_eq!(gate.snapshot()["timed_out"], 1);
    assert_eq!(gate.snapshot()["rejected"], 1);
    assert_eq!(gate.snapshot()["queued"], 0);
    gate.set_overloaded(true);
    assert_eq!(get("/healthz").await.unwrap().status(), StatusCode::OK);
    assert_eq!(
        get(&path).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    gate.set_overloaded(false);
    gate.set_draining(true);
    let probe = get("/healthz").await.unwrap();
    assert_eq!(probe.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        to_bytes(probe.into_body(), 64).await.unwrap(),
        r#"{"status":"draining"}"#
    );
    assert_eq!(
        get(&path).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(to_bytes(first.into_body(), 64).await.unwrap(), "test image");
    assert_eq!(gate.snapshot()["active"], 0);
    assert_eq!(registry.snapshot().await[0]["requests"], 1);
    gate.set_draining(false);
    gate.configure(1, 1, 3000);
    let media = get(&path).await.unwrap();
    assert_eq!(media.status(), StatusCode::OK);
    let mut waiting = Box::pin(get(&path));
    assert!(poll!(&mut waiting).is_pending());
    assert_eq!(gate.snapshot()["queued"], 1);
    std::fs::write(dir.join("DISABLED"), b"").unwrap();
    drop(media);
    let denied = waiting.await.unwrap();
    assert_eq!(denied.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        String::from_utf8(to_bytes(denied.into_body(), 128).await.unwrap().to_vec())
            .unwrap()
            .contains("server disabled")
    );
    assert_eq!(registry.snapshot().await[0]["requests"], 2);
    assert_eq!(gate.snapshot()["active"], 0);
    drop(router);
    registry.retire_all().await;
    drop(control);
    std::fs::remove_dir_all(dir).unwrap();
}
