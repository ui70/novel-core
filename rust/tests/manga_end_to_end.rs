//! End-to-end manga chain: business request -> signed upstream -> AES-128-CBC
//! content decrypt -> per-image download -> AES-256-GCM image decrypt -> file
//! written under the runtime src dir -> served URL/HTML -> real loopback fetch.
//!
//! The chapter body and the encrypted images are produced here with the same
//! upstream wire shapes
//! (base64(iv[16] ‖ AES-128-CBC(pkcs7(json))); image: iv[12] ‖ ct ‖ tag[16]).
//! Nothing touches the network, a device or the real device pool.

mod common;

use std::sync::Arc;

use common::{build_server, pool_json, start_loopback, Loopback, MockReply, MockUpstream, TempDir};
use fqapi_core::dispatch::{dispatch, Request};
use fqapi_core::endpoints::Server;

/// Go-generated payloads and expectations (cmd/mangafix in the pinned oracle):
/// the small PNG, the 4 KiB one, and the
/// AES-256-GCM key they were sealed with.
const FIXTURE: &str = include_str!("../testdata/manga_image_fixture.json");

fn fixture() -> serde_json::Value {
    serde_json::from_str(FIXTURE).expect("manga_image_fixture.json")
}

fn fixture_bytes(f: &serde_json::Value, key: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(f[key].as_str().expect(key))
        .expect("base64 fixture")
}

fn encrypt_upstream(plain: &[u8], secret_key_hex: &str) -> String {
    use base64::Engine as _;
    let key = hex::decode(secret_key_hex).expect("key hex");
    let iv = [0x11u8; 16];
    let body =
        fqapi_core::crypto::aes_cbc_encrypt(&fqapi_core::crypto::pkcs7_pad(plain, 16), &key, &iv);
    let mut raw = Vec::with_capacity(16 + body.len());
    raw.extend_from_slice(&iv);
    raw.extend_from_slice(&body);
    base64::engine::general_purpose::STANDARD.encode(raw)
}

fn request(path: &str, query: &str) -> Request {
    Request {
        method: "GET".to_string(),
        path: path.to_string(),
        query: query.to_string(),
        body: Vec::new(),
        headers: Vec::new(),
    }
}

/// Fetches a path from the real loopback adapter, carrying its capability.
async fn http_get(lb: &Loopback, path: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let client = reqwest::Client::builder().build().expect("client");
    let resp = client
        .get(lb.url(path))
        .send()
        .await
        .expect("loopback request");
    let status = resp.status().as_u16();
    let headers: Vec<(String, String)> = resp
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect();
    let body = resp.bytes().await.expect("body").to_vec();
    (status, headers, body)
}

