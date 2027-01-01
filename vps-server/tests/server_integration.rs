use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{header, Method, Request as HttpRequest, StatusCode};
use axum::response::IntoResponse;
use axum::Router;
use fqapi_core::dispatch::{dispatch, Request as DispatchRequest};
use futures::stream;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use zeroize::Zeroizing;

use vps_server::app::{build_router, build_router_with_state, AppState, MAX_REQUEST_BODY_BYTES};
use vps_server::auth::{
    canonical_request_string, compute_hmac_hex, sha256_hex, signed_src_message, unix_now_secs,
    ReplayCache, HEADER_INSTANCE, HEADER_NONCE, HEADER_SERVER_TIME, HEADER_SIGNATURE,
    HEADER_TIMESTAMP,
};
use vps_server::config::ServerConfig;
use vps_server::instances::{InstancePaths, InstanceRegistry};
use vps_server::rate_limit::RateLimiter;

const TEST_SECRET: &str = "test-primary-hmac-secret-32bytes!";
const TEST_SECRET_PREV: &str = "test-previous-hmac-secret-32byte!";
const INST_A: &str = "0123456789abcdef0123456789abcdef";
const INST_B: &str = "fedcba9876543210fedcba9876543210";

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
                "device_id": format!("1{i:015}"),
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

/// Seeds one instance's on-disk state (pool file + src cache) exactly where
/// the registry will look for it:
/// `<data>/instances/<sha256(instance)[..32]>/{config/device_pool.json,src/}`.
fn seed_instance(
    dir: &TempDir,
    instance: &str,
    device_count: usize,
    src_files: &[(&str, &[u8])],
) -> InstancePaths {
    let paths = InstancePaths::for_instance(dir.path(), instance);
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    std::fs::create_dir_all(&paths.src_dir).unwrap();
    std::fs::write(&paths.pool_path, pool_json(device_count)).unwrap();
    for (rel, data) in src_files {
        let full = paths.src_dir.join(rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, data).unwrap();
    }
    paths
}

fn test_cfg(dir: &TempDir) -> ServerConfig {
    let mut cfg = ServerConfig::for_test(TEST_SECRET);
    cfg.data_dir = dir.path().to_path_buf();
    cfg
}

/// Builds the HTTP app over a fresh per-instance registry rooted at `dir`.
/// Returns the registry too so tests can assert isolation/eviction.
fn build_app(
    dir: &TempDir,
    mock_origin: Option<String>,
    mut cfg: ServerConfig,
) -> (Router, Arc<InstanceRegistry>) {
    cfg.data_dir = dir.path().to_path_buf();
    let registry = Arc::new(InstanceRegistry::for_test(
        dir.path().to_path_buf(),
        cfg.max_instances,
        mock_origin,
    ));
    let app = build_router(registry.clone(), cfg, CancellationToken::new());
    (app, registry)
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
    signed_request_for(INST_A, method, uri, body, secret, timestamp, nonce, peer)
}

