use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request as HttpRequest, StatusCode};
use axum::response::IntoResponse;
use axum::Router;
use fqapi_core::config::Config;
use fqapi_core::device::DevicePool;
use fqapi_core::dispatch::{dispatch, Request as DispatchRequest};
use fqapi_core::endpoints::{Ctx, Server};
use fqapi_core::filter::FilterManager;
use fqapi_core::sign::Manager;
use fqapi_core::upstream::UpstreamClient;
use futures::stream;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use zeroize::Zeroizing;

use vps_server::app::{build_router, build_router_with_state, AppState, MAX_REQUEST_BODY_BYTES};
use vps_server::auth::{
    canonical_request_string, compute_hmac_hex, sha256_hex, signed_src_message, unix_now_secs,
    ReplayCache, HEADER_NONCE, HEADER_SERVER_TIME, HEADER_SIGNATURE, HEADER_TIMESTAMP,
};
use vps_server::config::ServerConfig;
use vps_server::rate_limit::RateLimiter;

const TEST_SECRET: &str = "test-primary-hmac-secret-32bytes!";
const TEST_SECRET_PREV: &str = "test-previous-hmac-secret-32byte!";

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);
static NONCE_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_DIR_SEQ.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("vps-server-test-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write_bytes(&self, rel: &str, data: &[u8]) -> PathBuf {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent");
        }
        std::fs::write(&full, data).expect("write test file");
        full
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn pool_json(count: usize) -> String {
    let devices: Vec<Value> = (0..count)
        .map(|i| {
            json!({
                "device_id": format!("{i:016}"),
                "install_id": format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
                "secret_key": format!("{:032x}", i + 1),
                "platform": "android",
                "status": "active",
                "created_time": "2026-01-01 00:00:00",
                "last_used": format!("2026-01-01 00:00:{i:02}"),
                "use_count": i,
                "cdid": format!("cdid-{i}"),
            })
        })
        .collect();
    json!({ "android": devices, "last_update": "2026-01-01 00:00:00" }).to_string()
}

struct MockUpstream {
    origin: String,
    task: tokio::task::JoinHandle<()>,
}

