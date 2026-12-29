use super::*;
use crate::admin::tests::{login, panel, post_request, value};
use axum::{body::Body, extract::Request};
use tower::ServiceExt;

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
    let mut sample = json!({"boot":boot,"control":false,"version":"v1","revision":1,"disabled":false,
        "draining":false,"overloaded":false,"active":0,"queued":0,"requests":3,"errors":1,"warnings":0});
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