async fn body_string(server: &Arc<Server>, req: &Request) -> (u16, String) {
    let resp = dispatch(server, req).await;
    let status = resp.status;
    let body = resp.into_bytes().await.expect("body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Builds the mock that answers the chapter body and one encrypted image.
async fn manga_fixture() -> (TempDir, Arc<Server>, MockUpstream, Vec<u8>, String) {
    let dir = TempDir::new("manga-e2e");
    let mock = MockUpstream::start(|req| {
        if req.path.contains("/origin/") {
            return MockReply {
                status: 200,
                headers: vec![("content-type".to_string(), "image/png".to_string())],
                body: IMAGE.with(|i| i.borrow().clone()),
            };
        }
        MockReply::json(serde_json::json!({
            "data": { "book_id": "7000000000000000001", "content": CONTENT.with(|c| c.borrow().clone()) }
        }))
    })
    .await;

    // Go-generated: the 4 KiB payload exercises the complete file path.
    let fixture = fixture();
    let f = &fixture["manga_image"];
    let image_key_hex = f["key_hex"].as_str().expect("key_hex").to_string();
    let plain =
        hex::decode(f["large_plain_hex"].as_str().expect("large_plain_hex")).expect("hex payload");
    let wire = fixture_bytes(f, "large_wire_b64");

    let chapter = serde_json::json!({
        "encrypt_key": image_key_hex,
        "picInfos": [ { "picUrl": fixture["manga_image"]["url_png"].as_str().unwrap() } ]
    })
    .to_string();
    // pool_json's least-recently-used device is index 0, whose secret_key is
    // 32 hex zeros (AES-128).
    let content = encrypt_upstream(chapter.as_bytes(), "00000000000000000000000000000000");

    IMAGE.with(|i| *i.borrow_mut() = wire);
    CONTENT.with(|c| *c.borrow_mut() = content);

    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    (dir, server, mock, plain, image_key_hex)
}

thread_local! {
    /// The encrypted body the mock upstream returns for the image URL.
    static IMAGE: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The AES-128-CBC encrypted chapter body.
    static CONTENT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

#[tokio::test]
async fn manga_chapter_is_downloaded_decrypted_written_and_served() {
    let (_dir, server, mock, plain, _key) = manga_fixture().await;

    let (status, body) =
        body_string(&server, &request("/api/v1/manga/7507512821328904729", "")).await;
    assert_eq!(status, 200, "body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json envelope");
    let images = parsed["images"].as_array().expect("images array");
    let seen: Vec<String> = mock.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        images.len(),
        1,
        "one picture must be decrypted: {body} | upstream requests: {seen:?}"
    );
    let served = images[0].as_str().expect("served url");
    assert!(served.starts_with("/src/"), "served url: {served}");

    // The business request went out signed to the mock, and the image was
    // fetched from the URL carried inside the decrypted chapter body.
    let paths: Vec<String> = mock.requests().iter().map(|r| r.path.clone()).collect();
    assert!(
        paths.iter().any(|p| p.contains("/reading/reader/")),
        "chapter request: {paths:?}"
    );
    assert!(
        paths.iter().any(|p| p.contains("/origin/1.png")),
        "image request: {paths:?}"
    );

    // The file on disk is the decrypted plaintext, byte for byte.
    let written = std::fs::read(
        std::path::Path::new(&server.ctx.src_dir).join(served.trim_start_matches("/src/")),
    )
    .expect("written image");
    assert_eq!(
        written, plain,
        "the stored image must be the decrypted payload"
    );

    // The served URL really answers over the loopback adapter.
    let lb = start_loopback(server).await;
    let (s, _headers, fetched) = http_get(&lb, served).await;
    assert_eq!(s, 200);
    assert_eq!(
        fetched, plain,
        "the served image must match the decrypted payload"
    );
    lb.task.abort();
}

#[tokio::test]
async fn show_html_returns_img_tags_pointing_at_the_served_files() {
    let (_dir, server, _mock, plain, _key) = manga_fixture().await;

    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "show_html=1")).await;
    assert_eq!(status, 200, "body: {body}");
    let html = serde_json::from_str::<serde_json::Value>(&body).expect("json")["content"]
        .as_str()
        .expect("content html")
        .to_string();
    assert!(html.contains("<img src=\"/src/"), "html: {html}");
    let name = html
        .split("<img src=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("src");
    let written = std::fs::read(
        std::path::Path::new(&server.ctx.src_dir).join(name.trim_start_matches("/src/")),
    )
    .expect("written image");
    assert_eq!(written, plain);
}

#[tokio::test]
async fn a_tampered_image_is_skipped_instead_of_being_published() {
    let (_dir, server, _mock, _plain, _key) = manga_fixture().await;
    // Corrupt the tag of the downloaded image.
    IMAGE.with(|i| {
        let mut v = i.borrow_mut();
        let last = v.len() - 1;
        v[last] ^= 0xff;
    });

    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "")).await;
    assert_eq!(status, 500, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(parsed["success"], false);
    assert_eq!(parsed["error"], "manga images: no usable pages");
    assert!(parsed.get("images").is_none());
}

/// Builds a chapter body whose picInfos list `urls` in order, encrypted for
/// the pool's first device (secret key 32 hex zeros).
fn chapter_body(urls: &[&str], encrypt_key_hex: &str) -> String {
    let pic_infos: Vec<serde_json::Value> = urls
        .iter()
        .map(|u| serde_json::json!({ "picUrl": u }))
        .collect();
    encrypt_upstream(
        serde_json::json!({
            "encrypt_key": encrypt_key_hex,
            "picInfos": pic_infos,
        })
        .to_string()
        .as_bytes(),
        "00000000000000000000000000000000",
    )
}

