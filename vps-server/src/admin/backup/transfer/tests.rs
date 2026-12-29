use super::*;
use crate::admin::{
    backup::{imported, tests::Temp},
    router,
    tests::{admin, login, post_request, value},
};
use axum::{http::Method, Router};
use std::collections::BTreeMap;
use tower::ServiceExt;

const OTHER: &str = "novel-1600000000000000000-manual-0000000000000000";
type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

async fn dav(State(files): State<Objects>, req: Request) -> Response {
    let method = req.method().clone();
    if method.as_str() == "PROPFIND" {
        let mut xml = String::from(r#"<d:multistatus xmlns:d="DAV:">"#);
        for name in files.lock().await.keys() {
            xml.push_str(&format!("<d:response><d:href>/novel-core/{name}.ncb</d:href><d:status>HTTP/1.1 200 OK</d:status></d:response>"));
        }
        xml.push_str("</d:multistatus>");
        return (StatusCode::MULTI_STATUS, xml).into_response();
    }
    let name = req
        .uri()
        .path()
        .strip_prefix("/novel-core/")
        .unwrap()
        .strip_suffix(".ncb")
        .unwrap()
        .to_owned();
    let mut files = files.lock().await;
    match method {
        Method::GET => ([(header::ETAG, r#""stable""#)], files[&name].clone()).into_response(),
        Method::PUT => {
            assert_eq!(req.headers()[header::IF_NONE_MATCH], "*");
            let bytes = to_bytes(req.into_body(), archive::MAX_BYTES).await.unwrap();
            assert!(files.insert(name, bytes.to_vec()).is_none());
            StatusCode::CREATED.into_response()
        }
        Method::DELETE => {
            assert_eq!(req.headers()[header::IF_MATCH], r#""stable""#);
            assert_ne!(name, OTHER);
            files.remove(&name).unwrap();
            StatusCode::NO_CONTENT.into_response()
        }
        _ => panic!(),
    }
}

fn configure(app: &mut AppState, endpoint: &str) {
    let c = Arc::get_mut(app.control.as_mut().unwrap()).unwrap();
    c.backups.transfer = Arc::new(Transfer {
        destination: Some(Destination {
            remote: Remote::test_webdav(endpoint),
            passphrase: Zeroizing::new("synthetic-transfer-secret".to_owned()),
        }),
        ..Default::default()
    });
}

#[tokio::test]
async fn stale_retention_update_preserves_saved_policy() {
    let dir = Temp::new();
    let app = dir.app().await;
    let c = app.control.as_ref().unwrap();
    let panel = router(app.clone(), admin()).unwrap();
    let cookie = login(&panel).await;
    let expected = Policy::default();
    let save = |policy: Policy| {
        panel.clone().oneshot(post_request(
            "/api/backups/retention",
            &json!({"expected":expected,"policy":policy}).to_string(),
            &cookie,
        ))
    };
    let saved = Policy {
        recent: 30,
        ..expected
    };
    assert_eq!(save(saved).await.unwrap().status(), StatusCode::NO_CONTENT);
    let stale = Policy {
        daily: 3,
        ..expected
    };
    assert_eq!(save(stale).await.unwrap().status(), StatusCode::CONFLICT);
    assert_eq!(c.backups.policy(), saved);
    let stored = c.store.backup_policy().await.unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Policy>(&stored).unwrap(), saved);
}

#[tokio::test]
async fn imported_copies_rotate_separately_from_native_remote_snapshots() {
    let files = Objects::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = Router::new().fallback(dav).with_state(files.clone());
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let dir = Temp::new();
    let mut app = dir.app().await;
    configure(&mut app, &endpoint);
    let c = app.control.as_ref().unwrap();
    let b = &c.backups;
    *b.policy.lock().unwrap() = Policy {
        recent: 2,
        remote_prune: true,
        ..Default::default()
    };
    let dest = b.destination().unwrap();
    let mut native = Vec::new();
    for _ in 0..2 {
        let name = b.run(&app, true).await.unwrap()["items"][0]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        b.send(&app, name.clone(), true).await.unwrap();
        native.push(name);
    }
    // Simulate downloading and re-uploading the same old data under fresh
    // imported names. None of these copies can replace a native restore point.
    let mut imports = Vec::new();
    for _ in 0..3 {
        let bytes = dest.remote.get(&native[0]).await.unwrap();
        let name = b
            .unpack(
                &app,
                bytes,
                Some(native[0].clone()),
                dest.passphrase.clone(),
            )
            .await
            .unwrap();
        b.send(&app, name.clone(), true).await.unwrap();
        imports.push(name);
        let stored = files.lock().await;
        assert!(native.iter().all(|n| stored.contains_key(n)));
    }
    let newer = b.run(&app, true).await.unwrap()["items"][0]["name"]
        .as_str()
        .unwrap()
        .to_owned();
    b.send(&app, newer.clone(), true).await.unwrap();
    let remaining = files.lock().await;
    assert_eq!(remaining.len(), 4);
    assert!(remaining.contains_key(&native[1]));
    assert!(remaining.contains_key(&newer));
    assert!(remaining.contains_key(&imports[1]));
    assert!(remaining.contains_key(&imports[2]));
    task.abort();
}

#[tokio::test]
async fn offsite_round_trip_and_conditional_retention() {
    let files = Objects::default();
    files.lock().await.insert(OTHER.to_owned(), vec![1]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = Router::new().fallback(dav).with_state(files.clone());
    let task = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let dir = Temp::new();
    let mut app = dir.app().await;
    configure(&mut app, &endpoint);
    let c = app.control.as_ref().unwrap();
    let panel = router(app.clone(), admin()).unwrap();
    let cookie = login(&panel).await;
    let post = |path: &str, data: Value| {
        panel.clone().oneshot(post_request(
            &format!("/api/backups/{path}"),
            &data.to_string(),
            &cookie,
        ))
    };
    for path in [
        "remote/upload",
        "remote/list",
        "remote/download",
        "retention",
        "export",
    ] {
        let req = post_request(&format!("/api/backups/{path}"), "{}", "");
        assert_eq!(
            panel.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
    }
    assert!(!c.backups.automatic(&app).await.unwrap());
    let policy = Policy {
        auto_upload: true,
        recent: 2,
        ..Default::default()
    };
    assert_eq!(
        post(
            "retention",
            json!({"expected":Policy::default(),"policy":policy})
        )
        .await
        .unwrap()
        .status(),
        204
    );
    let mut names = vec![];
    for _ in 0..3 {
        let item = c.backups.run(&app, true).await.unwrap()["items"][0]["name"]
            .as_str()
            .unwrap()
            .to_owned();
        if names.is_empty() {
            assert!(c.backups.automatic(&app).await.unwrap());
        } else {
            assert_eq!(
                post("remote/upload", json!({"name":item}))
                    .await
                    .unwrap()
                    .status(),
                204
            );
        }
        names.push(item);
    }
    assert_eq!(files.lock().await.len(), 4);
    let latest = &names[2];
    let listed = value(post("remote/list", json!({})).await.unwrap()).await;
    assert_eq!(listed["items"][0]["name"], *latest);
    let expected = policy;
    let policy = Policy {
        remote_prune: true,
        ..policy
    };
    assert_eq!(
        post("retention", json!({"expected":expected,"policy":policy}))
            .await
            .unwrap()
            .status(),
        204
    );
    // A partially uploaded object must not displace a known-good one.
    let scope = c.backups.destination().unwrap().remote.scope();
    let digests = c.store.backup_receipts(scope.clone(), true).await.unwrap();
    c.store
        .record_receipt(
            scope.clone(),
            names[1].clone(),
            Some(digests[&names[1]].clone()),
        )
        .await
        .unwrap();
    assert_eq!(
        post("remote/upload", json!({"name":latest}))
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(files.lock().await.len(), 4);
    c.store
        .confirm_receipt(scope, names[1].clone())
        .await
        .unwrap();
    // A retained object damaged after read-back cannot displace an older,
    // recoverable object even when its name and receipt still match.
    files.lock().await.get_mut(&names[1]).unwrap()[0] ^= 1;
    assert_eq!(
        post("remote/upload", json!({"name":latest}))
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(files.lock().await.len(), 4);
    assert!(files.lock().await.contains_key(&names[0]));
    files.lock().await.get_mut(&names[1]).unwrap()[0] ^= 1;
    // A remote replacement may not be deleted under an old receipt.
    files.lock().await.get_mut(&names[0]).unwrap()[0] ^= 1;
    assert_eq!(
        post("remote/upload", json!({"name":latest}))
            .await
            .unwrap()
            .status(),
        409
    );
    assert_eq!(files.lock().await.len(), 4);
    files.lock().await.get_mut(&names[0]).unwrap()[0] ^= 1;
    assert_eq!(
        post("remote/upload", json!({"name":latest}))
            .await
            .unwrap()
            .status(),
        204
    );
    assert_eq!(files.lock().await.len(), 3);
    assert!(!files.lock().await.contains_key(&names[0]));
    assert!(files.lock().await.contains_key(OTHER));

    let second = Temp::new();
    let mut target = second.app().await;
    configure(&mut target, &endpoint);
    let target_panel = router(target.clone(), admin()).unwrap();
    let target_cookie = login(&target_panel).await;
    let download = || {
        target_panel.clone().oneshot(post_request(
            "/api/backups/remote/download",
            &json!({"name":latest}).to_string(),
            &target_cookie,
        ))
    };
    files.lock().await.get_mut(latest).unwrap()[0] ^= 1;
    assert_eq!(download().await.unwrap().status(), 409);
    assert!(snapshots(&second.0).unwrap().is_empty());
    files.lock().await.get_mut(latest).unwrap()[0] ^= 1;
    let imported_name = value(download().await.unwrap()).await["name"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(imported(&imported_name));
    let target_control = target.control.as_ref().unwrap();
    assert_eq!(target_control.backups.policy(), Policy::default());
    let preview = target_control
        .backups
        .preview_restore(&target, imported_name.clone())
        .await
        .unwrap();
    target_control
        .backups
        .restore(
            &target,
            imported_name,
            preview["token"].as_str().unwrap().to_string(),
        )
        .await
        .unwrap();
    assert_eq!(target_control.backups.policy(), Policy::default());
    let status = c.backups.status(&app).await.unwrap();
    assert_eq!(status["transfer"]["last"]["ok"], true);
    assert!(!status.to_string().contains("synthetic-transfer-secret"));
    assert_eq!(status["items"].as_array().unwrap().len(), 2);
    assert_eq!(Backups::open(&c.store).await.unwrap().policy(), policy);
    task.abort();
}
