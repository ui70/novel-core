use super::*;
use crate::config::ServerConfig;
use crate::instances::InstanceRegistry;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use axum::body::{to_bytes, Body};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

#[tokio::test]
async fn completed_request_links_core_transport_to_request_id() {
    use crate::auth::{canonical_request_string, compute_hmac_hex, sha256_hex};
    use crate::instances::InstancePaths;
    use axum::extract::ConnectInfo;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        let app=Router::new().fallback(||async {
            Json(json!({"code":0,"message":"success","data":{"item_id":"12345678","title":"private-title"}}))
        });
        axum::serve(listener, app).await.unwrap();
    });
    let dir = std::env::temp_dir().join(format!("admin-trace-{}", rand::random::<u64>()));
    let id = "0123456789abcdef0123456789abcdef";
    let paths = InstancePaths::for_instance(&dir, id);
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    let devices: Vec<_> = (1..=5)
        .map(|i| {
            json!({
                "device_id":format!("1{i:015}"),"install_id":format!("1{i:018}"),
                "secret_key":format!("{i:032x}"),"platform":"android","status":"active",
                "created_time":"2026-01-01 00:00:00","last_used":"2026-01-01 00:00:01",
                "use_count":i,"cdid":format!("local-{i}")
            })
        })
        .collect();
    std::fs::write(
        paths.pool_path,
        json!({"android":devices,"last_update":"2026-01-01 00:00:00"}).to_string(),
    )
    .unwrap();
    let secret = "test-observer-secret";
    let mut cfg = ServerConfig::for_test(secret);
    cfg.data_dir = dir.clone();
    let registry = Arc::new(InstanceRegistry::for_test(
        dir.clone(),
        1,
        Some(origin.clone()),
    ));
    let mut state = AppState::new(registry.clone(), cfg, CancellationToken::new());
    let c = Control::open(&state).await.unwrap();
    state.control = Some(c.clone());
    let business = crate::app::build_router_with_state(state);
    let path = "/api/v1/items/12345678";
    let ts = unix_now_secs().to_string();
    let nonce = "trace-test-nonce";
    let canonical = canonical_request_string("GET", path, "", &ts, nonce, &sha256_hex(b""), id);
    let req = Request::get(path)
        .extension(ConnectInfo(
            "127.0.0.1:12001".parse::<SocketAddr>().unwrap(),
        ))
        .header("x-fq-timestamp", ts)
        .header("x-fq-nonce", nonce)
        .header("x-fq-instance", id)
        .header("x-fq-signature", compute_hmac_hex(secret, &canonical))
        .body(Body::empty())
        .unwrap();
    let response = business.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let rows = c.analytics.recent();
    assert_eq!(
        rows[0]["id"],
        response.headers()["x-request-id"].to_str().unwrap()
    );
    assert_eq!(rows[0]["route"], "item_info");
    assert_eq!(rows[0]["upstream"][0]["status"], 200);
    assert_eq!(rows[0]["upstream"][0]["result"], "成功");
    assert!(c.upstream.snapshot()[0]["requests"].as_u64().unwrap() >= 1);
    for private in [origin.as_str(), "private-title", id, nonce, path] {
        assert!(!rows[0].to_string().contains(private));
    }
    drop(response);
    upstream.abort();
    registry.retire_all().await;
    drop(c);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn live_logs_follow_business_requests_and_close_on_logout() {
    use axum::extract::ConnectInfo;
    use http_body_util::BodyExt;
    let dir = std::env::temp_dir().join(format!("admin-events-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = ServerConfig::for_test("temporary-test-secret");
    config.bind_addr = "127.0.0.1:0".parse().unwrap();
    config.data_dir = dir.clone();
    let registry = InstanceRegistry::for_test(dir.clone(), 1, None);
    let mut state = AppState::new(Arc::new(registry), config, CancellationToken::new());
    state.control = Some(Control::open(&state).await.unwrap());
    let business = crate::app::build_router_with_state(state.clone());
    let panel = router(state, admin()).unwrap();
    let get = |path: &str, cookie: &str| {
        panel.clone().oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let request = || {
        business.clone().oneshot(
            Request::get("/api/v1/chapters/private-id?q=private-query")
                .extension(ConnectInfo(
                    "127.0.0.1:12222".parse::<SocketAddr>().unwrap(),
                ))
                .body(Body::empty())
                .unwrap(),
        )
    };
    for path in [
        "/api/logs/stream",
        "/api/analytics",
        "/api/traffic?days=1",
        "/api/alerts",
    ] {
        assert_eq!(
            get(path, "").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let cookie = login(&panel).await;
    let mut sse = get("/api/logs/stream", &cookie).await.unwrap();
    assert_eq!(sse.headers()[header::CONTENT_TYPE], "text/event-stream");
    assert_eq!(sse.headers()["x-accel-buffering"], "no");
    let first = sse
        .body_mut()
        .frame()
        .await
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(String::from_utf8_lossy(&first).contains("event: reset"));
    let response = request().await.unwrap();
    let id = response.headers()["x-request-id"]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let len = to_bytes(response.into_body(), 4096).await.unwrap().len();
    assert!(len > 0);
    let frame = tokio::time::timeout(std::time::Duration::from_secs(2), sse.body_mut().frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    let text = std::str::from_utf8(&frame).unwrap();
    assert!(!text.contains("private"));
    let row: serde_json::Value =
        serde_json::from_str(text.trim().strip_prefix("data:").unwrap()).unwrap();
    assert_eq!(row["id"], id);
    assert_eq!(row["route"], "content");
    assert_eq!(row["reason"], "鉴权失败");
    assert_eq!(row["stages"][1]["name"], "鉴权与访问控制");
    let read = |res: Response| async move {
        serde_json::from_slice::<serde_json::Value>(
            &to_bytes(res.into_body(), 65536).await.unwrap(),
        )
        .unwrap()
    };
    let summary = read(get("/api/analytics", &cookie).await.unwrap()).await;
    assert_eq!(summary["routes"][0]["errors"], 1);
    assert_eq!(summary["errors"][0]["count"], 1);
    assert_eq!(summary["series"].as_array().unwrap().len(), 60);
    let report = panel
        .clone()
        .oneshot(post_request("/api/diagnostics/report", "{}", &cookie))
        .await
        .unwrap();
    assert!(report.headers()[header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .ends_with(".json"));
    let data = value(report).await;
    assert_eq!(data["analytics"]["slow"][0]["status"], 401);
    assert_eq!(data["recent_failures"][0]["reason"], "鉴权失败");
    assert!(data["recent_failures"][0].get("key").is_none());
    assert!(data["checks"].as_array().unwrap().len() >= 10);
    for private in [
        "private",
        "temporary-test-secret",
        &id,
        &cookie,
        &dir.to_string_lossy(),
    ] {
        assert!(!data.to_string().contains(private));
    }
    let traffic = read(get("/api/traffic?days=7", &cookie).await.unwrap()).await;
    assert_eq!(traffic["total_bytes"], len);
    assert_eq!(traffic["routes"][0]["route"], "content");
    assert!(traffic["instances"][0]["key"].is_null());
    assert_eq!(
        get("/api/traffic?days=4", &cookie).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        panel
            .clone()
            .oneshot(post_request("/api/logout", "{}", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    drop(request().await.unwrap());
    assert!(sse.body_mut().frame().await.is_none());
    drop(sse);
    drop(panel);
    drop(business);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn signed_media_policy_and_cache_lease_survive_until_body_drop() {
    use crate::auth::{compute_hmac_hex, instance_dir_key, signed_src_message};
    use axum::extract::ConnectInfo;
    let dir = std::env::temp_dir().join(format!("admin-stream-{}", rand::random::<u64>()));
    let id = "0123456789abcdef0123456789abcdef";
    let key = instance_dir_key(id);
    let filename = format!("img_{}.jpg", "a".repeat(64));
    let src = dir.join("instances").join(&key).join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join(&filename), b"test image").unwrap();
    let secret = "media-control-test";
    let mut cfg = ServerConfig::for_test(secret);
    cfg.data_dir = dir.clone();
    let registry = Arc::new(InstanceRegistry::for_test(dir.clone(), 1, None));
    let mut app = AppState::new(registry.clone(), cfg, CancellationToken::new());
    let control = Control::open(&app).await.unwrap();
    app.control = Some(control.clone());
    let business = crate::app::build_router_with_state(app.clone());
    let panel = router(app, admin()).unwrap();
    let exp = (unix_now_secs() + 300).to_string();
    let sig = compute_hmac_hex(secret, &signed_src_message(&exp, id));
    let req = || {
        Request::get(format!("/_signed/{exp}/{id}/{sig}/src/{filename}"))
            .extension(ConnectInfo(
                "127.0.0.1:12001".parse::<SocketAddr>().unwrap(),
            ))
            .body(Body::empty())
            .unwrap()
    };
    let media = business.clone().oneshot(req()).await.unwrap();
    assert_eq!(media.status(), StatusCode::OK);
    let preview = control.cache.preview(&dir, Some(&key)).await.unwrap();
    assert_eq!(preview["files"], 0);
    assert_eq!(
        control
            .concurrent
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
    drop(media);
    assert_eq!(
        control
            .concurrent
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    assert_eq!(
        control.cache.preview(&dir, Some(&key)).await.unwrap()["files"],
        1
    );
    let cookie = login(&panel).await;
    let initial = json!({"key":key,"note":"","banned":false,"rps":null,"burst":null});
    let mut ban = initial.clone();
    ban["banned"] = json!(true);
    let save = |data: serde_json::Value| {
        panel
            .clone()
            .oneshot(post_request("/api/policy", &data.to_string(), &cookie))
    };
    assert_eq!(
        save(json!({"policy":ban})).await.unwrap().status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        save(json!({"expected":initial,"policy":ban}))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let mut edit = initial.clone();
    edit["note"] = json!("设备");
    assert_eq!(
        save(json!({"expected":initial,"policy":edit}))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let rows = control.store.instances(&key, false, 1).await.unwrap();
    assert_eq!(rows["items"][0]["banned"], true);
    assert_eq!(rows["items"][0]["note"], "");
    assert_eq!(
        business.oneshot(req()).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(registry.snapshot().await[0]["requests"], 1);
    registry.retire_all().await;
    drop(panel);
    drop(control);
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) fn admin() -> AdminConfig {
    let salt = SaltString::encode_b64(b"test salt only").unwrap();
    let hash = Argon2::new(
        Algorithm::Argon2id,
        Version::V0x13,
        Params::new(32, 1, 1, None).unwrap(),
    )
    .hash_password(b"password for tests", &salt)
    .unwrap()
    .to_string();
    AdminConfig::from_lookup(|key| match key {
        "NOVEL_CORE_ADMIN_BIND" => Some("127.0.0.1:18922".into()),
        "NOVEL_CORE_ADMIN_PASSWORD_HASH" => Some(hash.clone()),
        _ => None,
    })
    .unwrap()
    .unwrap()
}

#[test]
fn admin_off_by_default_and_refuses_invalid_configuration() {
    assert!(AdminConfig::from_lookup(|_| None).unwrap().is_none());
    let cfg = admin();
    for addr in ["0.0.0.0:9000", "127.0.0.1:0", "[::]:9000"] {
        assert!(AdminConfig::from_lookup(|k| if k.ends_with("BIND") {
            Some(addr.into())
        } else {
            Some(cfg.hash.to_string())
        })
        .is_err());
    }
    assert!(
        AdminConfig::from_lookup(|k| k.ends_with("BIND").then(|| "127.0.0.1:18922".into()))
            .is_err()
    );
    assert!(auth::validate_hash("plaintext").is_err());
    assert!(cfg.secure);
}

pub(super) async fn panel(dir: &std::path::Path, disabled: bool) -> Router {
    let mut config = ServerConfig::for_test("hidden-private-secret");
    config.data_dir = dir.to_owned();
    config.disabled = disabled;
    let registry = InstanceRegistry::for_test(dir.to_owned(), 2, None);
    let mut state = AppState::new(Arc::new(registry), config, CancellationToken::new());
    state.control = Some(Control::open(&state).await.unwrap());
    router(state, admin()).unwrap()
}

pub(super) fn post_request(path: &str, body: &str, cookie: &str) -> Request {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-admin-request", "1")
        .header(header::COOKIE, cookie)
        .body(Body::from(body.to_owned()))
        .unwrap()
}

pub(super) async fn login(panel: &Router) -> String {
    let response = panel
        .clone()
        .oneshot(post_request(
            "/api/login",
            r#"{"password":"password for tests"}"#,
            "",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.starts_with("__Host-"));
    for flag in ["HttpOnly", "SameSite=Strict", "Secure", "Max-Age=28800"] {
        assert!(cookie.contains(flag));
    }
    cookie.split(';').next().unwrap().to_owned()
}

async fn overview(panel: &Router, cookie: &str) -> Response {
    panel
        .clone()
        .oneshot(
            Request::get("/api/dashboard")
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn standalone_panel_has_no_fleet_routes_and_preserves_legacy_data() {
    let dir = std::env::temp_dir().join(format!("standalone-panel-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let db = rusqlite::Connection::open(dir.join("admin.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TABLE fleet(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         INSERT INTO fleet VALUES(1, 'old member');",
    )
    .unwrap();
    let panel = panel(&dir, false).await;
    let cookie = login(&panel).await;
    assert_eq!(overview(&panel, &cookie).await.status(), StatusCode::OK);
    for path in ["/api/fleet", "/api/fleet/rollout"] {
        let req = Request::get(path)
            .header(header::COOKIE, &cookie)
            .body(Body::empty())
            .unwrap();
        let response = panel.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "GET {path}");
    }
    for path in [
        "/api/fleet",
        "/api/fleet/batch",
        "/api/fleet/heartbeat",
        "/api/fleet/rollout",
        "/api/fleet/routing",
    ] {
        let req = post_request(path, "{}", &cookie);
        let response = panel.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "POST {path}");
    }
    let name: String = db
        .query_row("SELECT name FROM fleet WHERE id=1", [], |row| row.get(0))
        .unwrap();
    assert_eq!(name, "old member");
    drop(panel);
    drop(db);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn auth_protects_dashboard_and_switch_even_when_disabled() {
    let dir = std::env::temp_dir().join(format!("novel-admin-{}", rand::random::<u64>()));
    let src = dir.join("instances/0123456789abcdef0123456789abcdef/src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("example.mp4"), [0u8; 123]).unwrap();
    let panel = panel(&dir, false).await;
    assert_eq!(
        overview(&panel, "").await.status(),
        StatusCode::UNAUTHORIZED
    );
    let disable = |token: &str| post_request("/api/disabled", r#"{"disabled":true}"#, token);
    assert_eq!(
        panel.clone().oneshot(disable("")).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let cookie = login(&panel).await;
    let mut req = disable(&cookie);
    req.headers_mut().remove("x-admin-request");
    assert_eq!(
        panel.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let mut req = disable(&cookie);
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("https://other.example"),
    );
    assert_eq!(
        panel.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert!(!dir.join("DISABLED").exists());
    assert_eq!(
        panel
            .clone()
            .oneshot(disable(&cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert!(dir.join("DISABLED").exists());
    let response = overview(&panel, &cookie).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("hidden-private-secret"));
    let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data["disabled"], true);
    assert_eq!(data["instances"], json!([]));
    assert_eq!(data["metrics"]["requests"], 0);
    // Observing a retired instance on disk must not load it into the registry.
    let refreshed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let response = overview(&panel, &cookie).await;
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            let data: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            if data["cache"]["scanned_at"] != 0 {
                break data;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(refreshed["cache"]["total_bytes"], 123);
    assert_eq!(refreshed["cache"]["entries"][0]["files"], 1);
    assert_eq!(refreshed["instances"], json!([]));
    let resume = post_request("/api/disabled", r#"{"disabled":false}"#, &cookie);
    assert_eq!(
        panel.clone().oneshot(resume).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert!(!dir.join("DISABLED").exists());
    assert_eq!(
        panel
            .clone()
            .oneshot(post_request("/api/logout", "{}", &cookie))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        overview(&panel, &cookie).await.status(),
        StatusCode::UNAUTHORIZED
    );
    drop(panel);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn environment_switch_wins_and_login_budget_is_independent() {
    let dir = std::env::temp_dir().join(format!("admin-env-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let panel = panel(&dir, true).await;
    let cookie = login(&panel).await;
    let resume = post_request("/api/disabled", r#"{"disabled":false}"#, &cookie);
    assert_eq!(
        panel.clone().oneshot(resume).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    for expected in [401, 401, 401, 401, 429] {
        let req = post_request("/api/login", r#"{"password":"invalid"}"#, "");
        assert_eq!(
            panel.clone().oneshot(req).await.unwrap().status().as_u16(),
            expected
        );
    }
    assert_eq!(overview(&panel, &cookie).await.status(), StatusCode::OK);
    drop(panel);
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) async fn value(response: Response) -> serde_json::Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 1024 * 1024).await.unwrap()).unwrap()
}

#[tokio::test]
async fn versioned_recovery_requires_a_fresh_session_bound_preview() {
    let dir = std::env::temp_dir().join(format!("recovery-api-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let panel = panel(&dir, false).await;
    let one = login(&panel).await;
    let two = login(&panel).await;
    let get = |path: &str, cookie: &str| {
        panel.clone().oneshot(
            Request::get(path)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let send = |path: &str, data: serde_json::Value, cookie: &str| {
        panel
            .clone()
            .oneshot(post_request(path, &data.to_string(), cookie))
    };
    for path in [
        "/api/settings/versions",
        "/api/restarts",
        "/api/alerts/deliveries",
        "/api/jobs",
        "/api/resources?hours=1",
    ] {
        assert_eq!(
            get(path, "").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    for path in [
        "/api/jobs/run",
        "/api/diagnostics/report",
        "/api/backups/preview",
        "/api/backups/restore",
        "/api/alerts/test",
        "/api/settings/rollback",
    ] {
        assert_eq!(
            send(path, json!({}), "").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let dashboard = value(overview(&panel, &one).await).await;
    let initial = dashboard["settings"].clone();
    let expected = &dashboard["settings_version"];
    let mut changed = initial.clone();
    changed["request_timeout_secs"] = json!(53);
    assert_eq!(
        send("/api/settings", json!({"settings":changed}), &one)
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        send(
            "/api/settings",
            json!({"expected":expected,"settings":changed}),
            &one
        )
        .await
        .unwrap()
        .status(),
        StatusCode::NO_CONTENT
    );
    // A second tab saves an older form or asks to restore defaults.
    let mut other = initial.clone();
    other["max_instances"] = json!(23);
    for stale in [&other, &initial] {
        assert_eq!(
            send(
                "/api/settings",
                json!({"expected":expected,"settings":stale}),
                &two
            )
            .await
            .unwrap()
            .status(),
            StatusCode::CONFLICT
        );
    }
    let revisions = value(get("/api/settings/versions", &one).await.unwrap()).await;
    let dashboard = value(overview(&panel, &two).await).await;
    assert_eq!(dashboard["settings"], changed);
    assert_eq!(dashboard["settings_version"], revisions["items"][0]["id"]);
    assert_eq!(revisions["items"][1]["settings"], initial);
    assert_eq!(revisions["items"][0]["settings"], changed);
    assert_eq!(
        send("/api/backups", json!({}), &one)
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let name = value(get("/api/backups", &one).await.unwrap()).await["items"][0]["name"].clone();
    let rollback = json!({"id":revisions["items"][1]["id"],"expected":revisions["items"][0]["id"]});
    assert_eq!(
        send("/api/settings/rollback", rollback.clone(), &one)
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        value(overview(&panel, &one).await).await["settings"],
        initial
    );
    assert_eq!(
        send("/api/settings/rollback", rollback, &two)
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let first = value(
        send("/api/backups/preview", json!({"name":name}), &one)
            .await
            .unwrap(),
    )
    .await;
    let preview = value(
        send("/api/backups/preview", json!({"name":name}), &one)
            .await
            .unwrap(),
    )
    .await;
    assert_ne!(first["token"], preview["token"]);
    assert_eq!(preview["settings"], changed);
    let confirm = |p: &serde_json::Value, password: &str, cookie: &str| {
        send(
            "/api/backups/restore",
            json!({"name":name,"token":p["token"],"password":password}),
            cookie,
        )
    };
    let password = "password for tests";
    assert_eq!(
        confirm(&first, password, &one).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        confirm(&preview, password, &two).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        confirm(&preview, "wrong", &one).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        value(overview(&panel, &one).await).await["settings"],
        initial
    );
    let result = value(confirm(&preview, password, &one).await.unwrap()).await;
    assert_ne!(result["backup"], name);
    assert_eq!(
        confirm(&preview, password, &one).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        value(overview(&panel, &one).await).await["settings"],
        changed
    );
    let items = value(get("/api/settings/versions", &one).await.unwrap()).await;
    assert_eq!(
        value(overview(&panel, &one).await).await["settings_version"],
        items["items"][0]["id"]
    );
    assert_eq!(items["items"].as_array().unwrap().len(), 4);
    assert_eq!(items["items"][0]["settings"], changed);
    drop(panel);
    std::fs::remove_dir_all(dir).unwrap();
}
