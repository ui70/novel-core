//! 批量列表端点契约：`bookapi/multi-detail`、`directory/all_infos`、
//! `bookapi/book_extra`、`bookapi/book_update/query`。
//!
//! 这几个端点是官方 7.0.9.32 抓包（`接口更新.har`）里书架/历史列表页的
//! 主力，取代了「逐本打 detail」「逐本打目录」的 N+1 写法。测试覆盖：
//!
//! * 请求形状（域名、路径、`book_id` 逗号拼串、7.2.4.32 参数袋、`klink_egdi`）；
//! * 超过单批上限时自动切片，并把各片 `data` 数组合并；
//! * 上游非 0 code 原样透出，不吞掉错误；
//! * 缺参 / 非法 id 直接 400，不打上游。

mod common;

use common::{build_server, pool_json, query_map, MockReply, MockUpstream, Recorded, TempDir};
use fqapi_core::endpoints::{Params, Server};
use serde_json::{json, Value};
use std::sync::Arc;

async fn server(dir: &TempDir, origin: &str) -> Arc<Server> {
    build_server(dir, Some(origin.to_string()), &[], &[], &pool_json(1)).await
}

/// 调用一个注册好的 handler，等价于 REST 层派发一次。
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

fn ids(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("75355389040913{:05}", i)).collect()
}

// -------------------------------------------------------------------------
// multi-detail
// -------------------------------------------------------------------------

#[tokio::test]
async fn multi_detail_signs_the_list_query_and_merges_oversized_batches() {
    // 150 本：核心应当切成 100 + 50 两次上游请求。
    let upstream = MockUpstream::start(|r: &Recorded| {
        // 设备注册/身份初始化也会落到这个 mock 上：给个空壳，别让它 500。
        if r.path != "/reading/bookapi/multi-detail/v" {
            return MockReply::json(json!({"code": 0, "data": {}}));
        }
        let q = query_map(&r.query);
        let batch: Vec<Value> = q["book_id"]
            .split(',')
            .map(|id| json!({"book_id": id, "book_name": format!("书名{id}")}))
            .collect();
        MockReply::json(json!({"code": 0, "message": "SUCCESS", "data": batch}))
    })
    .await;

    let dir = TempDir::new("multi-detail");
    let srv = server(&dir, &upstream.origin).await;
    let list = ids(150).join(",");

    let body = call(&srv, "book_multi_detail", &[("book_ids", &list)]).await;

    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 150, "各片 data 需要合并成一个数组");

    // 设备注册/身份初始化也会落到同一个 mock 上，只挑本次端点的请求。
    let requests: Vec<Recorded> = upstream
        .requests()
        .into_iter()
        .filter(|r| r.path == "/reading/bookapi/multi-detail/v")
        .collect();
    assert_eq!(requests.len(), 2, "150 本超过单批 100 本的上限");
    for request in &requests {
        assert_eq!(request.path, "/reading/bookapi/multi-detail/v");
        let q = query_map(&request.query);
        // 7.0.9.32 抓包里的业务参数
        assert_eq!(q.get("book_type").map(String::as_str), Some("0"));
        assert_eq!(q.get("use_shelf_book_type").map(String::as_str), Some("0"));
        assert_eq!(q.get("from").map(String::as_str), Some("2"));
        assert_eq!(
            q.get("get_related_audio_infos").map(String::as_str),
            Some("1")
        );
        assert_eq!(q.get("need_special_url").map(String::as_str), Some("false"));
        // 灰度分流标识：抓包里每个列表请求都会带，缺了部分书返回空壳
        assert_eq!(
            q.get("klink_egdi").map(|v| v.len()),
            Some(56),
            "klink_egdi 缺失或长度不对"
        );
        // 参数袋仍是 7.2.4.32，不因为抓包版本回退
        assert_eq!(q.get("version_name").map(String::as_str), Some("7.2.4.32"));
        assert_eq!(q.get("version_code").map(String::as_str), Some("72432"));
        // 占位符必须换成真设备身份，不能把 {install_id} / {cdid} 原样发出去
        assert!(!q["iid"].starts_with('{'), "iid 未替换: {}", q["iid"]);
        assert!(!q["device_id"].starts_with('{'), "device_id 未替换");
        assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
        assert!(
            !request.query.contains("%7Bcdid%7D"),
            "cdid 占位符未被还原: {}",
            request.query
        );
    }
    assert_eq!(
        query_map(&requests[0].query)["book_id"].split(',').count(),
        100
    );
    assert_eq!(
        query_map(&requests[1].query)["book_id"].split(',').count(),
        50
    );

    upstream.shutdown();
}

