//! Paragraph-comment fallback contract.
//!
//! The primary comment-list endpoint rejects paragraph requests on current
//! devices (`code=110001`). The reading client still serves paragraph comments
//! through the legacy idea comment reader, so the core re-shapes that payload
//! into the primary envelope. Book reviews (and working primary responses)
//! must never touch the fallback.

mod common;

use common::{
    build_server, identity_setup_reply, pool_json, query_map, MockReply, MockUpstream, TempDir,
};
use fqapi_core::dispatch::{dispatch, Request};
use serde_json::{json, Value};
use std::sync::Arc;

fn api_get(path: &str, query: &str) -> Request {
    Request {
        method: "GET".to_string(),
        path: path.to_string(),
        query: query.to_string(),
        body: Vec::new(),
        headers: Vec::new(),
    }
}

async fn json_body(resp: fqapi_core::dispatch::Response) -> (u16, Value) {
    let status = resp.status;
    let bytes = resp.into_bytes().await.expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        panic!(
            "response is not JSON ({e}): {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, value)
}

fn legacy_payload() -> Value {
    json!({
        "code": 0,
        "message": "success",
        "data": {
            "comments": [{
                "comment_id": "7673571582642570045",
                "text": "段评内容",
                "comment_type": 1,
                "create_timestamp": 1786646180,
                "group_id": "7276663560427471412",
                "service_id": "svc",
                "status": 1,
                "digg_count": 9,
                "reply_count": 2,
                "read_duration": 61,
                "has_author_digg": true,
                "creator_id": "104957777655",
                "image_data": [{
                    "expand_web_url": "https://example.test/comment.jpg",
                    "web_uri": "https://example.test/comment-small.jpg"
                }],
                "permission_executed_by": {"3": 0, "4": 0},
                "user_info": {
                    "user_id": "321516697821774",
                    "user_name": "读者甲",
                    "user_avatar": "http://example.test/avatar.png",
                    "is_author": true
                }
            }],
            "count": 80964,
            "has_more": true,
            "next_offset": 21
        }
    })
}

fn upstream_for(
    primary: Value,
    legacy: Value,
) -> impl Fn(&common::Recorded) -> MockReply + Send + Sync + 'static {
    move |request| {
        if let Some(reply) = identity_setup_reply(request) {
            return reply;
        }
        if request.path.starts_with("/novel/commentapi/comment/list/") {
            return MockReply::json(primary.clone());
        }
        if request.path == "/reading/ugc/idea/comment_list/v" {
            return MockReply::json(legacy.clone());
        }
        MockReply::json(json!({"code": 404, "message": "unexpected"}))
    }
}

