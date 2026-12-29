use super::*;
use crate::admin::tests::{login, panel, post_request, value};
use axum::{body::Body, extract::Request};
use tower::ServiceExt;

fn legacy_sample() -> serde_json::Value {
    json!({"boot":"0".repeat(32),"control":false,"version":"v1","revision":1,"disabled":false,
        "draining":false,"overloaded":false,"active":0,"queued":0,"requests":3,"errors":1,"warnings":0})
}

#[test]
fn only_explicit_secure_origins_and_local_test_servers() {
    for url in [
        "https://user:pass@example.org",
        "https://example.org/a",
        "https://example.org/?a",
        "http://example.org",
    ] {
        assert!(origin(url).is_none());
    }
    let member = Member::configure(|key| match key {
        "NOVEL_CORE_HUB_URL" => Some("https://example.org:8080".into()),
        "NOVEL_CORE_NODE_TOKEN" => Some("a".repeat(64)),
        _ => None,
    })
    .unwrap()
    .unwrap();
    assert!(!member.control);
    assert_eq!(
        member.hub.as_str(),
        "https://example.org:8080/api/fleet/heartbeat"
    );
    assert!(origin("http://127.0.0.1:5566").is_some());
}

#[tokio::test]
async fn pairing_permissions_queue_receipt_and_revocation() {
    let dir = std::env::temp_dir().join(format!("fleet-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let app = panel(&dir, false).await;
    let cookie = login(&app).await;
    let edit = |data: serde_json::Value| {
        app.clone()
            .oneshot(post_request("/api/fleet", &data.to_string(), &cookie))
    };
    let list = |auth: &str| {
        app.clone().oneshot(
            Request::get("/api/fleet")
                .header(header::COOKIE, auth)
                .body(Body::empty())
                .unwrap(),
        )
    };
    assert_eq!(list("").await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let result = value(edit(json!({"action":"add","name":"A"})).await.unwrap()).await;
    let token = result["token"].as_str().unwrap();
    let id = result["id"].as_i64().unwrap();
    let boot = "0".repeat(32);
    let mut sample = legacy_sample();
    let send = |sample: &serde_json::Value, ack: serde_json::Value| {
        let mut r = post_request(
            "/api/fleet/heartbeat",
            &json!({"sample":sample,"ack":ack}).to_string(),
            "",
        );
        r.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        app.clone().oneshot(r)
    };
    let queue = |revision| {
        edit(json!({"action":"drain","id":id,"revision":revision,"boot":boot,"expected":1}))
    };
    value(send(&sample, json!(null)).await.unwrap()).await;
    assert_eq!(queue(1).await.unwrap().status(), StatusCode::CONFLICT);
    sample["control"] = json!(true);
    value(send(&sample, json!(null)).await.unwrap()).await;
    let sync = |source, expected| {
        edit(
            json!({"action":"sync","id":id,"revision":1,"boot":boot,"expected":expected,"source":source}),
        )
    };
    assert_eq!(sync(2, 1).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(sync(1, 2).await.unwrap().status(), StatusCode::CONFLICT);
    value(queue(1).await.unwrap()).await;
    assert_eq!(queue(2).await.unwrap().status(), StatusCode::CONFLICT);
    sample["boot"] = json!("1".repeat(32));
    assert!(value(send(&sample, json!(null)).await.unwrap()).await["task"].is_null());
    sample["boot"] = json!(boot);
    value(send(&sample, json!(null)).await.unwrap()).await;
    value(queue(3).await.unwrap()).await;
    let db = rusqlite::Connection::open(dir.join("admin.sqlite3")).unwrap();
    db.execute("UPDATE fleet SET expires=0 WHERE id=?1", [id])
        .unwrap();
    drop(db);
    assert!(value(send(&sample, json!(null)).await.unwrap()).await["task"].is_null());
    let expired = value(list(&cookie).await.unwrap()).await;
    assert_eq!(expired["items"][0]["pending"], false);
    assert_eq!(expired["items"][0]["result"], "已过期，请核对节点状态");
    value(queue(5).await.unwrap()).await;
    let reply = value(send(&sample, json!(null)).await.unwrap()).await;
    assert_eq!(reply["task"]["change"]["drain"], true);
    sample["draining"] = json!(true);
    let ack = json!({"id":reply["task"]["id"],"success":true});
    assert!(value(send(&sample, ack).await.unwrap()).await["task"].is_null());
    let overview = value(list(&cookie).await.unwrap()).await;
    assert!(!overview.to_string().contains(token));
    assert_eq!(overview["items"][0]["pending"], false);
    assert_eq!(overview["items"][0]["result"], "节点已确认");
    let rotate = json!({"action":"rotate","id":id,"revision":7});
    value(edit(rotate).await.unwrap()).await;
    assert_eq!(
        send(&sample, json!(null)).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    value(
        edit(json!({"action":"remove","id":id,"revision":8}))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        value(list(&cookie).await.unwrap()).await["items"],
        json!([])
    );
    drop(app);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn groups_migrate_and_batch_preconditions_are_atomic() {
    let dir = std::env::temp_dir().join(format!("fleet-batch-{}", rand::random::<u64>()));
    std::fs::create_dir_all(dir.join("instances")).unwrap();
    let old = rusqlite::Connection::open(dir.join("admin.sqlite3")).unwrap();
    old.execute_batch(
        "CREATE TABLE fleet (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL UNIQUE, url TEXT NOT NULL, token_hash TEXT NOT NULL UNIQUE,
        revision INTEGER NOT NULL DEFAULT 1, seen INTEGER, sample TEXT,
        pending TEXT, expires INTEGER, result TEXT
    )",
    )
    .unwrap();
    let old_token = "a".repeat(64);
    old.execute(
        "INSERT INTO fleet(name,url,token_hash,sample) VALUES('A','',?1,?2)",
        [
            sha256_hex(old_token.as_bytes()),
            legacy_sample().to_string(),
        ],
    )
    .unwrap();
    drop(old);
    let app = panel(&dir, false).await;
    let cookie = login(&app).await;
    let post = |path: &str, body: serde_json::Value| {
        app.clone()
            .oneshot(post_request(path, &body.to_string(), &cookie))
    };
    let get = |path: &str| {
        app.clone().oneshot(
            Request::get(path)
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let list = || get("/api/fleet");
    let batch = |body| post("/api/fleet/batch", body);
    let old = value(list().await.unwrap()).await;
    assert_eq!(old["items"][0]["group"], "");
    assert!(old["items"][0]["consistent"].is_null());
    let second = value(
        post(
            "/api/fleet",
            json!({"action":"add","name":"B","group":"west"}),
        )
        .await
        .unwrap(),
    )
    .await;
    let token = second["token"].as_str().unwrap();
    let targets = json!([{"id":1,"revision":1},{"id":2,"revision":1}]);
    let duplicate = json!([{"id":1,"revision":1},{"id":1,"revision":2}]);
    assert_eq!(
        batch(json!({"action":"group","group":"x","targets":duplicate}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        batch(json!({"action":"group","group":"x".repeat(33),"targets":targets}))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let missing = json!([{"id":1,"revision":1},{"id":9,"revision":1}]);
    assert_eq!(
        batch(json!({"action":"group","group":"x","targets":missing}))
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let peers = value(list().await.unwrap()).await;
    assert_eq!(peers["items"][0]["group"], "");
    assert_eq!(peers["items"][1]["group"], "west");
    assert_eq!(
        batch(json!({"action":"group","group":" east ","targets":targets}))
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );

    let send = |token: &str, sample: &serde_json::Value| {
        let mut r = post_request(
            "/api/fleet/heartbeat",
            &json!({"sample":sample}).to_string(),
            "",
        );
        r.headers_mut().insert(
            header::AUTHORIZATION,
            format!("Bearer {token}").parse().unwrap(),
        );
        app.clone().oneshot(r)
    };
    let settings = value(get("/api/dashboard").await.unwrap()).await["settings"].clone();
    let mut sample = legacy_sample();
    sample["control"] = json!(true);
    sample["revision"] = json!(42);
    sample["fingerprint"] = json!(sha256_hex(settings.to_string().as_bytes()));
    sample["p95_ms"] = json!(120);
    value(send(&old_token, &sample).await.unwrap()).await;
    let mut other = sample.clone();
    other["fingerprint"] = json!("b".repeat(64));
    other["control"] = json!(false);
    value(send(token, &other).await.unwrap()).await;
    let before = value(list().await.unwrap()).await;
    assert_eq!(before["items"][0]["group"], "east");
    assert_eq!(before["items"][1]["group"], "east");
    assert_eq!(before["items"][0]["sample"]["p95_ms"], 120);
    assert_eq!(before["items"][0]["consistent"], true);
    assert_eq!(before["items"][1]["consistent"], false);
    let targets =
        [1, 2].map(|id| json!({"id":id,"revision":2,"boot":sample["boot"],"expected":42}));
    let sync = json!({"action":"sync","source":before["source"],"targets":targets});
    assert_eq!(
        batch(sync.clone()).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let after = value(list().await.unwrap()).await;
    assert_eq!(after["items"], before["items"]);
    other["control"] = json!(true);
    value(send(token, &other).await.unwrap()).await;
    assert_eq!(batch(sync).await.unwrap().status(), StatusCode::NO_CONTENT);
    let a = value(send(&old_token, &sample).await.unwrap()).await;
    let b = value(send(token, &other).await.unwrap()).await;
    assert_ne!(a["task"]["id"], b["task"]["id"]);
    assert_eq!(a["task"]["change"]["sync"], settings);
    assert_eq!(b["task"]["change"]["sync"], settings);
    drop(app);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn member_uses_legacy_format_only_until_hub_upgrade() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let app = axum::Router::new().route(
        "/api/fleet/heartbeat",
        axum::routing::post(move |Json(body): Json<serde_json::Value>| {
            let tx = tx.clone();
            async move {
                let n = tx.max_capacity() - tx.capacity();
                tx.send(body).await.unwrap();
                match n {
                    0 => StatusCode::UNPROCESSABLE_ENTITY.into_response(),
                    1 => Json(json!({"task":null})).into_response(),
                    _ => Json(json!({"task":null, "extended":true})).into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut member = Member::configure(|key| match key {
        "NOVEL_CORE_HUB_URL" => Some(url.clone()),
        "NOVEL_CORE_NODE_TOKEN" => Some("b".repeat(64)),
        _ => None,
    })
    .unwrap()
    .unwrap();
    let legacy = json!({"sample":legacy_sample(), "ack":{"id":"a".repeat(32),"success":true}});
    for _ in 0..3 {
        let mut pulse: Pulse = serde_json::from_value(legacy.clone()).unwrap();
        pulse.sample.tx_bps = Some(100);
        assert!(member.send(pulse).await.unwrap().is_none());
    }
    assert_eq!(rx.try_recv().unwrap()["sample"]["tx_bps"], 100);
    let mut original = legacy.clone();
    for field in ["cpu", "memory", "disk_free"] {
        original["sample"][field] = json!(null);
    }
    assert_eq!(rx.try_recv().unwrap(), original);
    assert_eq!(rx.try_recv().unwrap(), original);
    assert_eq!(rx.try_recv().unwrap()["sample"]["tx_bps"], 100);
    server.abort();
}