/// A chapter with several pictures must serve them in picInfos order, even
/// though the download pass works on a bounded batch at once.
#[tokio::test]
async fn several_pictures_are_served_in_picinfo_order() {
    let fixture = fixture();
    let f = &fixture["manga_image"];
    let image_key_hex = f["key_hex"].as_str().expect("key_hex").to_string();
    let wire = fixture_bytes(f, "large_wire_b64");
    let plain = hex::decode(f["large_plain_hex"].as_str().expect("large_plain_hex")).unwrap();

    // Same encrypted bytes under four URL extensions: each URL yields its own
    // content-addressed name, so the served order is observable without
    // re-encrypting the payload.
    let urls = [
        "https://p3-novel.byteimg.com/origin/1.png",
        "https://p3-novel.byteimg.com/origin/2.jpg?a=1&b=2",
        "https://p3-novel.byteimg.com/origin/3.gif",
        "https://p3-novel.byteimg.com/origin/4.webp",
    ];
    let content = chapter_body(&urls, &image_key_hex);

    let dir = TempDir::new("manga-order");
    let wire_for_mock = wire.clone();
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/origin/") {
            MockReply {
                status: 200,
                headers: vec![("content-type".to_string(), "image/png".to_string())],
                body: wire_for_mock.clone(),
            }
        } else {
            MockReply::json(serde_json::json!({
                "data": { "book_id": "7000000000000000001", "content": content }
            }))
        }
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "")).await;
    assert_eq!(status, 200, "body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
    let images: Vec<&str> = parsed["images"]
        .as_array()
        .expect("images array")
        .iter()
        .map(|v| v.as_str().expect("served url"))
        .collect();
    assert_eq!(images.len(), urls.len(), "all pictures served: {body}");
    let formats: Vec<&str> = images
        .iter()
        .map(|u| u.rsplit_once('.').expect("extension").1)
        .collect();
    assert_eq!(
        formats,
        ["png", "jpg", "gif", "webp"],
        "the served order must follow picInfos: {images:?}"
    );
    for served in &images {
        let written = std::fs::read(
            std::path::Path::new(&server.ctx.src_dir).join(served.trim_start_matches("/src/")),
        )
        .expect("written image");
        assert_eq!(written, plain, "stored image must be the decrypted payload");
    }
}

#[tokio::test]
async fn a_failed_image_is_skipped_without_reordering_the_rest() {
    let fixture = fixture();
    let f = &fixture["manga_image"];
    let image_key_hex = f["key_hex"].as_str().expect("key_hex").to_string();
    let wire = fixture_bytes(f, "large_wire_b64");
    let plain = hex::decode(f["large_plain_hex"].as_str().expect("large_plain_hex")).unwrap();

    let urls = [
        "https://p3-novel.byteimg.com/origin/ok-1.png",
        "https://p3-novel.byteimg.com/origin/missing.jpg",
        "https://p3-novel.byteimg.com/origin/ok-2.gif",
    ];
    let content = chapter_body(&urls, &image_key_hex);

    let dir = TempDir::new("manga-skip");
    let wire_for_mock = wire.clone();
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/missing") {
            return MockReply::status(404);
        }
        if req.path.contains("/origin/") {
            return MockReply {
                status: 200,
                headers: vec![("content-type".to_string(), "image/png".to_string())],
                body: wire_for_mock.clone(),
            };
        }
        MockReply::json(serde_json::json!({
            "data": { "book_id": "7000000000000000001", "content": content }
        }))
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;

    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "")).await;
    assert_eq!(status, 200, "body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
    assert_eq!(parsed["page_count"], 3);
    assert_eq!(parsed["failed_pages"], serde_json::json!([2]));
    assert_eq!(
        mock.requests()
            .iter()
            .filter(|r| r.path.contains("/missing"))
            .count(),
        1
    );
    let images: Vec<&str> = parsed["images"]
        .as_array()
        .expect("images array")
        .iter()
        .map(|v| v.as_str().expect("served url"))
        .collect();
    let formats: Vec<&str> = images
        .iter()
        .map(|u| u.rsplit_once('.').expect("extension").1)
        .collect();
    assert_eq!(
        formats,
        ["png", "gif"],
        "a failed download must be skipped, not reorder the others: {images:?}"
    );
    assert!(
        mock.requests()
            .iter()
            .any(|r| r.path.contains("/missing.jpg")),
        "the failing image must still have been requested"
    );
    assert_eq!(
        std::fs::read(
            std::path::Path::new(&server.ctx.src_dir).join(images[0].trim_start_matches("/src/"))
        )
        .unwrap(),
        plain
    );
    assert_eq!(
        std::fs::read(
            std::path::Path::new(&server.ctx.src_dir).join(images[1].trim_start_matches("/src/"))
        )
        .unwrap(),
        plain
    );
}

