mod common;
use common::{build_server, identity_setup_reply, pool_json, MockReply, MockUpstream, TempDir};
use fqapi_core::dispatch::{dispatch, Request};
use fqapi_core::endpoints::Server;
use serde_json::{json, Value};

const FAILED: &str = "https://example.invalid/failed-hevc.mp4";
const AVC: &str = "https://example.invalid/working-avc.mp4";

async fn stream(server: &Server, query: &str) -> Value {
    let response = dispatch(
        server,
        &Request {
            method: "GET".to_string(),
            path: "/api/v1/videos/episode".to_string(),
            query: query.to_string(),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(response.status, 200);
    serde_json::from_slice(&response.into_bytes().await.expect("response body")).unwrap()
}

#[tokio::test]
async fn retry_should_not_reopen_the_same_hevc_when_avc_is_available() {
    let upstream = MockUpstream::start(|req| {
        if let Some(reply) = identity_setup_reply(req) {
            return reply;
        }
        let hevc = json!({"main_url":FAILED,"codec_type":"h265_hvc1","vwidth":1920,"vheight":1080});
        if req.path == "/fallback" {
            if req.query == "codec_type=3" {
                return MockReply::json(json!({"video_info":{"data":{"video_list":[
                    hevc, {"main_url":AVC,"codec_type":"h264","vwidth":1280,"vheight":720}
                ]}}}));
            }
            return MockReply::json(json!({"video_info":{"data":{"video_list":[hevc]}}}));
        }
        MockReply::json(json!({"data":{"video_model":{
            "fallback_api":"https://example.invalid/fallback?codec_type=4&encode_user_tag=old",
            "video_list":[hevc]
        }}}))
    })
    .await;
    let dir = TempDir::new("mixed-codec-retry");
    let server = build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(5)).await;
    let first = stream(&server, "mode=stream").await;
    assert_eq!(first["video_url"], FAILED);
    let retry = stream(&server, "mode=stream&codec_fallback=1").await;
    assert!(upstream
        .requests()
        .iter()
        .any(|req| req.path == "/fallback" && req.query == "codec_type=3"));
    assert!(retry["variants"]
        .as_array()
        .unwrap()
        .iter()
        .any(|v| v["url"] == AVC));
    assert_eq!(retry["video_url"], AVC, "retry returned {retry}");
}

const SPADE: &str = "kbwf80+1N+V9nwHQSp431GWvLeBlqizTYJ0o5FOrHuZhqimysg==";
const KEY: &str = "4990a92de837e29e18031a370ab744e6";
const RETRY: &str = "mode=stream&codec_fallback=1";

fn hevc() -> Value {
    json!({"main_url":FAILED,"codec_type":"h265_hvc1","vwidth":1920,"vheight":1080,"bitrate":9000000})
}

async fn playback(primary: Value, reply: MockReply, delay: bool, query: &str) -> Value {
    let upstream = MockUpstream::start_with_delay(
        move |req| {
            if let Some(reply) = identity_setup_reply(req) {
                return reply;
            }
            if req.path == "/fallback" {
                if req.query == "codec_type=3" {
                    return reply.clone();
                }
                return MockReply::status(503);
            }
            MockReply::json(json!({"data":{"video_model":{
                "fallback_api":"https://example.invalid/fallback?codec_type=4&encode_user_tag=old",
                "video_list":primary
            }}}))
        },
        move |req| {
            (delay && req.path == "/fallback" && req.query == "codec_type=3")
                .then_some(std::time::Duration::from_millis(3100))
        },
    )
    .await;
    let dir = TempDir::new("retry-ladder");
    let server = build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(5)).await;
    let result = stream(&server, query).await;
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|r| r.path == "/fallback" && r.query == "codec_type=3")
            .count(),
        usize::from(query == RETRY)
    );
    result
}

fn ladder(rows: Value) -> MockReply {
    MockReply::json(json!({"video_info":{"data":{"video_list":rows}}}))
}

