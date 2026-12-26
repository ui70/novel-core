//! 第一批补齐接口契约：`multi_video_detail`、`read_progress/recommend`、
//! `reader/strategy`、`reader/bookmark/list`、`commentapi/user_config`
//! get/set。
//!
//! 覆盖请求形状（域名/路径/参数袋/body）、批量切片与合并、错误透出、
//! 缺参 400，以及 `user_config/set` 的 POST body 合并。

mod common;

use common::{build_server, pool_json, query_map, MockReply, MockUpstream, Recorded, TempDir};
use fqapi_core::dispatch::{dispatch, Request};
use fqapi_core::endpoints::{Params, Server};
use fqapi_core::error::ApiError;
use serde_json::{json, Value};
use std::sync::Arc;

async fn server(dir: &TempDir, origin: &str) -> Arc<Server> {
    build_server(dir, Some(origin.to_string()), &[], &[], &pool_json(1)).await
}

async fn call(server: &Server, api: &str, query: &[(&str, &str)]) -> Value {
    let handler = server.handler(api).unwrap_or_else(|| panic!("no {api}"));
    let params = Params::from_pairs(
        query
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    );
    handler(&server.ctx, &params).await.expect("handler ok")
}

fn series_ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("76897597310107{:06}", i)).collect()
}

// -------------------------------------------------------------------------
// multi_video_detail
// -------------------------------------------------------------------------

#[tokio::test]
async fn series_batch_keeps_single_batch_metadata_and_normalizes_non_object_data() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path != "/novel/player/multi_video_detail/v1/" {
            return MockReply::json(json!({"code": 0, "data": {}}));
        }
        let body: Value = serde_json::from_slice(&r.body).expect("json body");
        MockReply::json(match body["series_id"].as_str().unwrap() {
            "1,2,3,4,5" => json!({
                "code": 0, "message": "ok", "data": {"1": {"video_data": {"title": "短剧"}}}
            }),
            "6" => json!({"code": 0, "message": "missing"}),
            "7" => json!({"code": 0, "message": "array", "data": []}),
            ids => panic!("unexpected series ids: {ids}"),
        })
    })
    .await;
    let dir = TempDir::new("series-single-batch");
    let srv = server(&dir, &upstream.origin).await;
    let body = call(&srv, "series_batch", &[("ids", "1,2,3,4,5")]).await;
    assert_eq!(
        body,
        json!({"code": 0, "message": "ok", "data": {"1": {"video_data": {"title": "短剧"}}}})
    );
    for (id, message) in [("6", "missing"), ("7", "array")] {
        let body = call(&srv, "series_batch", &[("ids", id)]).await;
        assert_eq!(body, json!({"code": 0, "message": message, "data": {}}));
    }
    upstream.shutdown();
}

#[tokio::test]
async fn series_batch_posts_batches_and_merges_video_data() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path != "/novel/player/multi_video_detail/v1/" {
            return MockReply::json(json!({"code": 0, "data": {}}));
        }
        let body: Value = serde_json::from_slice(&r.body).expect("json body");
        let ids: Vec<&str> = body["series_id"].as_str().unwrap().split(',').collect();
        let batch_len = ids.len();
        let mut data = serde_json::Map::new();
        for id in ids {
            data.insert(id.to_string(), json!({"video_data": {"series_id": id}}));
        }
        if batch_len == 5 {
            data.insert(
                "76897597310107000001".into(),
                json!({"video_data": {"title": "更新"}}),
            );
        }
        MockReply::json(json!({"code": 0, "data": data, "batch_len": batch_len}))
    })
    .await;

    let dir = TempDir::new("series-batch");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(
        &srv,
        "series_batch",
        &[("series_ids", &series_ids(25).join(","))],
    )
    .await;
    assert_eq!(body["code"], 0);
    assert_eq!(body["batch_len"], 5, "保留最后一批的元数据");
    let data = body["data"].as_object().expect("data map");
    assert_eq!(data.len(), 25, "各片 data 需要合并成一个 map");
    assert_eq!(
        data["76897597310107000001"],
        json!({"video_data": {"title": "更新"}})
    );
    assert_eq!(
        data["76897597310107000000"]["video_data"]["series_id"],
        "76897597310107000000"
    );

    let requests: Vec<Recorded> = upstream
        .requests()
        .into_iter()
        .filter(|r| r.path == "/novel/player/multi_video_detail/v1/")
        .collect();
    assert_eq!(requests.len(), 2, "25 个 id 按 20 一批切片");
    assert_eq!(requests[0].method, "POST");
    // 抓包里的 7.0.9.32 参数袋与灰度标识
    for request in &requests {
        let q = query_map(&request.query);
        assert_eq!(q.get("klink_egdi").map(|v| v.len()), Some(56));
        assert_eq!(q.get("version_name").map(String::as_str), Some("7.2.4.32"));
        assert!(!q["iid"].starts_with('{'), "iid 未替换");
        assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
        assert!(
            !request.query.contains("%7Bcdid%7D"),
            "cdid 占位符未被还原: {}",
            request.query
        );
    }
    let first: Value = serde_json::from_slice(&requests[0].body).expect("body");
    assert_eq!(first["biz_param"]["source"], 7);
    assert_eq!(first["biz_param"]["detail_page_version"], 0);
    assert_eq!(first["biz_param"]["screen_width_px"], "1221");
    assert_eq!(
        first["biz_param"]["image_shrink_datas_str"],
        "W3siaW1hZ2VfdHlwZSI6MywiaW1hZ2Vfd2lkdGgiOjEyMjEsInNocmlua190eXBlIjozfSx7ImltYWdlX3R5cGUiOjQsImltYWdlX3dpZHRoIjoxMDgsInNocmlua190eXBlIjo0fV0="
    );
    assert_eq!(first["series_id"].as_str().unwrap().split(',').count(), 20);
    assert_eq!(body["data"].as_object().unwrap().len(), 25);

    upstream.shutdown();
}