/// Regression for issue #241: when the primary manga content path fails, the
/// chapter-specific `full` endpoint must win over the book-level `book_detail`
/// fallback. Otherwise every chapter returns the first chapter's materials.
#[tokio::test]
async fn manga_falls_back_to_full_chapter_content_instead_of_book_detail() {
    let chapter_one =
        r#"{"materials":{"img_0":{"data":{"web_uri":"novel-pic/chapter-one"},"type":"img"}}}"#;
    let chapter_two = r#"{"picInfos":[],"materials":{"img_0":{"data":{"web_uri":"novel-pic/chapter-two"},"type":"img"}}}"#;
    let primary = serde_json::json!({
        "data": { "content": "Invalid", "novel_data": { "book_id": "7000000000000000001" } }
    });
    let book_detail = serde_json::json!({ "data": { "content": chapter_one } });
    let full = serde_json::json!({
        "code": 0,
        "data": {
            "item_infos": {
                "chapter-two": { "content": chapter_two, "title": "第2话" }
            }
        }
    });

    let dir = TempDir::new("manga-full-fallback");
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/novelfm/playerapi/full/mget") {
            return MockReply::json(full.clone());
        }
        if req.path.contains("/reading/bookapi/detail") {
            return MockReply::json(book_detail.clone());
        }
        MockReply::json(primary.clone())
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;

    let (status, body) = body_string(&server, &request("/api/v1/manga/chapter-two", "")).await;
    assert_eq!(status, 200, "body: {body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
    let images: Vec<&str> = parsed["images"]
        .as_array()
        .expect("images array")
        .iter()
        .map(|v| v.as_str().expect("image url"))
        .collect();
    assert_eq!(images.len(), 1, "body: {body}");
    assert!(
        images[0].contains("chapter-two"),
        "the chapter-specific image must be used: {images:?}"
    );
    assert!(
        !images[0].contains("chapter-one"),
        "book-level materials must not win: {images:?}"
    );
    assert!(
        !mock
            .requests()
            .iter()
            .any(|r| r.path.contains("/reading/bookapi/detail")),
        "book_detail must not be called when the full fallback succeeds"
    );
}

#[tokio::test]
async fn a_transient_cdn_failure_retries_once_with_the_same_url_and_no_device_auth() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let f = &fixture()["manga_image"];
    let key = f["key_hex"].as_str().unwrap();
    let image = fixture_bytes(f, "wire_b64");
    let chapter = serde_json::json!({
        "encrypt_key": key,
        "picInfos": [{"picUrl":"https://p3-novel.byteimg.com/origin/1.png?t=1&sign=test%2Bvalue"}]
    })
    .to_string()
    .replace('&', "&amp;")
    .replace('"', "&quot;");
    let encrypted = encrypt_upstream(chapter.as_bytes(), &"0".repeat(32));
    let attempts = AtomicUsize::new(0);
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/origin/") {
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                return MockReply::status(503);
            }
            return MockReply {
                status: 200,
                headers: vec![],
                body: image.clone(),
            };
        }
        MockReply::json(serde_json::json!({"data":{"1":{"content":encrypted}}}))
    })
    .await;
    let dir = TempDir::new("manga-transient");
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "api_type=batch")).await;
    assert_eq!(status, 200, "{body}");
    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["images"].as_array().unwrap().len(), 1);
    assert!(!body.contains("sign="));
    let requests = mock.requests();
    let pictures: Vec<_> = requests
        .iter()
        .filter(|r| r.path.contains("/origin/"))
        .collect();
    assert_eq!(pictures.len(), 2);
    for r in pictures {
        assert_eq!(r.query, "t=1&sign=test%2Bvalue");
        assert!(r.header("x-gorgon").is_none());
        assert!(r.header("user-agent").is_some());
    }
    assert_eq!(server.ctx.pool.ready_count().await, 5);
}