#[tokio::test]
async fn retry_keeps_the_avc_key_and_tier_despite_hevc_bitrate_and_url_aliases() {
    let rows = json!({
        "a":hevc(),
        "b":{"main_url": AVC, "video_meta":{"codec_type":"AvC1.64002a","vwidth":1920,"vheight":1080},"spade_a":SPADE},
        "c":{"main_url": AVC, "codec_type":"bytevc1","vwidth":3840,"vheight":2160}
    });
    let result = playback(json!([hevc()]), ladder(rows), false, RETRY).await;
    assert_eq!(result["video_url"], AVC);
    assert_eq!(result["key_hex"], KEY);
    let variants = result["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 1, "{result}");
    assert_eq!(variants[0]["url"], AVC);
    assert_eq!(variants[0]["key_hex"], KEY);
    assert_eq!(variants[0]["quality_height"], 1080);
}

#[tokio::test]
async fn retry_ranks_valid_avc_tiers_before_hevc_and_drops_unusable_candidates() {
    let rows = json!([
        hevc(),
        {"main_url":"https://example.invalid/480","codec_type":"h264","vwidth":854,"vheight":480},
        {"main_url":"https://","codec_type":"h264","vwidth":3840,"vheight":2160},
        {"main_url":"https://example.invalid/noheight","codec_type":"avc1","vwidth":4096},
        {"main_url":"https://example.invalid/nokey","codec_type":"h264","spade_a":"invalid","vwidth":3840,"vheight":2160},
        {"main_url":"https://example.invalid/vvc","codec_type":"bytevc2","vwidth":3840,"vheight":2160},
        {"main_url":AVC,"codec_type":"h264","vwidth":1280,"vheight":720}
    ]);
    let result = playback(json!([hevc()]), ladder(rows), false, RETRY).await;
    assert_eq!(result["video_url"], AVC);
    let urls: Vec<_> = result["variants"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["url"].as_str().unwrap())
        .collect();
    assert_eq!(urls, [FAILED, AVC, "https://example.invalid/480"]);
}

#[tokio::test]
async fn no_avc_keeps_the_best_other_stream_and_native_remains_quality_first() {
    let mixed = json!([hevc(),{"main_url":AVC,"codec_type":"h264","vwidth":1280,"vheight":720}]);
    let native = playback(mixed.clone(), MockReply::status(503), false, "mode=stream").await;
    assert_eq!(native["video_url"], FAILED);
    let retry = playback(mixed, MockReply::status(503), false, RETRY).await;
    assert_eq!(retry["video_url"], AVC);
    let other = "https://example.invalid/other.mp4";
    let rows = json!([
        {"main_url":other,"codec_type":"bytevc1","vwidth":1280,"vheight":720},
        {"main_url":"https://example.invalid/360","codec_type":"hevc","vwidth":640,"vheight":360}
    ]);
    let result = playback(json!([hevc()]), ladder(rows), false, RETRY).await;
    assert_eq!(result["video_url"], other);
}

#[tokio::test]
async fn timeout_empty_or_failed_retry_preserves_a_usable_primary() {
    for (reply, delay) in [
        (MockReply::status(503), false),
        (ladder(json!([])), false),
        (ladder(json!([{"main_url":AVC,"codec_type":"h264"}])), true),
    ] {
        let result = playback(json!([hevc()]), reply, delay, RETRY).await;
        assert_eq!(result["video_url"], FAILED);
    }
}

#[tokio::test]
async fn already_generic_vod_door_also_prefers_avc_without_duplicate_fetch() {
    for primary in [
        hevc(),
        json!({"codec_type":"bytevc2","main_url":"https://example.invalid/unsupported"}),
    ] {
        let upstream = MockUpstream::start(move |req| {
            if let Some(reply) = identity_setup_reply(req) {
                return reply;
            }
            if req.path == "/fallback" {
                let avc = json!({
                    "main_url":AVC, "codec_type":"avc1", "vwidth":1280,
                    "vheight":720, "spade_a":SPADE
                });
                return ladder(json!([hevc(), avc]));
            }
            MockReply::json(json!({"data":{"video_model":{
                "fallback_api":"https://example.invalid/fallback?codec_type=3",
                "video_list":[primary]
            }}}))
        })
        .await;
        let dir = TempDir::new("generic-door");
        let server =
            build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(5)).await;
        let result = stream(&server, RETRY).await;
        assert_eq!(result["video_url"], AVC);
        assert_eq!(result["key_hex"], KEY);
        assert_eq!(
            upstream
                .requests()
                .iter()
                .filter(|req| req.path == "/fallback")
                .count(),
            1
        );
    }
}

#[tokio::test]
async fn failed_generic_request_is_not_repeated_for_the_quality_panel() {
    let upstream = MockUpstream::start(|req| {
        if let Some(reply) = identity_setup_reply(req) {
            return reply;
        }
        if req.path == "/fallback" {
            return MockReply::status(503);
        }
        MockReply::json(json!({"data":{"video_model":{
            "fallback_api":"https://example.invalid/fallback?codec_type=3",
            "video_list":[hevc()]
        }}}))
    })
    .await;
    let dir = TempDir::new("generic-failure");
    let server = build_server(&dir, Some(upstream.origin.clone()), &[], &[], &pool_json(5)).await;
    let result = stream(&server, RETRY).await;
    assert_eq!(result["video_url"], FAILED);
    assert_eq!(
        upstream
            .requests()
            .iter()
            .filter(|req| req.path == "/fallback")
            .count(),
        1
    );
}