impl MockUpstream {
    async fn start(reply_body: Value) -> Self {
        let payload = serde_json::to_vec(&reply_body).unwrap();
        let app = Router::new().fallback(move || {
            let payload = payload.clone();
            async move {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    payload,
                )
                    .into_response()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        MockUpstream {
            origin: format!("http://{addr}"),
            task,
        }
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn build_core_server(
    dir: &TempDir,
    mock_origin: Option<String>,
    src_files: &[(&str, &[u8])],
    device_count: usize,
) -> Arc<Server> {
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    let pool_path = dir.write_bytes(
        "config/device_pool.json",
        pool_json(device_count).as_bytes(),
    );
    let filter_path = dir.path().join("config/filter.json");

    for (rel, data) in src_files {
        dir.write_bytes(&format!("src/{rel}"), data);
    }

    let pool = match mock_origin.clone() {
        Some(origin) => DevicePool::with_mock_origin(&pool_path, origin)
            .await
            .unwrap(),
        None => DevicePool::new(&pool_path).await.unwrap(),
    };
    let signer = Manager::new();
    let up = match mock_origin {
        Some(origin) => UpstreamClient::with_mock_origin(pool.clone(), signer, origin).unwrap(),
        None => UpstreamClient::new(pool.clone(), signer).unwrap(),
    };
    let filters = Arc::new(
        FilterManager::load_with_base(
            &filter_path.to_string_lossy(),
            &dir.path().to_string_lossy(),
        )
        .unwrap(),
    );

    Arc::new(Server::new(Arc::new(Ctx {
        up: Arc::new(up),
        pool,
        cfg: Arc::new(Config::default()),
        src_dir: dir.path().join("src").to_string_lossy().into_owned(),
        filters,
    })))
}

fn next_nonce() -> String {
    let n = NONCE_SEQ.fetch_add(1, Ordering::SeqCst);
    format!("nonce{n:027x}")
}

fn signed_request(
    method: Method,
    uri: &str,
    body: Vec<u8>,
    secret: &str,
    timestamp: i64,
    nonce: &str,
    peer: SocketAddr,
) -> HttpRequest<Body> {
    let parsed_uri: axum::http::Uri = uri.parse().expect("valid uri");
    let raw_path = parsed_uri.path();
    let raw_query = parsed_uri.query().unwrap_or("");
    let ts_str = timestamp.to_string();
    let body_hash = sha256_hex(&body);
    let canonical = canonical_request_string(
        method.as_str(),
        raw_path,
        raw_query,
        &ts_str,
        nonce,
        &body_hash,
    );
    let sig = compute_hmac_hex(secret, &canonical);

    let mut req = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(HEADER_TIMESTAMP, ts_str)
        .header(HEADER_NONCE, nonce)
        .header(HEADER_SIGNATURE, sig)
        .body(Body::from(body))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

async fn read_body_bytes(resp: axum::response::Response) -> Vec<u8> {
    resp.into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes()
        .to_vec()
}

async fn read_body_json(resp: axum::response::Response) -> Value {
    let bytes = read_body_bytes(resp).await;
    serde_json::from_slice(&bytes).expect("valid json body")
}

fn loopback_peer() -> SocketAddr {
    "127.0.0.1:45678".parse().unwrap()
}

#[tokio::test]
async fn healthz_unauthenticated_and_health_requires_hmac() {
    let dir = TempDir::new("health");
    let server = build_core_server(&dir, None, &[], 5).await;
    let cfg = ServerConfig::for_test(TEST_SECRET);
    let app = build_router(server, cfg, CancellationToken::new());

    // GET /healthz succeeds without auth and omits "devices".
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri("/healthz")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::REFERRER_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, no-store")
    );
    let body = read_body_json(resp).await;
    assert_eq!(body, json!({"status": "ok"}));
    assert!(body.get("devices").is_none());

    // GET /health without auth is rejected with 401.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // GET /health with valid HMAC returns 200 with devices count.
    let req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        unix_now_secs(),
        &next_nonce(),
        loopback_peer(),
    );
    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = read_body_json(resp).await;
    assert_eq!(body, json!({"status": "ok", "devices": 5}));
}

#[tokio::test]
async fn hmac_auth_vectors_errors_replay_rotation_and_body_cap() {
    let upstream = MockUpstream::start(json!({"code": 0, "data": {"ok": true}})).await;
    let dir = TempDir::new("hmac-auth");
    let server = build_core_server(&dir, Some(upstream.origin.clone()), &[], 3).await;
    let mut cfg = ServerConfig::for_test(TEST_SECRET);
    cfg.hmac_secret_prev = Some(Zeroizing::new(TEST_SECRET_PREV.to_string()));
    cfg.allow_device_writes = true;
    let app = build_router(server, cfg, CancellationToken::new());

    let now = unix_now_secs();

    // 1. Valid POST with query string.
    let req = signed_request(
        Method::POST,
        "/api/v1/comments/123/replies?book_id=456&group_id=789&count=10",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 2. Valid POST with JSON body.
    let json_body = br#"{"config":{"display":true}}"#.to_vec();
    let req = signed_request(
        Method::POST,
        "/api/v1/comments/config/set",
        json_body,
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 3. Wrong signature -> 401 AND does not pollute replay cache!
    let shared_nonce = next_nonce();
    let bad_req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        "wrong-secret-0123456789abcdef",
        now,
        &shared_nonce,
        loopback_peer(),
    );
    let resp = app.clone().oneshot(bad_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Same nonce with valid signature now succeeds because failed auth never inserts nonce.
    let good_req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &shared_nonce,
        loopback_peer(),
    );
    let resp = app.clone().oneshot(good_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 4. Replaying the exact same nonce -> 401.
    let replay_req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &shared_nonce,
        loopback_peer(),
    );
    let resp = app.clone().oneshot(replay_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // 5. Expired and future timestamps -> 401 with X-FQ-Server-Time header.
    let skew_now = unix_now_secs();
    for skewed_ts in [skew_now - 305, skew_now + 305] {
        let req = signed_request(
            Method::GET,
            "/health",
            Vec::new(),
            TEST_SECRET,
            skewed_ts,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let server_time = resp
            .headers()
            .get(HEADER_SERVER_TIME)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<i64>().ok())
            .expect("X-FQ-Server-Time header on skew 401");
        assert!(server_time.abs_diff(unix_now_secs()) <= 5);
    }

    // 6. Key rotation: previous secret accepted.
    let prev_req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET_PREV,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    let resp = app.clone().oneshot(prev_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // 7. Body > 16 KiB with Content-Length -> 413 Payload Too Large.
    let oversize = vec![b'a'; MAX_REQUEST_BODY_BYTES + 1];
    let mut big_req = signed_request(
        Method::POST,
        "/api/v1/comments/config/set",
        oversize.clone(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    big_req.headers_mut().insert(
        header::CONTENT_LENGTH,
        oversize.len().to_string().parse().unwrap(),
    );
    let resp = app.clone().oneshot(big_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 8. Streaming/chunked body > 16 KiB without Content-Length -> 413 Payload Too Large.
    let chunks = vec![
        Ok::<_, std::convert::Infallible>(axum::body::Bytes::from(vec![b'x'; 8 * 1024])),
        Ok(axum::body::Bytes::from(vec![b'y'; 8 * 1024])),
        Ok(axum::body::Bytes::from(vec![b'z'; 1])),
    ];
    let nonce = next_nonce();
    let ts_str = now.to_string();
    let fake_sig = "0".repeat(64);
    let mut stream_req = HttpRequest::builder()
        .method(Method::POST)
        .uri("/api/v1/comments/config/set")
        .header(HEADER_TIMESTAMP, ts_str)
        .header(HEADER_NONCE, nonce)
        .header(HEADER_SIGNATURE, fake_sig)
        .body(Body::from_stream(stream::iter(chunks)))
        .unwrap();
    stream_req
        .extensions_mut()
        .insert(ConnectInfo(loopback_peer()));
    let resp = app.oneshot(stream_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn replay_cache_full_returns_503_fail_closed() {
    let dir = TempDir::new("replay-full");
    let server = build_core_server(&dir, None, &[], 2).await;
    let cfg = ServerConfig::for_test(TEST_SECRET);
    let state = AppState {
        server,
        config: Arc::new(cfg),
        rate_limiter: Arc::new(RateLimiter::new(100, 100, 100, 100)),
        replay_cache: Arc::new(ReplayCache::with_capacity(1)),
        shutdown: CancellationToken::new(),
    };
    let app = build_router_with_state(state);
    let now = unix_now_secs();

    let first = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(
        app.clone().oneshot(first).await.unwrap().status(),
        StatusCode::OK
    );

    let second = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(
        app.oneshot(second).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn signed_src_urls_and_media_allowlist() {
    let dir = TempDir::new("signed-src");
    let jpg_bytes = b"\xff\xd8\xff\xe0fake-jpeg-data".to_vec();
    let server = build_core_server(
        &dir,
        None,
        &[
            ("manga/cover.jpg", &jpg_bytes),
            ("video/clip.mp4.key", b"0123456789abcdef0123456789abcdef"),
            ("video/clip.mp4.tmp", b"partial"),
            ("video/clip.mp4.part", b"partial"),
            (".hidden.jpg", b"secret"),
        ],
        2,
    )
    .await;
    let mut cfg = ServerConfig::for_test(TEST_SECRET);
    cfg.hmac_secret_prev = Some(Zeroizing::new(TEST_SECRET_PREV.to_string()));
    let app = build_router(server, cfg, CancellationToken::new());

    let now = unix_now_secs();
    let exp = now + 1800;
    let exp_str = exp.to_string();
    let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str));

    // Valid signed GET serves image 200.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{exp_str}/{sig}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(resp).await, jpg_bytes);

    // Valid signed HEAD returns 200 with empty body.
    let mut req = HttpRequest::builder()
        .method(Method::HEAD)
        .uri(format!("/_signed/{exp_str}/{sig}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(read_body_bytes(resp).await.is_empty());

    // Signed URL with previous secret also works during rotation.
    let sig_prev = compute_hmac_hex(TEST_SECRET_PREV, &signed_src_message(&exp_str));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{exp_str}/{sig_prev}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Expired exp -> 401 with X-FQ-Server-Time.
    let expired = (now - 10).to_string();
    let sig_expired = compute_hmac_hex(TEST_SECRET, &signed_src_message(&expired));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{expired}/{sig_expired}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().contains_key(HEADER_SERVER_TIME));

    // Too far in future -> 401.
    let too_far = (unix_now_secs() + 3610).to_string();
    let sig_far = compute_hmac_hex(TEST_SECRET, &signed_src_message(&too_far));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{too_far}/{sig_far}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Bad signature -> 401.
    let bad_sig = "a".repeat(64);
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{exp_str}/{bad_sig}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Disallowed files (.key, .tmp, .part, dotfiles, traversal) -> 403.
    for blocked in [
        "video/clip.mp4.key",
        "video/clip.mp4.tmp",
        "video/clip.mp4.part",
        ".hidden.jpg",
        "../config/device_pool.json",
        "%2e%2e/config/device_pool.json",
    ] {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri(format!("/_signed/{exp_str}/{sig}/src/{blocked}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        let status = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(status, StatusCode::FORBIDDEN, "expected 403 for {blocked}");
    }

    // Direct HMAC request to /src/*.key is also forbidden (403).
    let req = signed_request(
        Method::GET,
        "/src/video/clip.mp4.key",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    // POST on /_signed -> 405 Method Not Allowed.
    let mut req = HttpRequest::builder()
        .method(Method::POST)
        .uri(format!("/_signed/{exp_str}/{sig}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );

    // /_signed targeting /api/v1/* -> 401.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{exp_str}/{sig}/api/v1/books/123/detail"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn rate_limiting_proxy_trust_and_ipv6_prefix_grouping() {
    let dir = TempDir::new("ratelimit");
    let server = build_core_server(&dir, None, &[], 1).await;
    let mut cfg = ServerConfig::for_test(TEST_SECRET);
    cfg.rate_limit_rps = 1;
    cfg.rate_limit_burst = 2;
    cfg.global_rate_limit_rps = 100;
    cfg.global_rate_limit_burst = 100;
    cfg.trust_proxy_headers = true;
    let app = build_router(server, cfg, CancellationToken::new());

    // 1. Non-loopback peer spoofing X-Real-IP: header MUST be ignored, so all
    //    requests share the peer's own bucket and 3rd request hits 429.
    let external_peer: SocketAddr = "203.0.113.10:50000".parse().unwrap();
    for i in 0..3 {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri("/healthz")
            .header("x-real-ip", format!("198.51.100.{i}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(external_peer));
        let resp = app.clone().oneshot(req).await.unwrap();
        if i < 2 {
            assert_eq!(resp.status(), StatusCode::OK);
        } else {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
        }
    }

    // 2. Loopback peer with trust_proxy_headers=true DOES trust X-Real-IP:
    //    distinct X-Real-IP values get independent buckets.
    for client in ["198.51.100.10", "198.51.100.11"] {
        for _ in 0..2 {
            let mut req = HttpRequest::builder()
                .method(Method::GET)
                .uri("/healthz")
                .header("x-real-ip", client)
                .body(Body::empty())
                .unwrap();
            req.extensions_mut().insert(ConnectInfo(loopback_peer()));
            assert_eq!(
                app.clone().oneshot(req).await.unwrap().status(),
                StatusCode::OK
            );
        }
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri("/healthz")
            .header("x-real-ip", client)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    // 3. IPv6 addresses within the same /64 share one bucket.
    let v6_addrs = [
        "2001:db8:cafe:1::1",
        "2001:db8:cafe:1::2",
        "2001:db8:cafe:1:ffff::99",
    ];
    for (idx, addr) in v6_addrs.iter().enumerate() {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri("/healthz")
            .header("x-real-ip", *addr)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        let status = app.clone().oneshot(req).await.unwrap().status();
        if idx < 2 {
            assert_eq!(status, StatusCode::OK);
        } else {
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        }
    }
}

#[tokio::test]
async fn route_gates_block_writes_and_account_routes_but_allow_readonly_post() {
    let upstream = MockUpstream::start(json!({"code": 0, "data": {"replies": []}})).await;
    let dir = TempDir::new("route-gates");
    let server = build_core_server(&dir, Some(upstream.origin.clone()), &[], 3).await;
    let cfg = ServerConfig::for_test(TEST_SECRET);
    assert!(!cfg.allow_device_writes);
    assert!(!cfg.allow_account_routes);
    let app = build_router(server, cfg, CancellationToken::new());
    let now = unix_now_secs();

    // Device-bound write routes blocked with 403 by default.
    for write_path in [
        "/api/v1/comments/123/reply",
        "/api/v1/comments/123/digg",
        "/api/v1/comments/config/set",
    ] {
        let req = signed_request(
            Method::POST,
            write_path,
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected write gate 403 for {write_path}"
        );
    }

    // Read-only POST /api/v1/comments/123/replies MUST NOT be blocked by write gate.
    let req = signed_request(
        Method::POST,
        "/api/v1/comments/123/replies?book_id=456&group_id=789",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Account routes blocked with 403 by default.
    for acct_path in [
        "/api/v1/account/fanqie/history",
        "/api/v1/account/fanqie/library",
    ] {
        let req = signed_request(
            Method::POST,
            acct_path,
            br#"{"cookie":"sessionid=abc"}"#.to_vec(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "expected account gate 403 for {acct_path}"
        );
    }
}

#[tokio::test]
async fn end_to_end_mock_upstream_matches_direct_dispatch_envelope() {
    let upstream_payload = json!({
        "code": 0,
        "message": "success",
        "data": {
            "item_id": "7507512821328904729",
            "title": "测试章节"
        }
    });
    let upstream = MockUpstream::start(upstream_payload).await;
    let dir = TempDir::new("e2e-mock");
    let server = build_core_server(&dir, Some(upstream.origin.clone()), &[], 5).await;

    // Direct fqapi_core dispatch baseline.
    let path = "/api/v1/items/7507512821328904729";
    let direct_resp = dispatch(
        &server,
        &DispatchRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            query: String::new(),
            body: Vec::new(),
            headers: Vec::new(),
        },
    )
    .await;
    let direct_status = direct_resp.status;
    let direct_json: Value =
        serde_json::from_slice(&direct_resp.into_bytes().await.unwrap()).unwrap();

    // Serve through vps_server over a real loopback TCP listener with ConnectInfo.
    let cfg = ServerConfig::for_test(TEST_SECRET);
    let shutdown = CancellationToken::new();
    let app = build_router(server.clone(), cfg, shutdown.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server_task = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .await;
    });

    // Send a raw signed HTTP/1.1 request over TCP to verify wire-level compatibility.
    let now = unix_now_secs();
    let nonce = next_nonce();
    let body_hash = sha256_hex(b"");
    let canonical = canonical_request_string("GET", path, "", &now.to_string(), &nonce, &body_hash);
    let sig = compute_hmac_hex(TEST_SECRET, &canonical);

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let raw_req = format!(
        "GET {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Connection: close\r\n\
         X-FQ-Timestamp: {now}\r\n\
         X-FQ-Nonce: {nonce}\r\n\
         X-FQ-Signature: {sig}\r\n\
         \r\n"
    );
    stream.write_all(raw_req.as_bytes()).await.unwrap();
    let mut raw_resp = Vec::new();
    stream.read_to_end(&mut raw_resp).await.unwrap();

    let resp_str = String::from_utf8(raw_resp).unwrap();
    let (head, body) = resp_str
        .split_once("\r\n\r\n")
        .expect("HTTP response split");
    assert!(head.starts_with(&format!("HTTP/1.1 {direct_status}")));
    let vps_json: Value = serde_json::from_str(body).expect("JSON body from vps-server");
    assert_eq!(vps_json, direct_json);

    server_task.abort();
}
