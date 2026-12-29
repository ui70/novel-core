use super::*;
use crate::{
    admin::Control,
    app::{self, AppState},
    config::ServerConfig,
    instances::InstanceRegistry,
};
use axum::{
    extract::{ConnectInfo, Request},
    http::StatusCode,
    routing::get,
    Json, Router,
};
use std::net::SocketAddr;
use tower::ServiceExt;

fn healthy(g: &Gateway) {
    for node in &g.nodes {
        let mut s = node.stats();
        s.seen = Some(unix_now_secs());
        s.probe = Some(Instant::now());
    }
}

#[test]
fn business_origins_must_be_unique_and_explicit() {
    for bad in [
        "0=https://example.org",
        "1=http://example.org",
        "1=https://example.org/path",
        "1=https://example.org/?q=x",
        "1=https://user@example.org",
        "1=https://a.org,1=https://b.org",
        "1=https://a.org,2=https://a.org/",
    ] {
        assert!(Gateway::configure(bad).is_err());
    }
    assert!(Gateway::configure("").unwrap().nodes.is_empty());
    assert_eq!(
        Gateway::configure("1=https://a.example.org,2=https://b.example.org:3344")
            .unwrap()
            .nodes
            .len(),
        2
    );
}

#[test]
fn only_known_stateless_routes_and_exact_targets() {
    let g = Gateway::configure("1=https://example.org").unwrap();
    let parsed = auth::ParsedHmacHeaders {
        timestamp_raw: "1".to_owned(),
        timestamp: 1,
        nonce: "test-nonce".into(),
        signature: [0; 32],
        instance: "0".repeat(32),
    };
    for path in [
        "/src/a.jpg",
        "/_signed/a",
        "/health",
        "/api/v1/videos/123",
        "/api/v1/recommend",
        "/api/v1/comments/config/set",
        "/api/v1/account/fanqie/library",
        "/api/v1/books/123/bookmarks",
        "/api/v1/search?%73ession_id=1",
        "/api/v1/category/../comments",
        "/api/v1/search?text='",
    ] {
        assert!(
            g.prepare(&path.parse().unwrap(), &parsed).is_none(),
            "{path}"
        );
    }
    let path = "/api/v1/search?q=%20&k=1&k=2";
    assert_eq!(
        g.prepare(&path.parse().unwrap(), &parsed).unwrap().target,
        path
    );
}

#[test]
fn reservations_weigh_load_and_exclude_stale_or_cooling_nodes() {
    let g = Gateway::configure("1=https://a.example.org,2=https://b.example.org").unwrap();
    assert!(g.reserve(None).is_none());
    healthy(&g);
    g.nodes[0].stats().load = 30;
    let reserved = g.reserve(None).unwrap();
    assert_eq!(reserved.0.id, 2);
    assert_eq!(g.reserve(None).unwrap().0.id, 1);
    drop(reserved);
    assert_eq!(g.nodes[1].stats().inflight, 0);
    g.nodes[1].stats().retry = Some(Instant::now() + Duration::from_secs(15));
    g.nodes[0].stats().seen = Some(unix_now_secs() - 61);
    assert!(g.reserve(None).is_none());
    g.nodes[1].stats().retry = Some(Instant::now());
    assert_eq!(g.reserve(None).unwrap().0.id, 2);
}

async fn serve(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (
        addr,
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() }),
    )
}