#[tokio::test]
async fn series_batch_passes_upstream_errors_and_rejects_bad_ids() {
    let upstream = MockUpstream::start(|_: &Recorded| {
        MockReply::json(json!({"code": 7, "message": "busy", "data": null}))
    })
    .await;
    let dir = TempDir::new("series-batch-err");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(&srv, "series_batch", &[("ids", "7689759731010767896")]).await;
    assert_eq!(body["code"], 7);
    assert_eq!(body["message"], "busy");
    assert_eq!(body.get("data"), Some(&Value::Null));

    let handler = srv.handler("series_batch").unwrap();
    let bad = Params::from_pairs(vec![("series_ids".to_string(), "a,b".to_string())]);
    match handler(&srv.ctx, &bad).await {
        Err(ApiError::BadRequest(_)) => {}
        other => panic!("expected BadRequest, got {other:?}"),
    }
    let empty = Params::from_pairs(vec![("series_ids".to_string(), " , ".to_string())]);
    assert!(matches!(
        handler(&srv.ctx, &empty).await,
        Err(ApiError::BadRequest(_))
    ));

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// read_progress/recommend
// -------------------------------------------------------------------------

#[tokio::test]
async fn progress_recommend_fills_the_launch_timestamp() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path == "/reading/bookapi/read_progress/recommend/" {
            MockReply::json(json!({"code": 0, "data": {"book_id": "1"}}))
        } else {
            MockReply::json(json!({"code": 0, "data": {}}))
        }
    })
    .await;
    let dir = TempDir::new("progress-recommend");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(&srv, "progress_recommend", &[]).await;
    assert_eq!(body["code"], 0);
    assert_eq!(body["data"]["book_id"], "1");

    let request = upstream
        .requests()
        .into_iter()
        .find(|r| r.path == "/reading/bookapi/read_progress/recommend/")
        .expect("recommend request");
    let q = query_map(&request.query);
    assert_eq!(q.get("landing_tab_type").map(String::as_str), Some("16"));
    assert_eq!(q.get("client_ab_group").map(String::as_str), Some("1"));
    let launched = q.get("latest_launch_time").expect("latest_launch_time");
    assert!(
        launched.parse::<u64>().is_ok(),
        "launch time not a number: {launched}"
    );
    assert_eq!(q.get("klink_egdi").map(|v| v.len()), Some(56));
    assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
    assert!(
        !request.query.contains("%7Bcdid%7D"),
        "cdid 占位符未被还原: {}",
        request.query
    );

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// reader/strategy + bookmark/list
// -------------------------------------------------------------------------

#[tokio::test]
async fn reader_strategy_and_bookmarks_use_the_reading_bag() {
    let upstream = MockUpstream::start(|r: &Recorded| match r.path.as_str() {
        "/reading/reader/strategy/v" => MockReply::json(json!({"code": 0, "message": "SUCCESS",
                "data": {"book_end_strategy": {"enable_recommend": true}}})),
        "/reading/reader/bookmark/list/" => MockReply::json(json!({"code": 0,
            "data": {"bookmark_data": [], "has_more": false, "next_id": 0, "next_offset": 0}})),
        _ => MockReply::json(json!({"code": 0, "data": {}})),
    })
    .await;
    let dir = TempDir::new("strategy-bookmarks");
    let srv = server(&dir, &upstream.origin).await;

    let strategy = call(
        &srv,
        "reader_strategy",
        &[("book_id", "7535538904091331608")],
    )
    .await;
    assert_eq!(
        strategy["data"]["book_end_strategy"]["enable_recommend"],
        true
    );

    let marks = call(
        &srv,
        "bookmark_list",
        &[
            ("book_id", "7535538904091331608"),
            ("limit", "0"),
            ("offset", "0"),
            ("next_id", "0"),
        ],
    )
    .await;
    assert_eq!(marks["data"]["has_more"], false);

    let requests: Vec<Recorded> = upstream
        .requests()
        .into_iter()
        .filter(|r| {
            r.path == "/reading/reader/strategy/v" || r.path == "/reading/reader/bookmark/list/"
        })
        .collect();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let q = query_map(&request.query);
        assert_eq!(
            q.get("book_id").map(String::as_str),
            Some("7535538904091331608")
        );
        assert_eq!(q.get("klink_egdi").map(|v| v.len()), Some(56));
        assert_eq!(q.get("version_name").map(String::as_str), Some("7.2.4.32"));
        assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
        assert!(
            !request.query.contains("%7Bcdid%7D"),
            "cdid 占位符未被还原: {}",
            request.query
        );
    }
    let bookmark = requests
        .iter()
        .find(|r| r.path == "/reading/reader/bookmark/list/")
        .expect("bookmark request");
    let q = query_map(&bookmark.query);
    assert_eq!(q.get("limit").map(String::as_str), Some("0"));
    assert_eq!(q.get("next_id").map(String::as_str), Some("0"));

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// commentapi/user_config
// -------------------------------------------------------------------------