#[tokio::test]
async fn multi_detail_surfaces_upstream_error_codes() {
    let upstream = MockUpstream::start(|_: &Recorded| {
        MockReply::json(json!({"code": 1001, "message": "upstream says no", "data": null}))
    })
    .await;
    let dir = TempDir::new("multi-detail-error");
    let srv = server(&dir, &upstream.origin).await;

    let body = call(&srv, "book_multi_detail", &[("book_ids", "1,2")]).await;
    assert_eq!(body["code"], 1001, "壳侧靠这个 code 统一报错");

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// directory/all_infos
// -------------------------------------------------------------------------

#[tokio::test]
async fn all_infos_batches_by_fifty_and_keeps_chapter_fields() {
    // 60 章 -> 50 + 10 两批。
    let upstream = MockUpstream::start(|r: &Recorded| {
        if r.path != "/reading/bookapi/directory/all_infos/v" {
            return MockReply::json(json!({"code": 0, "data": {}}));
        }
        let q = query_map(&r.query);
        let batch: Vec<Value> = q["item_ids"]
            .split(',')
            .map(|id| {
                json!({
                    "item_id": id,
                    "book_id": "7535538904091331608",
                    "title": "第1章",
                    "order": "1",
                    "chapter_word_number": 2181,
                    "volume_name": "作品正文卷",
                    "tts_info": {"tone": [{"id": 4, "title": "成熟大叔音", "duration": 472224}]},
                })
            })
            .collect();
        MockReply::json(json!({"code": 0, "message": "SUCCESS", "data": batch}))
    })
    .await;

    let dir = TempDir::new("all-infos");
    let srv = server(&dir, &upstream.origin).await;
    let list = ids(60).join(",");

    let body = call(&srv, "directory_all_infos", &[("item_ids", &list)]).await;
    let data = body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 60);
    assert_eq!(data[0]["volume_name"], "作品正文卷");
    assert_eq!(data[0]["tts_info"]["tone"][0]["duration"], 472224);

    let requests: Vec<Recorded> = upstream
        .requests()
        .into_iter()
        .filter(|r| r.path == "/reading/bookapi/directory/all_infos/v")
        .collect();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        let q = query_map(&request.query);
        assert_eq!(q.get("cdid").map(String::as_str), Some("cdid-0"));
        assert!(
            !request.query.contains("%7Bcdid%7D"),
            "cdid 占位符未被还原: {}",
            request.query
        );
    }
    assert_eq!(
        query_map(&requests[0].query)["item_ids"].split(',').count(),
        50
    );
    assert_eq!(
        query_map(&requests[1].query)["item_ids"].split(',').count(),
        10
    );

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// book_extra / book_update_query
// -------------------------------------------------------------------------

#[tokio::test]
async fn book_extra_and_update_query_hit_their_own_paths() {
    let upstream = MockUpstream::start(|r: &Recorded| match r.path.as_str() {
        "/reading/bookapi/book_extra/v" => MockReply::json(json!({
            "code": 0,
            "data": {"has_read_new_book_task": false, "book_end_show_same_ip": false},
        })),
        "/reading/bookapi/book_update/query/v" => MockReply::json(json!({
            "code": 0,
            "data": {"pre_load_data": {"book_id": ["7617740782291651646"]}},
        })),
        // 设备注册/身份初始化
        _ => MockReply::json(json!({"code": 0, "data": {}})),
    })
    .await;

    let dir = TempDir::new("extra-updates");
    let srv = server(&dir, &upstream.origin).await;

    let extra = call(&srv, "book_extra", &[("book_id", "7535538904091331608")]).await;
    assert_eq!(extra["data"]["book_end_show_same_ip"], false);

    let updates = call(&srv, "book_update_query", &[]).await;
    assert_eq!(
        updates["data"]["pre_load_data"]["book_id"][0],
        "7617740782291651646"
    );

    let requests: Vec<Recorded> = upstream
        .requests()
        .into_iter()
        .filter(|r| r.path.starts_with("/reading/bookapi/"))
        .collect();
    assert_eq!(requests.len(), 2);
    let extra_q = query_map(&requests[0].query);
    assert_eq!(extra_q["book_id"], "7535538904091331608");
    assert_eq!(extra_q["version_code"], "72432");
    assert!(extra_q.contains_key("klink_egdi"));
    // book_update/query 没有业务参数，只带参数袋与 klink_egdi
    let update_q = query_map(&requests[1].query);
    assert!(!update_q.contains_key("book_id"));
    assert!(update_q.contains_key("klink_egdi"));

    upstream.shutdown();
}