#[tokio::test]
async fn signed_read_fails_over_without_cookies_or_local_dispatch() {
    let (one, bad) =
        serve(Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE })).await;
    let (two, good) = serve(Router::new().route(
        "/api/v1/items/123",
        get(|r: Request| async move {
            assert_eq!(r.uri().query(), Some("k=a%20b"));
            assert_eq!(r.headers()[HOP], "1");
            assert!(r.headers().get(header::COOKIE).is_none());
            assert!(r.headers().get(header::AUTHORIZATION).is_none());
            assert!(r.headers().get("x-real-ip").is_none());
            let h =
                auth::parse_and_validate_hmac_headers(r.headers(), unix_now_secs(), 60).unwrap();
            let message = auth::canonical_request_string(
                "GET",
                "/api/v1/items/123",
                "k=a%20b",
                &h.timestamp_raw,
                &h.nonce,
                &auth::sha256_hex(b""),
                &h.instance,
            );
            assert!(auth::verify_hmac_signature(
                &message,
                &h.signature,
                "cluster-test-only",
                None
            ));
            ([(header::SET_COOKIE, "ignored")], Json(json!({"ok":true})))
        }),
    ))
    .await;
    let dir = std::env::temp_dir().join(format!("cluster-test-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let mut cfg = ServerConfig::for_test("cluster-test-only");
    cfg.data_dir = dir.clone();
    let reg = Arc::new(InstanceRegistry::for_test(dir.clone(), 1, None));
    let mut state = AppState::new(reg, cfg, CancellationToken::new());
    let mut c = Control::open(&state).await.unwrap();
    Arc::get_mut(&mut c).unwrap().gateway =
        Gateway::configure(&format!("1=http://{one},2=http://{two}")).unwrap();
    healthy(&c.gateway);
    state.control = Some(c.clone());
    let now = unix_now_secs().to_string();
    let id = "1".repeat(32);
    let nonce = "test-cluster-nonce";
    let message = auth::canonical_request_string(
        "GET",
        "/api/v1/items/123",
        "k=a%20b",
        &now,
        nonce,
        &auth::sha256_hex(b""),
        &id,
    );
    let request = Request::get("/api/v1/items/123?k=a%20b")
        .extension(ConnectInfo(one))
        .header(auth::HEADER_TIMESTAMP, now)
        .header(auth::HEADER_NONCE, nonce)
        .header(auth::HEADER_INSTANCE, id)
        .header(
            auth::HEADER_SIGNATURE,
            auth::compute_hmac_hex("cluster-test-only", &message),
        )
        .header(header::COOKIE, "private=test")
        .header(header::AUTHORIZATION, "ignored")
        .header("x-real-ip", "192.0.2.1")
        .body(Body::empty())
        .unwrap();
    let response = app::build_router_with_state(state)
        .oneshot(request)
        .await
        .unwrap();
    assert!(response.headers().get(header::SET_COOKIE).is_none());
    assert_eq!(
        crate::admin::tests::value(response).await,
        json!({"ok":true})
    );
    let snap = c.gateway.snapshot();
    assert_eq!(snap["forwarded"], 1);
    assert_eq!(snap["failovers"], 1);
    assert_eq!(snap["backends"][0]["eligible"], false);
    assert_eq!(snap["backends"][1]["inflight"], 0);
    assert_eq!(std::fs::read_dir(dir.join("instances")).unwrap().count(), 0);
    bad.abort();
    good.abort();
    drop(c);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn policy_denial_is_terminal_and_redirects_are_not_followed() {
    let (a, server) = serve(
        Router::new()
            .route("/forbidden", get(|| async { StatusCode::FORBIDDEN }))
            .route(
                "/oversize",
                get(|| async {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [
                            (header::CONTENT_TYPE, "application/json"),
                            (header::RETRY_AFTER, "19"),
                        ],
                        vec![b' '; MAX_RESPONSE + 1],
                    )
                }),
            )
            .route("/healthz", get(|| async { "custom landing page" }))
            .route(
                "/redirect",
                get(|| async {
                    (
                        StatusCode::TEMPORARY_REDIRECT,
                        [(header::LOCATION, "/forbidden")],
                    )
                }),
            ),
    )
    .await;
    let g = Gateway::configure(&format!("1=http://{a}")).unwrap();
    healthy(&g);
    let request = |path: &str| Read {
        target: path.into(),
        headers: HeaderMap::new(),
    };
    let r = g
        .forward(request("/forbidden"), Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r = g
        .forward(request("/oversize"), Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.headers()[header::RETRY_AFTER], "19");
    assert_eq!(g.failovers.load(Relaxed), 0);
    assert!(g
        .forward(request("/redirect"), Duration::from_secs(3))
        .await
        .is_none());
    assert_eq!(g.local.load(Relaxed), 1);
    g.nodes[0].probe(g.client.as_ref().unwrap()).await;
    assert!(g.nodes[0].stats().probe.is_none());
    server.abort();
}