#[tokio::test]
async fn an_expired_cdn_link_uses_only_the_requested_fallback_chapter() {
    let content = chapter_body(
        &["https://p3-novel.byteimg.com/origin/stale?sign=test"],
        &"0".repeat(64),
    );
    let dir = TempDir::new("manga-expiry");
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/origin/") {
            return MockReply::status(403);
        }
        if req.path.contains("/novelfm/playerapi/full/mget") {
            return MockReply::json(serde_json::json!({"data":{"item_infos":[
                {"item_id":"1","content":"<img src=\"https://example.org/wrong\">"},
                {"item_id":2,"content":"<img src=\"https://example.org/right\">"}
            ]}}));
        }
        MockReply::json(serde_json::json!({"data":{"book_id":23,"content":content}}))
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let (status, body) = body_string(&server, &request("/api/v1/manga/2", "")).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("/right") && !body.contains("/wrong"));
    assert_eq!(mock.requests().len(), 3);
    assert_eq!(server.ctx.pool.ready_count().await, 5);
}

#[tokio::test]
async fn device_failure_is_not_replaced_with_a_chapter_error() {
    let dir = TempDir::new("manga-registration");
    let mock = MockUpstream::start(|_| MockReply::status(403)).await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(0)).await;
    let (status, body) = body_string(&server, &request("/api/v1/manga/2", "book_id=123")).await;
    assert_eq!(status, 500);
    assert!(
        body.contains("device_register:") && !body.contains("retry_after="),
        "{body}"
    );
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn known_book_can_recover_a_missing_or_malformed_primary_without_repeating_it() {
    for status in [404, 200] {
        let dir = TempDir::new("manga-fallback");
        let mock = MockUpstream::start(move |req| {
            if req.path.contains("/novelfm/playerapi/full/mget") {
                return MockReply::json(serde_json::json!({"data":{"item_infos":{
                    "1":{"content":"<img src=\"https://example.org/right\">"}
                }}}));
            }
            MockReply {
                status,
                headers: vec![],
                body: b"not json".to_vec(),
            }
        })
        .await;
        let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
        let (code, body) = body_string(&server, &request("/api/v1/manga/1", "book_id=23")).await;
        assert_eq!(code, 200, "{body}");
        assert!(body.contains("/right"));
        assert_eq!(mock.requests().len(), 2);
    }
}

#[tokio::test]
async fn rejected_chapter_never_falls_back_or_exposes_the_response_body() {
    let dir = TempDir::new("manga-reject");
    let mock = MockUpstream::start(|_| {
        MockReply::json(serde_json::json!({"code":403, "message":"private upstream detail"}))
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let (code, body) = body_string(&server, &request("/api/v1/manga/1", "book_id=23")).await;
    assert_eq!(code, 500);
    assert!(body.contains("manga chapter: upstream rejected request"));
    assert!(!body.contains("private upstream detail"));
    assert_eq!(mock.requests().len(), 1);
}

/// A business refusal is not a device failure. Even on success the only
/// permitted follow-up is one full request for this exact book and chapter.
async fn chapter_exchange(
    query: &str,
    primary: MockReply,
    fallback: Option<MockReply>,
) -> (u16, String) {
    let dir = TempDir::new("manga-exchange");
    let expect_full = fallback.is_some();
    let mock = MockUpstream::start(move |req| {
        if req.path.contains("/novelfm/playerapi/full/mget") {
            return fallback.clone().unwrap_or_else(|| MockReply::status(404));
        }
        primary.clone()
    })
    .await;
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let result = body_string(&server, &request("/api/v1/manga/2", query)).await;
    let calls = mock.requests();
    assert_eq!(
        calls.len(),
        if expect_full { 2 } else { 1 },
        "unexpected retries or fallback: {:?}",
        calls.iter().map(|r| r.path.as_str()).collect::<Vec<_>>()
    );
    let params = url::form_urlencoded::parse(calls[0].query.as_bytes()).collect::<Vec<_>>();
    let check_param = |key: &str, value: &str| {
        let values: Vec<_> = params
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.as_ref())
            .collect();
        assert_eq!(values, [value], "{key}");
    };
    if query.contains("book_id=23") {
        check_param("book_id", "23");
        if query.contains("api_type=batch") {
            assert_eq!(calls[0].path, "/reading/reader/batch_full/v");
            check_param("item_ids", "2");
            check_param("req_type", "1");
        } else {
            assert_eq!(calls[0].path, "/reading/reader/full/v");
            check_param("item_id", "2");
            check_param("req_type", "0");
            assert_eq!(
                calls[0].header("accept"),
                Some("application/json; charset=utf-8")
            );
            check_param("unlock_mode", "0");
            check_param("key_register_ts", "0");
            for name in ["iid", "device_id", "cdid", "klink_egdi", "version_name"] {
                assert!(
                    params
                        .iter()
                        .any(|(k, v)| k == name && !v.is_empty() && !v.contains('{')),
                    "{name}"
                );
            }
        }
    } else {
        assert_eq!(calls[0].path, "/reading/reader/full/v/");
        check_param("item_id", "2");
    }
    if expect_full {
        assert!(calls[1].path.contains("/novelfm/playerapi/full/mget"));
        let payload: serde_json::Value = serde_json::from_slice(&calls[1].body).unwrap();
        assert_eq!(payload["book_id"], "23");
        assert_eq!(payload["item_ids"], serde_json::json!(["2"]));
    }
    assert_eq!(server.ctx.pool.ready_count().await, 5);
    result
}

const PAGE: &str = r#"<img src="https://example.org/private-page">"#;

#[tokio::test]
async fn empty_200_is_distinct_from_bad_json_and_can_recover_once() {
    for bytes in [b"".as_slice(), b" \t\r\n", b"\xef\xbb\xbf\r\n"] {
        let empty = MockReply {
            body: bytes.to_vec(),
            ..MockReply::status(200)
        };
        for (query, primary, fallback) in [
            ("", empty.clone(), None),
            ("book_id=23", MockReply::status(404), Some(empty.clone())),
        ] {
            let (status, body) = chapter_exchange(query, primary, fallback).await;
            assert_eq!(status, 500, "{body}");
            assert!(body.contains("manga chapter: empty response"), "{body}");
        }
        let fallback = MockReply::json(serde_json::json!({"data":{"item_infos":[
            {"item_id":"1","code":110},
            {"item_id":2,"code":"0","content":PAGE}
        ]}}));
        let (status, body) = chapter_exchange("book_id=23", empty, Some(fallback)).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("private-page"), "{body}");
    }
    let malformed = MockReply {
        body: b"{not json".to_vec(),
        ..MockReply::status(200)
    };
    for (query, primary, fallback) in [
        ("", malformed.clone(), None),
        ("book_id=23", MockReply::status(200), Some(malformed)),
    ] {
        let (status, body) = chapter_exchange(query, primary, fallback).await;
        assert_eq!(status, 500);
        assert!(body.contains("manga chapter: invalid response"), "{body}");
    }
}