#[tokio::test]
async fn paragraph_primary_error_falls_back_to_legacy_and_re_shapes_payload() {
    let upstream = MockUpstream::start(upstream_for(
        json!({"code": 110001, "message": "未知异常"}),
        legacy_payload(),
    ))
    .await;
    let dir = TempDir::new("paragraph-fallback");
    let server =
        Arc::new(build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(2)).await);
    let (status, body) = json_body(
        dispatch(
            &server,
            &api_get(
                "/api/v1/books/7535538904091331608/reviews",
                "book_id=7535538904091331608&group_id=7276663560427471412&group_type=15\
                 &comment_source=2&comment_type=1&server_channel=38&para_index=8\
                 &item_version=ver-1&count=20&cursor=20",
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["code"], 0, "fallback must be normalised to success");

    let requests = upstream.requests();
    let post = requests
        .iter()
        .find(|r| r.path.starts_with("/novel/commentapi/comment/list/"))
        .expect("primary POST");
    assert_eq!(post.method, "POST");
    let legacy = requests
        .iter()
        .find(|r| r.path == "/reading/ugc/idea/comment_list/v")
        .expect("legacy GET");
    assert_eq!(legacy.method, "GET");
    let query = query_map(&legacy.query);
    assert_eq!(
        query.get("book_id").map(String::as_str),
        Some("7535538904091331608")
    );
    assert_eq!(
        query.get("item_id").map(String::as_str),
        Some("7276663560427471412")
    );
    assert_eq!(query.get("item_version").map(String::as_str), Some("ver-1"));
    assert_eq!(query.get("para_index").map(String::as_str), Some("8"));
    assert_eq!(query.get("offset").map(String::as_str), Some("20"));
    assert_eq!(query.get("count").map(String::as_str), Some("20"));
    assert_eq!(query.get("sort").map(String::as_str), Some("1"));
    assert_eq!(query.get("query_type").map(String::as_str), Some("0"));
    assert_eq!(
        query.get("should_not_impr").map(String::as_str),
        Some("false")
    );
    assert_eq!(
        query.get("klink_egdi").map(String::as_str),
        Some("AALICSHyibT6nso6vVhSmUYe_M0JfTI3jPPJpWMYHGCMGTCBcTviDZNx")
    );
    assert_eq!(query.get("aid").map(String::as_str), Some("1967"));
    assert_eq!(query.get("version_code").map(String::as_str), Some("72432"));
    assert_eq!(
        query.get("device_platform").map(String::as_str),
        Some("android")
    );

    assert_eq!(body["data"]["common_list_info"]["total"], 80964);
    assert_eq!(body["data"]["common_list_info"]["has_more"], true);
    assert_eq!(body["data"]["common_list_info"]["cursor"], "21");
    let comment = &body["data"]["data_list"][0]["comment"];
    assert_eq!(comment["comment_id"], "7673571582642570045");
    assert_eq!(comment["common"]["content"]["text"], "段评内容");
    assert_eq!(
        comment["common"]["content"]["image_data_list"]["image_data"][0]["web_url"],
        "https://example.test/comment.jpg"
    );
    assert_eq!(
        comment["common"]["user_info"]["base_info"]["user_name"],
        "读者甲"
    );
    // Legacy user ids are namespaced tokens; creator_id is the numeric author
    // id the reader uses for ordering and the author badge.
    assert_eq!(
        comment["common"]["user_info"]["base_info"]["user_id_str"],
        "104957777655"
    );
    assert_eq!(
        comment["common"]["user_info"]["user_tag"]["is_author"],
        true
    );
    assert_eq!(comment["stat"]["digg_count"], 9);
    assert_eq!(comment["stat"]["reply_count"], 2);
    assert_eq!(comment["stat"]["read_duration"], 61);
    assert_eq!(comment["user_action"]["author_digg_time"], 1);
    // Maps are truthy to the shell's flag parser; the legacy map must be
    // collapsed to a scalar so visible comments are not hidden.
    assert_eq!(comment["permission_executed_by"], 0);
    upstream.shutdown();
}

#[tokio::test]
async fn paragraph_fallback_preserves_order_nulls_defaults_and_image_priority() {
    let legacy = json!({
        "code": 200,
        "data": {
            "next_offset": "00021",
            "count": "2",
            "comments": [
                {
                    "comment_id": "first",
                    "user_info": {"user_id": 42},
                    "text": null,
                    "date_suffix_text": "已编辑",
                    "permission_executed_by": {"3": 1},
                    "image_data": [
                        {"web_url": "first", "expand_web_url": "unused"},
                        {},
                        {"web_uri": "last"}
                    ]
                },
                {"comment_id": "second", "user_info": null}
            ]
        }
    });
    let upstream = MockUpstream::start(upstream_for(json!({"code": 110001}), legacy)).await;
    let dir = TempDir::new("paragraph-fallback-shape");
    let server =
        Arc::new(build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(2)).await);
    let (status, body) = json_body(
        dispatch(
            &server,
            &api_get(
                "/api/v1/books/7535538904091331608/reviews",
                "group_id=7276663560427471412&group_type=15&para_index=0",
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["message"], "success");
    assert_eq!(
        body["data"]["common_list_info"],
        json!({"cursor": "00021", "total": "2", "has_more": false})
    );
    let rows = body["data"]["data_list"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["data_type"], 0);
    let first = &rows[0]["comment"];
    assert_eq!(first["comment_id"], "first");
    assert_eq!(first["permission_executed_by"], 1);
    assert_eq!(first["common"]["date_suffix_text"], "已编辑");
    assert_eq!(first["common"]["user_info"]["base_info"]["user_id_str"], 42);
    assert_eq!(
        first["common"]["content"],
        json!({"text": null, "image_data_list": {
            "image_data": [{"web_url": "first"}, {"web_url": "last"}]
        }})
    );
    let second = &rows[1]["comment"];
    assert_eq!(second["comment_id"], "second");
    assert_eq!(second["permission_executed_by"], 0);
    assert_eq!(
        second["common"]["user_info"]["base_info"]["user_id_str"],
        ""
    );
    assert!(second["common"].get("date_suffix_text").is_none());
    assert_eq!(
        second["common"]["content"],
        json!({"text": "", "image_data_list": {"image_data": []}})
    );
    upstream.shutdown();
}

#[tokio::test]
async fn book_review_errors_do_not_call_the_paragraph_fallback() {
    let upstream = MockUpstream::start(upstream_for(
        json!({"code": 110001, "message": "未知异常"}),
        legacy_payload(),
    ))
    .await;
    let dir = TempDir::new("book-review-no-fallback");
    let server =
        Arc::new(build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(2)).await);
    let (status, body) = json_body(
        dispatch(
            &server,
            &api_get(
                "/api/v1/books/7535538904091331608/reviews",
                "book_id=7535538904091331608&group_type=1&comment_source=1&comment_type=2&server_channel=7",
            ),
        )
        .await,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["code"], 110001);
    assert!(upstream
        .requests()
        .iter()
        .all(|r| r.path != "/reading/ugc/idea/comment_list/v"));
    upstream.shutdown();
}

#[tokio::test]
async fn paragraph_primary_success_keeps_the_primary_payload() {
    let primary = json!({
        "code": 0,
        "data": {"common_list_info": {"total": 1, "has_more": false, "cursor": "1"},
                 "data_list": [{"comment": {"comment_id": "p1", "common": {"content": {"text": "主接口评论"}}}}]}
    });
    let upstream = MockUpstream::start(upstream_for(primary.clone(), legacy_payload())).await;
    let dir = TempDir::new("paragraph-primary-ok");
    let server =
        Arc::new(build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(2)).await);
    let (_, body) = json_body(
        dispatch(
            &server,
            &api_get(
                "/api/v1/books/7535538904091331608/reviews",
                "book_id=7535538904091331608&group_id=7276663560427471412&group_type=15&para_index=0",
            ),
        )
        .await,
    )
    .await;
    assert_eq!(body, primary);
    assert!(upstream
        .requests()
        .iter()
        .all(|r| r.path != "/reading/ugc/idea/comment_list/v"));
    upstream.shutdown();
}