// -------------------------------------------------------------------------
// 入参校验：缺参 / 非法 id 不打上游
// -------------------------------------------------------------------------

#[tokio::test]
async fn invalid_id_lists_are_rejected_before_any_upstream_call() {
    let upstream =
        MockUpstream::start(|_: &Recorded| MockReply::json(json!({"code": 0, "data": []}))).await;
    let dir = TempDir::new("id-validation");
    let srv = server(&dir, &upstream.origin).await;

    for (api, query) in [
        ("book_multi_detail", vec![]),
        ("book_multi_detail", vec![("book_ids", "")]),
        ("book_multi_detail", vec![("book_ids", "12,abc")]),
        ("directory_all_infos", vec![]),
        ("directory_all_infos", vec![("item_ids", "1,,2x")]),
    ] {
        let handler = srv.handler(api).expect(api);
        let params = Params::from_pairs(
            query
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        );
        assert!(
            handler(&srv.ctx, &params).await.is_err(),
            "{api} {query:?} 应当是 400"
        );
    }
    assert!(
        upstream
            .requests()
            .iter()
            .all(|r| !r.path.starts_with("/reading/bookapi/multi-detail")
                && !r.path.starts_with("/reading/bookapi/directory/all_infos")),
        "非法入参不能打到上游"
    );

    upstream.shutdown();
}

#[tokio::test]
async fn comic_metadata_uses_signed_detail_and_ordered_comic_directory() {
    const DETAIL: &str = "/reading/bookapi/comic_tab/comic_detail/v";
    const DIRECTORY: &str = "/reading/bookapi/directory/all_items/v";
    let upstream = MockUpstream::start(|r: &Recorded| {
        let data = match r.path.as_str() {
            DETAIL => json!({"comic_data":{"book_id":"42","book_name":"Fixture"},"rec_data":{}}),
            DIRECTORY => json!({"item_list":null,"item_data_list":[
                {"item_id":"52","title":"Start"},{"item_id":"51","title":"Next"}
            ]}),
            _ => json!({}),
        };
        MockReply::json(json!({"code":0,"data":data}))
    })
    .await;
    let dir = TempDir::new("comic-metadata");
    let srv = server(&dir, &upstream.origin).await;
    let query = [("book_id", "42"), ("api_type", "manga")];
    let detail = call(&srv, "book_detail_legacy", &query).await;
    assert_eq!(detail["data"]["comic_data"]["book_id"], "42");
    let catalogue = call(&srv, "directory", &query).await;
    assert_eq!(catalogue["data"]["item_data_list"][1]["item_id"], "51");
    let requests: Vec<_> = upstream
        .requests()
        .into_iter()
        .filter(|r| matches!(r.path.as_str(), DETAIL | DIRECTORY))
        .collect();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let q = query_map(&request.query);
        assert_eq!(q["book_id"], "42");
        assert_eq!(q["cdid"], "cdid-0");
        assert!(!q.contains_key("api_type"));
        if request.path == DETAIL {
            assert_eq!(q["lite"], "false");
        } else {
            assert_eq!(q["book_type"], "1");
            assert_eq!(q["need_version"], "false");
            for name in ["book_info_md5", "catalog_data_md5", "item_data_list_md5"] {
                assert_eq!(q[name], "");
            }
            assert_eq!(q["ug_lock_mode"], "0");
            assert_eq!(q["unlock_mode"], "0");
        }
    }
}