#[allow(clippy::too_many_arguments)]
fn signed_request_for(
    instance: &str,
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
        instance,
    );
    let sig = compute_hmac_hex(secret, &canonical);

    let mut req = HttpRequest::builder()
        .method(method)
        .uri(uri)
        .header(HEADER_TIMESTAMP, ts_str)
        .header(HEADER_NONCE, nonce)
        .header(HEADER_SIGNATURE, sig)
        .header(HEADER_INSTANCE, instance)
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
    seed_instance(&dir, INST_A, 5, &[]);
    let (app, _registry) = build_app(&dir, None, test_cfg(&dir));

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
    seed_instance(&dir, INST_A, 3, &[]);
    let mut cfg = test_cfg(&dir);
    cfg.hmac_secret_prev = Some(Zeroizing::new(TEST_SECRET_PREV.to_string()));
    cfg.allow_device_writes = true;
    let (app, _registry) = build_app(&dir, Some(upstream.origin.clone()), cfg);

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
        .header(HEADER_INSTANCE, INST_A)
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
    seed_instance(&dir, INST_A, 2, &[]);
    let cfg = test_cfg(&dir);
    let registry = Arc::new(InstanceRegistry::for_test(
        dir.path().to_path_buf(),
        cfg.max_instances,
        None,
    ));
    let state = AppState {
        control: None,
        metrics: Default::default(),
        instances: registry,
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

#[test]
fn comic_deadline_preserves_video_and_larger_operator_budgets() {
    use vps_server::app::timeout_for_path;
    for (path, base, expected) in [
        ("/api/v1/manga/123", 20, 240),
        ("/api/v1/manga/123/", 300, 300),
        ("/api/v1/manga/videos/123", 20, 90),
        ("/api/v1/videos/123", 20, 90),
        ("/api/v1/chapters/123", 20, 20),
    ] {
        assert_eq!(timeout_for_path(path, base).as_secs(), expected, "{path}");
    }
}

#[tokio::test]
async fn signed_src_urls_and_media_allowlist() {
    let dir = TempDir::new("signed-src");
    let jpg_bytes = b"\xff\xd8\xff\xe0fake-jpeg-data".to_vec();
    seed_instance(
        &dir,
        INST_A,
        2,
        &[
            ("manga/cover.jpg", &jpg_bytes),
            ("manga/page.heic", b"heic-data"),
            ("video/clip.mp4.key", b"0123456789abcdef0123456789abcdef"),
            ("video/clip.mp4.tmp", b"partial"),
            ("video/clip.mp4.part", b"partial"),
            (".hidden.jpg", b"secret"),
        ],
    );
    let mut cfg = test_cfg(&dir);
    cfg.hmac_secret_prev = Some(Zeroizing::new(TEST_SECRET_PREV.to_string()));
    let (app, _registry) = build_app(&dir, None, cfg);

    let now = unix_now_secs();
    let exp = now + 1800;
    let exp_str = exp.to_string();
    let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str, INST_A));

    // Valid signed GET serves image 200.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(resp).await, jpg_bytes);

    let mut req = HttpRequest::builder()
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/src/manga/page.heic"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/heic");
    assert_eq!(read_body_bytes(resp).await, b"heic-data");

    // Valid signed HEAD returns 200 with empty body.
    let mut req = HttpRequest::builder()
        .method(Method::HEAD)
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(read_body_bytes(resp).await.is_empty());

    // Signed URL with previous secret also works during rotation.
    let sig_prev = compute_hmac_hex(TEST_SECRET_PREV, &signed_src_message(&exp_str, INST_A));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig_prev}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Expired exp -> 401 with X-FQ-Server-Time.
    let expired = (now - 10).to_string();
    let sig_expired = compute_hmac_hex(TEST_SECRET, &signed_src_message(&expired, INST_A));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{expired}/{INST_A}/{sig_expired}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().contains_key(HEADER_SERVER_TIME));

    // Too far in future -> 401.
    let too_far = (unix_now_secs() + 3610).to_string();
    let sig_far = compute_hmac_hex(TEST_SECRET, &signed_src_message(&too_far, INST_A));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{too_far}/{INST_A}/{sig_far}/src/manga/cover.jpg"
        ))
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
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{bad_sig}/src/manga/cover.jpg"
        ))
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
            .uri(format!("/_signed/{exp_str}/{INST_A}/{sig}/src/{blocked}"))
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

    // Legacy instance-less signed format is no longer accepted.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!("/_signed/{exp_str}/{sig}/src/manga/cover.jpg"))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Signature minted for INST_A transplanted under INST_B -> 401.
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{exp_str}/{INST_B}/{sig}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // POST on /_signed -> 405 Method Not Allowed.
    let mut req = HttpRequest::builder()
        .method(Method::POST)
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/src/manga/cover.jpg"
        ))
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
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/api/v1/books/123/detail"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn rate_limiting_is_per_instance_not_per_ip() {
    let dir = TempDir::new("ratelimit");
    seed_instance(&dir, INST_A, 1, &[("manga/cover.jpg", b"cover-a")]);
    seed_instance(&dir, INST_B, 1, &[("manga/cover.jpg", b"cover-b")]);
    let mut cfg = test_cfg(&dir);
    cfg.rate_limit_rps = 1;
    cfg.rate_limit_burst = 2;
    cfg.global_rate_limit_rps = 100;
    cfg.global_rate_limit_burst = 100;
    let (app, _registry) = build_app(&dir, None, cfg);
    let now = unix_now_secs();

    // Same peer IP for everything below: buckets must follow the instance,
    // not the IP. Exhaust INST_A (burst 2) -> 429 with Retry-After.
    for i in 0..3 {
        let req = signed_request_for(
            INST_A,
            Method::GET,
            "/health",
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        if i < 2 {
            assert_eq!(resp.status(), StatusCode::OK);
        } else {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
        }
    }

    // INST_B from the very same IP is unaffected.
    for i in 0..3 {
        let req = signed_request_for(
            INST_B,
            Method::GET,
            "/health",
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        if i < 2 {
            assert_eq!(resp.status(), StatusCode::OK);
        } else {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        }
    }

    // A forged request claiming INST_A (bad signature) is 401 and must not
    // burn INST_A's bucket further / change its state: after refill it
    // still behaves as the authenticated bucket dictates. (Bucket already
    // exhausted above; the forged attempt must not extend the penalty
    // beyond normal refill, verified by the unit tests for ordering.)
    let forged = signed_request_for(
        INST_A,
        Method::GET,
        "/health",
        Vec::new(),
        "wrong-secret-0123456789abcdef",
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(
        app.clone().oneshot(forged).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn signed_media_rate_limit_follows_path_instance() {
    let dir = TempDir::new("ratelimit-signed");
    seed_instance(&dir, INST_A, 1, &[("manga/cover.jpg", b"cover-a")]);
    seed_instance(&dir, INST_B, 1, &[("manga/cover.jpg", b"cover-b")]);
    let mut cfg = test_cfg(&dir);
    cfg.rate_limit_rps = 1;
    cfg.rate_limit_burst = 1;
    cfg.global_rate_limit_rps = 100;
    cfg.global_rate_limit_burst = 100;
    let (app, _registry) = build_app(&dir, None, cfg);

    let exp_str = (unix_now_secs() + 1800).to_string();
    let signed_uri = |instance: &str| {
        let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str, instance));
        format!("/_signed/{exp_str}/{instance}/{sig}/src/manga/cover.jpg")
    };
    let get = |uri: String| {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        req
    };

    // INST_A burst 1: first OK (its own cover), second 429.
    let resp = app.clone().oneshot(get(signed_uri(INST_A))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(resp).await, b"cover-a");
    assert_eq!(
        app.clone()
            .oneshot(get(signed_uri(INST_A)))
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    // INST_B (same IP) has its own bucket and its own cover bytes.
    let resp = app.oneshot(get(signed_uri(INST_B))).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(read_body_bytes(resp).await, b"cover-b");
}

#[tokio::test]
async fn global_rate_limit_still_bounds_unauthenticated_healthz() {
    let dir = TempDir::new("ratelimit-global");
    let mut cfg = test_cfg(&dir);
    cfg.rate_limit_rps = 100;
    cfg.rate_limit_burst = 100;
    cfg.global_rate_limit_rps = 1;
    cfg.global_rate_limit_burst = 2;
    let (app, _registry) = build_app(&dir, None, cfg);

    for i in 0..3 {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        let resp = app.clone().oneshot(req).await.unwrap();
        if i < 2 {
            assert_eq!(resp.status(), StatusCode::OK);
        } else {
            assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
            assert!(resp.headers().contains_key(header::RETRY_AFTER));
        }
    }
}

#[tokio::test]
async fn missing_or_invalid_instance_header_is_401() {
    let dir = TempDir::new("instance-header");
    seed_instance(&dir, INST_A, 1, &[]);
    let (app, registry) = build_app(&dir, None, test_cfg(&dir));
    let now = unix_now_secs();

    // Missing X-FQ-Instance entirely (otherwise-valid signature over the
    // 7-line canonical string).
    let nonce = next_nonce();
    let canonical = canonical_request_string(
        "GET",
        "/health",
        "",
        &now.to_string(),
        &nonce,
        &sha256_hex(b""),
        INST_A,
    );
    let sig = compute_hmac_hex(TEST_SECRET, &canonical);
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri("/health")
        .header(HEADER_TIMESTAMP, now.to_string())
        .header(HEADER_NONCE, &nonce)
        .header(HEADER_SIGNATURE, &sig)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // Malformed instance values: short, uppercase, non-hex, traversal.
    for bad in [
        "abc123",
        "0123456789ABCDEF0123456789ABCDEF",
        "0123456789abcdef0123456789abcdeg",
        "../0123456789abcdef0123456789ab",
        "",
    ] {
        let req = signed_request_for(
            bad,
            Method::GET,
            "/health",
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED,
            "expected 401 for instance {bad:?}"
        );
    }

    // Signature minted for INST_A replayed under INST_B's header: the
    // instance is the 7th canonical line, so this must not verify.
    let nonce = next_nonce();
    let canonical = canonical_request_string(
        "GET",
        "/health",
        "",
        &now.to_string(),
        &nonce,
        &sha256_hex(b""),
        INST_A,
    );
    let sig = compute_hmac_hex(TEST_SECRET, &canonical);
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri("/health")
        .header(HEADER_TIMESTAMP, now.to_string())
        .header(HEADER_NONCE, &nonce)
        .header(HEADER_SIGNATURE, &sig)
        .header(HEADER_INSTANCE, INST_B)
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    // No instance was created by any of the rejected requests.
    assert!(registry.is_empty());

    // And a well-formed request still succeeds afterwards.
    let req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);
    assert!(registry.contains(INST_A));
}

#[tokio::test]
async fn two_instances_are_isolated_over_http() {
    let dir = TempDir::new("isolation");
    let paths_a = seed_instance(&dir, INST_A, 5, &[("manga/cover.jpg", b"cover-a-bytes")]);
    let paths_b = seed_instance(&dir, INST_B, 2, &[("manga/cover.jpg", b"cover-b-bytes")]);
    // Per-instance filter config files (distinct paths, both loadable).
    std::fs::write(&paths_a.filter_path, br#"{"routes":{}}"#).unwrap();
    std::fs::write(&paths_b.filter_path, br#"{"routes":{}}"#).unwrap();
    assert_ne!(paths_a.root, paths_b.root);
    assert_ne!(paths_a.pool_path, paths_b.pool_path);
    assert_ne!(paths_a.src_dir, paths_b.src_dir);
    assert_ne!(paths_a.filter_path, paths_b.filter_path);

    let (app, registry) = build_app(&dir, None, test_cfg(&dir));
    let now = unix_now_secs();

    // Each instance reports its own pool size: upstream identities are not
    // shared between installs.
    for (instance, devices) in [(INST_A, 5), (INST_B, 2)] {
        let req = signed_request_for(
            instance,
            Method::GET,
            "/health",
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            read_body_json(resp).await,
            json!({"status": "ok", "devices": devices})
        );
    }

    // Same /src path, different bytes per instance (isolated media cache),
    // via both HMAC /src and signed-media capability URLs.
    for (instance, want) in [
        (INST_A, b"cover-a-bytes".as_slice()),
        (INST_B, b"cover-b-bytes".as_slice()),
    ] {
        let req = signed_request_for(
            instance,
            Method::GET,
            "/src/manga/cover.jpg",
            Vec::new(),
            TEST_SECRET,
            now,
            &next_nonce(),
            loopback_peer(),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_body_bytes(resp).await, want);

        let exp_str = (now + 1800).to_string();
        let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str, instance));
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri(format!(
                "/_signed/{exp_str}/{instance}/{sig}/src/manga/cover.jpg"
            ))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(read_body_bytes(resp).await, want);
    }

    // Registry holds two distinct handles/pools/servers.
    assert_eq!(registry.len(), 2);
    let a = registry.get_or_create(INST_A).await.unwrap();
    let b = registry.get_or_create(INST_B).await.unwrap();
    assert!(!Arc::ptr_eq(a.pool(), b.pool()));
    assert!(!Arc::ptr_eq(&a.server, &b.server));
    assert_eq!(a.paths, paths_a);
    assert_eq!(b.paths, paths_b);
}

#[tokio::test]
async fn kill_switch_file_and_env_return_503_everywhere() {
    let dir = TempDir::new("kill-switch");
    seed_instance(&dir, INST_A, 1, &[("manga/cover.jpg", b"cover-a")]);
    let (app, _registry) = build_app(&dir, None, test_cfg(&dir));
    let now = unix_now_secs();

    let healthz = || {
        let mut req = HttpRequest::builder()
            .method(Method::GET)
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
        req
    };

    // Running: healthz 200.
    assert_eq!(
        app.clone().oneshot(healthz()).await.unwrap().status(),
        StatusCode::OK
    );

    // touch $DATA/DISABLED: healthz, HMAC routes, and signed media all 503
    // with no restart, so clients fall back to their local core.
    std::fs::write(dir.path().join("DISABLED"), b"").unwrap();
    let resp = app.clone().oneshot(healthz()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(read_body_json(resp).await, json!({"status": "disabled"}));

    let req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        now,
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    let exp_str = (now + 1800).to_string();
    let sig = compute_hmac_hex(TEST_SECRET, &signed_src_message(&exp_str, INST_A));
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri(format!(
            "/_signed/{exp_str}/{INST_A}/{sig}/src/manga/cover.jpg"
        ))
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );

    // rm DISABLED: service resumes with no restart.
    std::fs::remove_file(dir.path().join("DISABLED")).unwrap();
    assert_eq!(
        app.clone().oneshot(healthz()).await.unwrap().status(),
        StatusCode::OK
    );
    let req = signed_request(
        Method::GET,
        "/health",
        Vec::new(),
        TEST_SECRET,
        unix_now_secs(),
        &next_nonce(),
        loopback_peer(),
    );
    assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::OK);

    // Env variant: NOVEL_CORE_DISABLED=true (config.disabled) also 503s.
    let dir2 = TempDir::new("kill-switch-env");
    let mut cfg = test_cfg(&dir2);
    cfg.disabled = true;
    let (app2, _registry2) = build_app(&dir2, None, cfg);
    let mut req = HttpRequest::builder()
        .method(Method::GET)
        .uri("/healthz")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    assert_eq!(
        app2.oneshot(req).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn route_gates_block_writes_and_account_routes_but_allow_readonly_post() {
    let upstream = MockUpstream::start(json!({"code": 0, "data": {"replies": []}})).await;
    let dir = TempDir::new("route-gates");
    seed_instance(&dir, INST_A, 3, &[]);
    let cfg = test_cfg(&dir);
    assert!(!cfg.allow_device_writes);
    assert!(!cfg.allow_account_routes);
    let (app, _registry) = build_app(&dir, Some(upstream.origin.clone()), cfg);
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
    seed_instance(&dir, INST_A, 5, &[]);
    let cfg = test_cfg(&dir);
    let registry = Arc::new(InstanceRegistry::for_test(
        dir.path().to_path_buf(),
        cfg.max_instances,
        Some(upstream.origin.clone()),
    ));
    let handle = registry.get_or_create(INST_A).await.unwrap();

    // Direct fqapi_core dispatch baseline (same instance's core server).
    let path = "/api/v1/items/7507512821328904729";
    let direct_resp = dispatch(
        &handle.server,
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
    let shutdown = CancellationToken::new();
    let app = build_router(registry, cfg, shutdown.clone());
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
    let canonical = canonical_request_string(
        "GET",
        path,
        "",
        &now.to_string(),
        &nonce,
        &body_hash,
        INST_A,
    );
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
         X-FQ-Instance: {INST_A}\r\n\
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