#[tokio::test]
async fn retry_keeps_generic_alternatives_when_local_avc_wins() {
    let other = "https://example.invalid/other.mp4";
    let primary = json!([{"main_url":AVC,"codec_type":"avc1","vwidth":1920,"vheight":1080}]);
    let rows = json!([
        {"main_url":AVC,"codec_type":"hevc","vwidth":3840,"vheight":2160,"spade_a":SPADE},
        {"main_url":other,"codec_type":"hevc","vwidth":1280,"vheight":720,"spade_a":SPADE},
        {"main_url":other,"codec_type":"hevc","vwidth":640,"vheight":360},
        {"main_url":"https://example.invalid/vvc","codec_type":"bytevc2","vwidth":854,"vheight":480}
    ]);
    let result = playback(primary, ladder(rows), false, RETRY).await;
    assert_eq!(result["video_url"], AVC);
    assert_eq!(result["key_hex"], "");
    let variants = result["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 2, "{result}");
    assert_eq!(variants[0]["url"], AVC);
    assert_eq!(variants[0]["key_hex"], "");
    assert_eq!(variants[0]["name"], "1080P");
    assert_eq!(variants[1]["url"], other);
    assert_eq!(variants[1]["key_hex"], KEY);
    assert_eq!(variants[1]["name"], "720P");
}

#[tokio::test]
async fn retry_preserves_both_streams_at_the_same_resolution() {
    let primary =
        json!([{"main_url":AVC,"codec_type":"h264","vwidth":1920,"vheight":1080,"spade_a":SPADE}]);
    let result = playback(primary, ladder(json!({"a":hevc()})), false, RETRY).await;
    assert_eq!(result["video_url"], AVC);
    assert_eq!(result["key_hex"], KEY);
    let variants = result["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 2, "{result}");
    assert_eq!(variants[0]["url"], AVC);
    assert_eq!(variants[0]["name"], "1080P");
    assert_eq!(variants[0]["key_hex"], KEY);
    assert_eq!(variants[1]["url"], FAILED);
    assert_eq!(variants[1]["key_hex"], "");
    assert_eq!(variants[1]["quality_height"], 1080);
    assert_ne!(variants[1]["name"], variants[0]["name"]);
}

#[tokio::test]
async fn retry_keeps_a_generic_stream_without_claiming_an_unknown_resolution() {
    let primary = json!([{"main_url":AVC,"codec_type":"h264","vwidth":1920,"vheight":1080}]);
    let rows = json!([{"main_url":FAILED,"codec_type":"hevc","spade_a":SPADE}]);
    let result = playback(primary, ladder(rows), false, RETRY).await;
    assert_eq!(result["video_url"], AVC);
    let alt = &result["variants"][1];
    assert_eq!(alt["url"], FAILED, "{result}");
    assert_eq!(alt["key_hex"], KEY);
    assert_eq!(alt["quality_height"], 0);
    assert!(!alt["name"].as_str().unwrap().is_empty());
}

#[tokio::test]
async fn retry_retains_untried_generic_urls_after_the_only_avc_failed() {
    let primary = json!([{"main_url":AVC,"codec_type":"h264","vwidth":1920,"vheight":1080}]);
    let rows = json!([
        {"main_url":FAILED,"codec_type":"hevc","vwidth":1280,"vheight":720},
        {"main_url":"https://example.invalid/second.mp4","codec_type":"hevc","vwidth":1280,"vheight":720,"spade_a":SPADE}
    ]);
    let first = playback(primary.clone(), ladder(rows.clone()), false, "mode=stream").await;
    assert_eq!(first["video_url"], AVC);
    let retry = playback(primary, ladder(rows), false, RETRY).await;
    assert_eq!(retry["video_url"], AVC);
    let variants = retry["variants"].as_array().unwrap();
    assert_eq!(variants.len(), 3, "{retry}");
    assert_eq!(variants[1]["url"], FAILED);
    assert_eq!(variants[2]["url"], "https://example.invalid/second.mp4");
    assert_eq!(variants[2]["key_hex"], KEY);
    assert_ne!(variants[1]["name"], variants[2]["name"]);
}