fn assert_chapter_refusal((status, body): (u16, String)) {
    assert_eq!(status, 500, "{body}");
    assert!(
        body.contains("manga chapter: upstream rejected request (code=110)"),
        "{body}"
    );
    assert!(!body.contains("private"), "{body}");
}

#[tokio::test]
async fn chapter_refusal_beats_usable_content_and_never_retries() {
    use serde_json::json;
    let encoded = encrypt_upstream(PAGE.as_bytes(), &"0".repeat(32));
    for (query, reply) in [
        (
            "book_id=23",
            json!({"code":110,"message":"private","data":{"content":encoded}}),
        ),
        (
            "book_id=23",
            json!({"code":0,"data":{"code":"110","content":encoded}}),
        ),
        (
            "book_id=23",
            json!({"code":0,"data":{"novel_data":{"code":110},"content":encoded}}),
        ),
        (
            "book_id=23",
            json!({"code":0,"BaseResp":{"StatusCode":"110"},"data":{"content":encoded}}),
        ),
        (
            "book_id=23&api_type=batch",
            json!({"data":{"2":{"code":110,"content":encoded}}}),
        ),
    ] {
        assert_chapter_refusal(chapter_exchange(query, MockReply::json(reply), None).await);
    }
}

#[tokio::test]
async fn full_chapter_refusal_beats_usable_content_and_never_retries() {
    use serde_json::json;
    for reply in [
        json!({"code":"110","message":"private","data":{"item_infos":{"2":{"content":PAGE}}}}),
        json!({"data":{"code":110,"item_infos":{"2":{"content":PAGE}}}}),
        json!({"data":{"item_infos":{"2":{"code":"110","content":PAGE}}}}),
        json!({"data":{"item_infos":[{"item_id":"2","code":110,"content":PAGE}]}}),
        json!({"data":{"item_infos":[{"itemId":2,"base_resp":{"status_code":110},"content":PAGE}]}}),
    ] {
        assert_chapter_refusal(
            chapter_exchange(
                "book_id=23",
                MockReply::status(200),
                Some(MockReply::json(reply)),
            )
            .await,
        );
    }
}

