use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::Router;
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use vps_server::app::{build_router_with_state, AppState};
use vps_server::auth::{compute_hmac_hex, instance_dir_key, signed_src_message, unix_now_secs};
use vps_server::config::ServerConfig;
use vps_server::instances::InstanceRegistry;

async fn get(app: &Router, uri: &str) -> Response {
    let peer: SocketAddr = "127.0.0.1:12345".parse().unwrap();
    let req = Request::get(uri)
        .extension(ConnectInfo(peer))
        .body(Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

#[tokio::test]
async fn dashboard_observes_only_business_requests_and_consumed_media() {
    let dir = std::env::temp_dir().join(format!("vps-metrics-{}", rand::random::<u64>()));
    let secret = "test-metrics-shared-secret";
    let id = "0123456789abcdef0123456789abcdef";
    let mut config = ServerConfig::for_test(secret);
    config.data_dir = dir.clone();
    config.rate_limit_rps = 1;
    config.rate_limit_burst = 2;
    let registry = Arc::new(InstanceRegistry::for_test(dir.clone(), 2, None));
    let paths = registry.paths_for(id);
    std::fs::create_dir_all(&paths.src_dir).unwrap();
    std::fs::write(paths.src_dir.join("private.jpg"), b"image").unwrap();
    let state = AppState::new(registry.clone(), config, CancellationToken::new());
    let app = build_router_with_state(state.clone());
    assert_eq!(get(&app, "/healthz").await.status(), StatusCode::OK);
    assert_eq!(state.metrics.snapshot()["requests"], 0);
    assert_eq!(
        get(&app, "/api/v1/search?query=private").await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(registry.snapshot().await.is_empty());

    let exp = (unix_now_secs() + 60).to_string();
    let sig = compute_hmac_hex(secret, &signed_src_message(&exp, id));
    let uri = format!("/_signed/{exp}/{id}/{sig}/src/private.jpg");
    let media = get(&app, &uri).await;
    assert_eq!(media.status(), StatusCode::OK);
    assert_eq!(state.metrics.snapshot()["media_bytes"], 0);
    let bytes = media.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(bytes.as_ref(), b"image");
    assert_eq!(state.metrics.snapshot()["media_bytes"], 5);
    let rows = registry.snapshot().await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["key"], instance_dir_key(id));
    assert_eq!(rows[0]["requests"], 1);
    assert_eq!(rows[0]["devices"], 0);
    assert_eq!(rows, registry.snapshot().await);

    // Drain both buckets at a future instant so a slow test host cannot
    // accidentally replenish a token before the request under test.
    let later = Instant::now() + Duration::from_secs(60);
    while state.rate_limiter.check_instance_at(id, later).is_ok() {}
    assert_eq!(
        get(&app, &uri).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    while state.rate_limiter.check_global_at(later).is_ok() {}
    assert_eq!(
        get(&app, &uri).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    std::fs::write(dir.join("DISABLED"), b"").unwrap();
    assert_eq!(
        get(&app, &uri).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    let metrics = state.metrics.snapshot();
    assert_eq!(metrics["requests"], 5);
    assert_eq!(metrics["success"], 1);
    assert_eq!(metrics["errors"], 4);
    assert_eq!(metrics["global_limited"], 1);
    assert_eq!(metrics["instance_limited"], 1);
    assert_eq!(metrics["disabled"], 1);
    assert_eq!(metrics["unauthorized"], 1);
    assert_eq!(metrics["series"].as_array().unwrap().len(), 60);
    let snapshot = format!("{metrics} {:?}", registry.snapshot().await);
    for private in [id, &sig, "private", secret] {
        assert!(!snapshot.contains(private));
    }
    registry.retire_all().await;
    std::fs::remove_dir_all(&dir).unwrap();
}