#[tokio::test]
async fn user_config_get_posts_book_and_source() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path == "/novel/commentapi/user_config/get/v1/" {
            MockReply::json(json!({"code": 0, "data": {"show": true}}))
        } else {
            MockReply::json(json!({"code": 0, "data": {}}))
        }
    })
    .await;
    let dir = TempDir::new("user-config-get");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(
        &srv,
        "user_config_get",
        &[
            ("book_id", "7535538904091331608"),
            ("comment_source", "1501"),
        ],
    )
    .await;
    assert_eq!(body["data"]["show"], true);

    let request = upstream
        .requests()
        .into_iter()
        .find(|r| r.path == "/novel/commentapi/user_config/get/v1/")
        .expect("user config request");
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    let q = query_map(&request.query);
    assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
    assert!(
        !request.query.contains("%7Bcdid%7D"),
        "cdid 占位符未被还原: {}",
        request.query
    );
    let sent: Value = serde_json::from_slice(&request.body).expect("json body");
    assert_eq!(sent["book_id"], "7535538904091331608");
    assert_eq!(sent["comment_source"], 1501);

    upstream.shutdown();
}

#[tokio::test]
async fn user_config_set_merges_the_json_body() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path == "/novel/commentapi/user_config/set/v1/" {
            MockReply::json(json!({"code": 0, "message": "请求成功"}))
        } else {
            MockReply::json(json!({"code": 0, "data": {}}))
        }
    })
    .await;
    let dir = TempDir::new("user-config-set");
    let srv = server(&dir, &upstream.origin).await;

    let body = serde_json::to_vec(&json!({
        "commit_source": 4,
        "config": {"4": 1, "1": 1, "2": 1, "3": 1},
    }))
    .unwrap();
    let response = dispatch(
        &srv,
        &Request {
            method: "POST".to_string(),
            path: "/api/v1/comments/config/set".to_string(),
            query: String::new(),
            body,
            headers: Vec::new(),
        },
    )
    .await;
    assert_eq!(response.status, 200);
    let payload: Value =
        serde_json::from_slice(&response.into_bytes().await.expect("body")).expect("json");
    assert_eq!(payload["code"], 0);

    let request = upstream
        .requests()
        .into_iter()
        .find(|r| r.path == "/novel/commentapi/user_config/set/v1/")
        .expect("user config set request");
    assert_eq!(
        request.header("content-type"),
        Some("application/json; charset=utf-8")
    );
    let q = query_map(&request.query);
    assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
    assert!(
        !request.query.contains("%7Bcdid%7D"),
        "cdid 占位符未被还原: {}",
        request.query
    );
    let sent: Value = serde_json::from_slice(&request.body).expect("json body");
    assert_eq!(sent["commit_source"], 4);
    assert_eq!(sent["config"]["4"], 1);
    assert_eq!(sent["config"]["1"], 1);

    // GET 走 router 的读路由，不要求 body。
    let response = dispatch(
        &srv,
        &Request {
            method: "GET".to_string(),
            path: "/api/v1/comments/config".to_string(),
            query: "book_id=7535538904091331608".to_string(),
            body: Vec::new(),
            headers: Vec::new(),
        },
    )
    .await;
    assert_eq!(response.status, 200);

    upstream.shutdown();
}

#[tokio::test]
async fn related_substitutes_cdid_placeholder() {
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path == "/reading/reader/book/recommend_data_plan/v" {
            MockReply::json(json!({"code": 0, "data": []}))
        } else {
            MockReply::json(json!({"code": 0, "data": {}}))
        }
    })
    .await;
    let dir = TempDir::new("related-cdid");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(&srv, "related", &[("book_id", "7535538904091331608")]).await;
    assert_eq!(body["code"], 0);

    let request = upstream
        .requests()
        .into_iter()
        .find(|r| r.path == "/reading/reader/book/recommend_data_plan/v")
        .expect("related request");
    let q = query_map(&request.query);
    assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
    assert!(
        !request.query.contains("%7Bcdid%7D"),
        "cdid 占位符未被还原: {}",
        request.query
    );

    upstream.shutdown();
}