#[tokio::test]
async fn explicit_chapter_id_conflicts_never_publish_the_wrong_page() {
    use serde_json::json;
    let encoded = encrypt_upstream(PAGE.as_bytes(), &"0".repeat(32));
    let wrong = MockReply::json(json!({"data":{"item_id":"1","content":encoded}}));
    let (status, body) = chapter_exchange("", wrong, None).await;
    assert_eq!(status, 500, "{body}");
    assert!(!body.contains("private-page"));
    for infos in [
        json!({"2":{"item_id":1,"content":PAGE}}),
        json!([{"item_id":"1","content":PAGE}]),
        json!([{"itemId":2,"item_id":"1","content":PAGE}]),
        json!([{"itemId":2,"content":PAGE},{"item_id":"2","content":PAGE}]),
    ] {
        let fallback = MockReply::json(json!({"data":{"item_infos":infos}}));
        let (status, body) =
            chapter_exchange("book_id=23", MockReply::status(200), Some(fallback)).await;
        assert_eq!(status, 500, "{body}");
        assert!(!body.contains("private-page"));
    }
}

#[tokio::test]
async fn keyed_single_chapter_accepts_bom_and_ignores_other_items() {
    let encoded = encrypt_upstream(PAGE.as_bytes(), &"0".repeat(32));
    let mut primary = MockReply::json(serde_json::json!({
        "code":"200", "data":{"1":{"code":110},"2":{"itemId":2,"content":encoded}}
    }));
    primary.body.splice(..0, [0xef, 0xbb, 0xbf]);
    let (status, body) = chapter_exchange("book_id=23", primary, None).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("private-page"));
}

#[tokio::test]
async fn chapter_identity_inside_picture_payload_must_match_the_request() {
    for item_id in [1, 2] {
        let content = serde_json::json!({
            "itemId": item_id,
            "materials":{"img_0":{"data":{"web_uri":"novel-pic/private-page"},"type":"img"}}
        });
        let encoded = encrypt_upstream(content.to_string().as_bytes(), &"0".repeat(32));
        let primary =
            MockReply::json(serde_json::json!({"data":{"item_id":"2","content":encoded}}));
        let (status, body) = chapter_exchange("", primary, None).await;
        assert_eq!(status, if item_id == 2 { 200 } else { 500 }, "{body}");
        assert_eq!(body.contains("private-page"), item_id == 2, "{body}");
    }
}

#[tokio::test]
async fn book_aware_reader_accepts_compressed_chapter_with_nested_ids() {
    // Synthetic fixture; only the field layout and flags model the capture.
    let encoded = encrypt_upstream(&fqapi_core::crypto::gzip(PAGE.as_bytes()), &"0".repeat(32));
    let primary = MockReply::json(serde_json::json!({
        "code":0, "data":{
            "novel_data":{"book_id":"23","item_id":2},
            "compress_status":1, "crypt_status":0, "text_type":2,
            "content":format!("\n{encoded}\n")
        }
    }));
    for query in ["book_id=23", "book_id=23&api_type=batch", ""] {
        let (status, body) = chapter_exchange(query, primary.clone(), None).await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("private-page"));
    }
}

#[tokio::test]
async fn conflicting_book_or_nested_chapter_ids_stop_before_images_or_retry() {
    use serde_json::json;
    let encoded = encrypt_upstream(PAGE.as_bytes(), &"0".repeat(32));
    for data in [
        json!({"bookId":"24","content":encoded}),
        json!({"novel_data":{"book_id":24},"content":encoded}),
        json!({"novel_data":{"item_id":"3"},"content":encoded}),
        json!({"2":{"novel_data":{"book_id":24},"content":encoded}}),
    ] {
        let primary = MockReply::json(json!({"data":data}));
        let (status, body) = chapter_exchange("book_id=23", primary, None).await;
        assert_eq!(status, 500, "{body}");
        assert!(body.contains("mismatch") && !body.contains("private-page"));
    }
    let fallback = MockReply::json(json!({"data":{"item_infos":{
        "2":{"novel_data":{"book_id":"24"},"content":PAGE}
    }}}));
    let (status, body) =
        chapter_exchange("book_id=23", MockReply::status(200), Some(fallback)).await;
    assert_eq!(status, 500, "{body}");
    assert!(body.contains("book mismatch") && !body.contains("private-page"));
}

