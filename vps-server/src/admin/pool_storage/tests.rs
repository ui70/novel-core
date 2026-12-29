use super::*;
use crate::{
    admin::{
        router,
        tests::{admin, login, post_request, value},
        Control,
    },
    app::AppState,
    auth::instance_dir_key,
    config::ServerConfig,
    instances::InstanceRegistry,
};
use axum::{
    body::Body,
    http::{header, Request},
    Router,
};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::{fs, path::PathBuf, time::UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct Panel {
    dir: PathBuf,
    router: Router,
    app: AppState,
    cookie: String,
}

impl Panel {
    async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("panel-pool-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        let mut cfg = ServerConfig::for_test("test-only");
        cfg.data_dir = dir.clone();
        let mut app = AppState::new(
            Arc::new(InstanceRegistry::for_test(dir.clone(), 2, None)),
            cfg,
            CancellationToken::new(),
        );
        app.control = Some(Control::open(&app).await.unwrap());
        let router = router(app.clone(), admin()).unwrap();
        let cookie = login(&router).await;
        Self {
            dir,
            router,
            app,
            cookie,
        }
    }

    fn add(&self, key: &str, age: i64, modified: i64, content: &[u8]) -> PathBuf {
        let config = self.dir.join("instances").join(key).join("config");
        fs::create_dir_all(&config).unwrap();
        let path = config.join("device_pool.json");
        fs::write(&path, content).unwrap();
        let now = unix_now_secs();
        let time = UNIX_EPOCH + Duration::from_secs((now - modified * DAY) as u64);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
        if age >= 0 {
            Connection::open(self.dir.join("admin.sqlite3")).unwrap().execute(
                "INSERT INTO instances(key,note,first_seen,last_seen,requests,errors,media_bytes)
                 VALUES(?1,?2,?3,?3,100,0,4)",params![key,format!("Test {age}"),now-age*DAY]).unwrap();
        }
        path
    }

    async fn get(&self, query: &str, cookie: &str) -> Response {
        self.router
            .clone()
            .oneshot(
                Request::get(format!("/api/pools/storage{query}"))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    async fn post(&self, name: &str, body: Value, cookie: &str) -> Response {
        self.router
            .clone()
            .oneshot(post_request(
                &format!("/api/pools/storage/{name}"),
                &body.to_string(),
                cookie,
            ))
            .await
            .unwrap()
    }

    async fn preview(&self) -> Value {
        let response = value(
            self.post("preview", json!({"key":A,"days":30}), &self.cookie)
                .await,
        )
        .await;
        assert_eq!(response["idle_days"], 91);
        json!({"key":A,"token":response["token"],"password":"password for tests"})
    }

    fn close(self) {
        let dir = self.dir.clone();
        drop(self);
        fs::remove_dir_all(dir).unwrap();
    }
}

#[tokio::test]
async fn inventory_separates_idle_from_safe_to_remove_and_paginates() {
    let panel = Panel::new().await;
    panel.add(A, 90, 90, b"sample-private-data");
    panel.add(B, 30, 1, b"recent");
    let orphan = "c".repeat(32);
    panel.add(&orphan, -1, 90, b"orphan");
    panel.add(&"d".repeat(32), 7, 8, b"");
    let id = "1".repeat(32);
    panel.app.instances.get_or_create(&id).await.unwrap();
    panel.add(&instance_dir_key(&id), 60, 90, b"loaded");
    assert_eq!(panel.get("", "").await.status(), StatusCode::UNAUTHORIZED);
    for q in ["?days=1", "?page=0", "?filter=bad", "?sort=bad"] {
        assert_eq!(
            panel.get(q, &panel.cookie).await.status(),
            StatusCode::BAD_REQUEST
        );
    }
    let data = value(panel.get("?sort=size", &panel.cookie).await).await;
    assert!(!data.to_string().contains("sample-private-data"));
    assert_eq!(data["total"], 5);
    assert_eq!(
        data["summary"],
        json!({"files":4,"bytes":37,"loaded":1,"unloaded":3,"abnormal":1,"orphan":1,"protected":0,
        "idle7":3,"idle30":2,"idle90":1,"eligible":1,"eligible_bytes":19})
    );
    assert_eq!(data["items"][0]["key"], A);
    let found = value(panel.get("?filter=idle&q=test%2030", &panel.cookie).await).await;
    assert_eq!(found["total"], 1);
    assert_eq!(found["items"][0]["reason"], "文件近期有修改");
    for key in [&orphan, &instance_dir_key(&id)] {
        assert_eq!(
            panel
                .post("preview", json!({"key":key,"days":7}), &panel.cookie)
                .await
                .status(),
            StatusCode::CONFLICT
        );
    }
    for (key, status) in [
        (&orphan, StatusCode::NO_CONTENT),
        (&"e".repeat(32), StatusCode::CONFLICT),
    ] {
        assert_eq!(
            panel
                .post(
                    "protect",
                    json!({"key":key,"protected":true}),
                    &panel.cookie
                )
                .await
                .status(),
            status
        );
    }
    for n in 0..30 {
        panel.add(&format!("{n:032x}"), -1, 91, b"extra");
    }
    let page = value(panel.get("?filter=orphan&page=2", &panel.cookie).await).await;
    assert_eq!(page["total"], 31);
    assert_eq!(page["items"][0]["key"], orphan);
    assert_eq!(page["items"][0]["protected"], true);
    panel.close();
}

#[tokio::test]
async fn preview_requires_current_session_password_and_unchanged_idle_file() {
    let panel = Panel::new().await;
    let file = panel.add(A, 91, 91, b"private");
    let other = panel.add(B, 95, 95, b"keep");
    let config = file.with_file_name("config.json");
    let cache = file.parent().unwrap().parent().unwrap().join("src");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("media"), "test").unwrap();
    fs::write(&config, "config").unwrap();
    let cookie = &panel.cookie;
    let second = login(&panel.router).await;
    let mut body = panel.preview().await;
    assert_eq!(
        panel.post("clean", body.clone(), &second).await.status(),
        StatusCode::CONFLICT
    );
    let mut wrong = body.clone();
    wrong["password"] = json!("wrong");
    assert_eq!(
        panel.post("clean", wrong, cookie).await.status(),
        StatusCode::FORBIDDEN
    );
    for protected in [true, false] {
        assert_eq!(
            panel
                .post("protect", json!({"key":A,"protected":protected}), cookie)
                .await
                .status(),
            StatusCode::NO_CONTENT
        );
        if protected {
            assert_eq!(
                panel
                    .post("preview", json!({"key":A,"days":7}), cookie)
                    .await
                    .status(),
                StatusCode::CONFLICT
            );
        }
    }
    assert_eq!(
        panel.post("clean", body, cookie).await.status(),
        StatusCode::CONFLICT
    );
    body = panel.preview().await;
    let reader = panel.app.control.as_ref().unwrap().cache.lock(A).await;
    let available = value(panel.get("?filter=eligible", cookie).await).await;
    assert_eq!(available["total"], 1);
    assert_eq!(available["items"][0]["key"], B);
    assert_eq!(
        panel
            .post("preview", json!({"key":A,"days":30}), cookie)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        panel.post("clean", body, cookie).await.status(),
        StatusCode::CONFLICT
    );
    drop(reader);
    body = panel.preview().await;
    assert!(file.exists());
    assert_eq!(
        value(panel.post("clean", body.clone(), cookie).await).await["bytes"],
        7
    );
    assert_eq!(
        panel.post("clean", body, cookie).await.status(),
        StatusCode::CONFLICT
    );
    assert!(!file.exists());
    assert_eq!(fs::read(other).unwrap(), b"keep");
    assert_eq!(fs::read(config).unwrap(), b"config");
    assert_eq!(fs::read(cache.join("media")).unwrap(), b"test");
    let rows = value(panel.get("?q=Test%2091", cookie).await).await;
    assert_eq!(rows["items"][0]["status"], "missing");
    let audits = panel
        .app
        .control
        .as_ref()
        .unwrap()
        .store
        .audits()
        .await
        .unwrap();
    assert!(audits
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["action"] == "设备池清理" && a["detail"].as_str().unwrap().contains("7 字节")));
    assert!(!audits.to_string().contains("password for tests"));
    panel.close();
}

#[tokio::test]
async fn queued_request_protects_the_pool_even_after_cancellation() {
    use crate::auth::{canonical_request_string, compute_hmac_hex, sha256_hex};
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;

    let panel = Panel::new().await;
    let key = instance_dir_key(A);
    let file = panel.add(&key, 91, 91, b"private");
    let cookie = &panel.cookie;
    let selection = json!({"key":key,"days":30});
    let preview = value(panel.post("preview", selection.clone(), cookie).await).await;
    let control = panel.app.control.as_ref().unwrap();
    control.admission.configure(1, 2, 30_000);
    let permit = control
        .admission
        .acquire(false, &panel.app.shutdown)
        .await
        .unwrap();
    let ts = unix_now_secs().to_string();
    let nonce = "queued-instance-test";
    let path = "/src/small.jpg";
    let canonical = canonical_request_string("GET", path, "", &ts, nonce, &sha256_hex(b""), A);
    let req = Request::get(path)
        .extension(ConnectInfo(
            "127.0.0.1:12001".parse::<SocketAddr>().unwrap(),
        ))
        .header("x-fq-timestamp", ts)
        .header("x-fq-nonce", nonce)
        .header("x-fq-instance", A)
        .header("x-fq-signature", compute_hmac_hex("test-only", &canonical))
        .body(Body::empty())
        .unwrap();
    let business = crate::app::build_router_with_state(panel.app.clone());
    let waiting = tokio::spawn(business.oneshot(req));
    tokio::time::timeout(Duration::from_secs(3), async {
        while control.admission.snapshot()["queued"] != 1 {
            assert!(!waiting.is_finished());
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(control.cache.try_exclusive(&key).is_none());
    assert_eq!(
        value(panel.get("?filter=eligible", cookie).await).await["total"],
        0
    );
    assert_eq!(
        panel
            .post("preview", selection.clone(), cookie)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let body = json!({"key":key,"token":preview["token"],"password":"password for tests"});
    assert_eq!(
        panel.post("clean", body, cookie).await.status(),
        StatusCode::CONFLICT
    );
    waiting.abort();
    assert!(waiting.await.unwrap_err().is_cancelled());
    drop(permit);
    assert_eq!(control.admission.snapshot()["queued"], 0);
    assert!(control.cache.try_exclusive(&key).is_some());
    assert_eq!(
        panel.post("preview", selection, cookie).await.status(),
        StatusCode::CONFLICT
    );
    let rows = control.store.instances(&key, false, 1).await.unwrap();
    assert_eq!(rows["items"][0]["requests"], 100);
    assert_eq!(fs::read(file).unwrap(), b"private");
    panel.close();
}

#[tokio::test]
async fn activity_or_replacement_after_preview_prevents_deletion() {
    let panel = Panel::new().await;
    let file = panel.add(A, 91, 91, b"old");
    let cookie = &panel.cookie;
    let req = panel.preview().await;
    panel.app.control.as_ref().unwrap().store.media(A, 42);
    assert_eq!(
        panel.post("clean", req, cookie).await.status(),
        StatusCode::CONFLICT
    );
    assert!(file.exists());
    panel.close();

    let panel = Panel::new().await;
    let file = panel.add(A, 91, 91, b"old");
    let req = panel.preview().await;
    fs::write(&file, b"changed").unwrap();
    assert_eq!(
        panel.post("clean", req, &panel.cookie).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(fs::read(file).unwrap(), b"changed");
    panel.close();
}

#[test]
fn ticket_is_bound_to_one_key_and_expires() {
    let dir = std::env::temp_dir().join(format!("pool-ticket-{}", rand::random::<u64>()));
    let config = dir.join("instances").join(A).join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("device_pool.json"), b"test").unwrap();
    let mut ticket = Ticket {
        key: A.into(),
        days: 30,
        token: "preview".into(),
        created: Instant::now(),
        stamp: pool_files::inspect(&dir, A).unwrap().stamp.unwrap(),
        info: InstanceInfo::default(),
    };
    assert!(ticket.matches(A, "preview"));
    assert!(!ticket.matches(B, "preview"));
    assert!(!ticket.matches(A, "other"));
    ticket.created -= TTL;
    assert!(!ticket.matches(A, "preview"));
    fs::remove_dir_all(dir).unwrap();
}