#[tokio::test]
async fn comic_refusals_keep_only_safe_codes_on_both_paths() {
    for code in [401, 403, 429] {
        let refused = serde_json::json!({"base_resp":{"status_code":code.to_string()}, "message":"private", "content":PAGE});
        for (primary, fallback) in [
            (MockReply::json(serde_json::json!({"data":refused})), None),
            (
                MockReply::status(200),
                Some(MockReply::json(
                    serde_json::json!({"data":{"item_infos":{"2":refused}}}),
                )),
            ),
        ] {
            let (status, body) = chapter_exchange("book_id=23", primary, fallback).await;
            assert_eq!(status, 500);
            assert!(body.contains(&format!("upstream rejected request (code={code})")));
            assert!(!body.contains("private"));
        }
    }
}

#[tokio::test]
async fn two_empty_book_routes_use_image_reader_once_and_validate_before_download() {
    for (id, code, expected, bom) in [
        ("2", 0, 200, false),
        ("2", 0, 200, true),
        ("3", 0, 500, false),
        ("2", 110, 500, false),
    ] {
        let dir = TempDir::new("manga-reader");
        let mock = MockUpstream::start(move |req| {
            if req.path.contains("/origin/") {
                return MockReply {
                    body: fixture_bytes(&fixture()["manga_image"], "large_wire_b64"),
                    ..MockReply::status(200)
                };
            }
            if req.path == "/api/novel/book/reader/content/v1" {
                let f = fixture();
                let image = &f["manga_image"];
                let payload = serde_json::json!({
                    "book_id": "23", "item_id": id, "encrypt_key": image["key_hex"],
                    "picInfos": [{"picUrl": image["url_png"]}]
                });
                return MockReply::json(serde_json::json!({
                    "code": code, "data": {"content": payload.to_string()}
                }));
            }
            MockReply {
                body: if req.path.contains("/novelfm/playerapi/full/mget") && bom {
                    b"\xef\xbb\xbf \r\n".to_vec()
                } else {
                    Vec::new()
                },
                ..MockReply::status(200)
            }
        })
        .await;
        let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
        let (status, body) = body_string(&server, &request("/api/v1/manga/2", "book_id=23")).await;
        assert_eq!(status, expected, "{body}");
        let calls = mock.requests();
        assert_eq!(calls.len(), if expected == 200 { 4 } else { 3 });
        assert_eq!(calls[2].path, "/api/novel/book/reader/content/v1");
        assert!(calls[2].query.contains("item_id=2"));
        if expected == 200 {
            assert!(body.contains("/src/"), "{body}");
        } else if code == 110 {
            assert!(body.contains("code=110"), "{body}");
        } else {
            assert!(body.contains("chapter mismatch"), "{body}");
        }
    }
}

#[tokio::test]
async fn only_missing_gateway_pages_retry_and_attempts_are_bounded() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let f = &fixture()["manga_image"];
    let image = fixture_bytes(f, "wire_b64");
    let chapter = chapter_body(
        &[
            "https://p3-novel.byteimg.com/origin/good",
            "https://p3-novel.byteimg.com/origin/busy",
            "https://p3-novel.byteimg.com/origin/down",
            "https://p3-novel.byteimg.com/origin/denied",
        ],
        f["key_hex"].as_str().unwrap(),
    );
    let busy = AtomicUsize::new(0);
    let mock = MockUpstream::start(move |req| match req.path.as_str() {
        "/origin/busy" if busy.fetch_add(1, Ordering::Relaxed) < 2 => MockReply::status(503),
        "/origin/down" => MockReply::status(502),
        "/origin/denied" => MockReply::status(403),
        "/origin/good" | "/origin/busy" => MockReply {
            body: image.clone(),
            ..MockReply::status(200)
        },
        _ => MockReply::json(serde_json::json!({"data":{"content":chapter}})),
    })
    .await;
    let dir = TempDir::new("manga-gateway");
    let server = build_server(&dir, Some(mock.origin.clone()), &[], &[], &pool_json(5)).await;
    let (status, body) = body_string(&server, &request("/api/v1/manga/1", "")).await;
    assert_eq!(status, 200, "{body}");
    let data: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(data["failed_pages"], serde_json::json!([3, 4]));
    let calls = mock.requests();
    for (path, expected) in [("good", 1), ("busy", 3), ("down", 4), ("denied", 1)] {
        assert_eq!(
            calls
                .iter()
                .filter(|r| r.path == format!("/origin/{path}"))
                .count(),
            expected
        );
    }
}
