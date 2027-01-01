//! Comments endpoints: book reviews, idea lists, replies, playlet comments/danmaku/digg,
//! legacy book comments, and chapter summary.

use futures::future::BoxFuture;
use serde_json::{json, Value};

use crate::endpoints::base::{
    reading724_large_screen_params, reading724_params, reading724_with, set_param, Upstream,
    UpstreamMode, UpstreamRequestSpec, CONTENT_TYPE_JSON, HOST_FQNOVEL, HOST_FQNOVELA,
    HOST_FQNOVELC,
};
use crate::endpoints::book::{reading_list_headers, KLINK_EGDI};
use crate::endpoints::util::{clean_item_ids, default_val, int_default};
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};

const BOOK_REVIEWS_PATH: &str = "/novel/commentapi/comment/list/";
const IDEA_LIST_PATH: &str = "/novel/commentapi/idea/list/";
const COMMENT_REPLIES_PATH: &str = "/novel/commentapi/reply/list/";
const CHAPTER_SUMMARY_PATH: &str = "/reading/reader/item_summary/mget/v";
const COMMENT_ADD_PATH: &str = "/novel/commentapi/comment/add/v1/";
const COMMENT_REPLY_ADD_PATH: &str = "/novel/commentapi/reply/add/v1/";
const COMMENT_DIGG_PATH: &str = "/reading/ugc/novel_comment/digg/v";
const USER_CONFIG_GET_PATH: &str = "/novel/commentapi/user_config/get/v1/";
const USER_CONFIG_SET_PATH: &str = "/novel/commentapi/user_config/set/v1/";
const BOOK_COMMENTS_LEGACY_HOST: &str = "https://api3-normal-sinfonlineb.fqnovel.com";
const BOOK_COMMENTS_LEGACY_PATH: &str = "/reading/ugc/novel_comment/book/v/";
/// Legacy paragraph-comment reader: when the primary list endpoint answers a
/// business error for a paragraph request, the reading client still serves
/// the comment list from this older GET door.
const PARAGRAPH_COMMENTS_LEGACY_PATH: &str = "/reading/ugc/idea/comment_list/v";
const PARAGRAPH_COMMENTS_KLINK_EGDI: &str =
    "AALICSHyibT6nso6vVhSmUYe_M0JfTI3jPPJpWMYHGCMGTCBcTviDZNx";
/// `group_type` the shell sends for paragraph comments (`1` is book reviews).
const PARAGRAPH_GROUP_TYPE: i64 = 15;

/// Go's `url.PathEscape`.
fn go_path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'~'
            | 0x24
            | 0x26
            | 0x2B
            | 0x3A
            | 0x3D
            | 0x40 => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn split_csv(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn set_if_nonempty(obj: &mut Value, key: &str, value: &str) {
    if !value.is_empty() {
        obj[key] = json!(value);
    }
}

fn handle_book_reviews<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        let group_id = default_val(&params.get_str("group_id"), &book_id);
        if group_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: book_id 或 group_id 至少需要一个".to_string(),
            ));
        }
        let cursor = params.get_str("cursor");
        let insert_ids = split_csv(&params.get_str("insert_comment_ids"));
        let mut business = json!({
            "book_id": book_id,
            "comment_sort_debug": false,
            "end_offset_time": 0,
            "fold_type": int_default(&params.get_str("fold_type"), 1),
            "item_count": int_default(&params.get_str("item_count"), 0),
            "item_version": params.get_str("item_version"),
            "max_item_count": 0,
            "need_danmaku_occlusion_face_data": false,
            "para_index": int_default(&params.get_str("para_index"), 0),
            "playlet_item_duration": 0,
            "read_item_count": 0,
            "req_type": 0,
            "start_offset_time": 0,
            "need_count": cursor.is_empty(),
        });
        if !insert_ids.is_empty() {
            business["insert_comment_ids"] = json!(insert_ids);
        }
        let mut body = json!({
            "business_param": business,
            "comment_source": int_default(&params.get_str("comment_source"), 1),
            "comment_type": int_default(&params.get_str("comment_type"), 2),
            "count": int_default(&params.get_str("count"), 20),
            "group_id": group_id,
            "group_type": int_default(&params.get_str("group_type"), 1),
            "server_channel": int_default(&params.get_str("server_channel"), 7),
            "sort": int_default(&params.get_str("sort"), 1),
        });
        set_if_nonempty(&mut body, "cursor", &cursor);

        let primary = Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{BOOK_REVIEWS_PATH}{}/v1", go_path_escape(&group_id)),
                reading724_params(),
                &body,
            )
            .await;
        if int_default(&params.get_str("group_type"), 1) != PARAGRAPH_GROUP_TYPE {
            return primary;
        }
        match primary {
            Ok(value) if is_success_code(&value) => Ok(value),
            Ok(value) => {
                if let Ok(legacy) =
                    fetch_paragraph_comments_legacy(ctx, params, &book_id, &group_id).await
                {
                    if is_success_code(&legacy) {
                        return Ok(legacy_comments_to_book_reviews(&legacy));
                    }
                }
                Ok(value)
            }
            Err(error) => {
                if let Ok(legacy) =
                    fetch_paragraph_comments_legacy(ctx, params, &book_id, &group_id).await
                {
                    if is_success_code(&legacy) {
                        return Ok(legacy_comments_to_book_reviews(&legacy));
                    }
                }
                Err(error)
            }
        }
    })
}

fn is_success_code(value: &Value) -> bool {
    matches!(
        value.get("code").and_then(Value::as_i64),
        Some(0) | Some(200)
    )
}

fn fetch_paragraph_comments_legacy<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
    book_id: &'a str,
    group_id: &'a str,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let cursor = params.get_str("cursor");
        let offset = if cursor.is_empty() {
            "0".to_string()
        } else {
            cursor
        };
        let count = int_default(&params.get_str("count"), 20).to_string();
        let sort = int_default(&params.get_str("sort"), 1).to_string();
        let para_index = int_default(&params.get_str("para_index"), 0).to_string();
        let item_version = params.get_str("item_version");
        let query = reading724_with(&[
            ("book_id", book_id),
            ("item_id", group_id),
            ("item_version", &item_version),
            ("para_index", &para_index),
            ("offset", &offset),
            ("count", &count),
            ("sort", &sort),
            ("query_type", "0"),
            ("should_not_impr", "false"),
            ("klink_egdi", PARAGRAPH_COMMENTS_KLINK_EGDI),
        ]);
        Upstream::new(ctx.up.clone())
            .device_get(HOST_FQNOVELC, PARAGRAPH_COMMENTS_LEGACY_PATH, query)
            .await
    })
}

/// Re-shapes the legacy `comments[]` payload into the primary endpoint's
/// `common_list_info + data_list[]` envelope so callers keep one parser.
fn legacy_comments_to_book_reviews(legacy: &Value) -> Value {
    let data = &legacy["data"];
    let comments = data
        .get("comments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    // Move completed subtrees into their parents. Interpolating an existing
    // Value into json! serializes the entire subtree again.
    let data_list: Vec<Value> = comments
        .iter()
        .map(|comment| {
            let mut row = json!({ "data_type": 0 });
            row["comment"] = legacy_comment_to_paragraph(comment);
            row
        })
        .collect();
    let cursor = match &data["next_offset"] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => "0".to_string(),
    };
    let mut out = json!({
        "code": 0,
        "data": {
            "common_list_info": {
                "has_more": data.get("has_more").and_then(Value::as_bool).unwrap_or(false),
                "total": data.get("count").unwrap_or(&Value::from(0)),
            },
        }
    });
    out["message"] = legacy
        .get("message")
        .cloned()
        .unwrap_or_else(|| Value::from("success"));
    out["data"]["common_list_info"]["cursor"] = Value::String(cursor);
    out["data"]["data_list"] = Value::Array(data_list);
    out
}

fn legacy_comment_to_paragraph(comment: &Value) -> Value {
    let empty = Value::from("");
    let zero = Value::from(0);
    let user = &comment["user_info"];
    let user_id = user.get("user_id").unwrap_or(&empty);
    let group_id = comment.get("group_id").unwrap_or(&empty);
    // Legacy image entries carry `expand_web_url` / `web_uri` rather than the
    // `web_url` the newer shape uses; normalize so the client's image parser
    // (which reads `web_url`) keeps rendering legacy comment pictures.
    let images: Vec<Value> = comment
        .get("image_data")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let url = item
                        .get("web_url")
                        .or_else(|| item.get("expand_web_url"))
                        .or_else(|| item.get("web_uri"))?;
                    Some(json!({ "web_url": url }))
                })
                .collect()
        })
        .unwrap_or_default();
    let permission = comment
        .get("permission_executed_by")
        .map(|value| {
            let blocked = match value {
                Value::Object(map) => map.values().any(|item| match item {
                    Value::Number(number) => number.as_i64().unwrap_or(0) != 0,
                    Value::Bool(flag) => *flag,
                    Value::String(text) => !text.is_empty() && text != "0",
                    Value::Null => false,
                    _ => true,
                }),
                Value::Bool(flag) => *flag,
                Value::Number(number) => number.as_i64().unwrap_or(0) != 0,
                Value::String(text) => !text.is_empty() && text != "0",
                _ => false,
            };
            u8::from(blocked)
        })
        .unwrap_or(0);
    let mut common = json!({
        "comment_type": comment.get("comment_type").unwrap_or(&zero),
        "content": {
            "text": comment.get("text").unwrap_or(&empty),
            "image_data_list": {},
        },
        "create_timestamp": comment.get("create_timestamp").unwrap_or(&zero),
        "group_id": group_id,
        "service_id": comment.get("service_id").unwrap_or(&empty),
        "status": comment.get("status").unwrap_or(&zero),
        "user_info": {
            "base_info": {
                "user_name": user.get("user_name").unwrap_or(&empty),
                "user_avatar": user.get("user_avatar").unwrap_or(&empty),
                "user_id_str": comment.get("creator_id").unwrap_or(user_id),
                "user_id": user_id,
            },
            "user_tag": {
                "is_author": user
                    .get("is_author")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            },
        },
    });
    common["content"]["image_data_list"]["image_data"] = Value::Array(images);
    if let Some(suffix) = comment.get("date_suffix_text") {
        common["date_suffix_text"] = suffix.clone();
    }
    let author_digg_time = if comment
        .get("has_author_digg")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        1
    } else {
        0
    };
    let mut paragraph = json!({
        "comment_id": comment.get("comment_id").unwrap_or(&empty),
        "stat": {
            "digg_count": comment.get("digg_count").unwrap_or(&zero),
            "read_duration": comment.get("read_duration").unwrap_or(&zero),
            "reply_count": comment.get("reply_count").unwrap_or(&zero),
        },
        "user_action": { "author_digg_time": author_digg_time },
        "permission_executed_by": permission,
        "group_id": group_id,
    });
    paragraph["common"] = common;
    paragraph
}

fn handle_playlet_comments<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let series_id = params.get_str("series_id");
        if series_id.is_empty() {
            return Err(ApiError::BadRequest("缺少series_id参数".to_string()));
        }
        let cursor = params.get_str("cursor");
        let need_count = match params.get_str("need_count").as_str() {
            "true" => true,
            "false" => false,
            _ => cursor.is_empty(),
        };
        let mut business = json!({ "book_id": series_id, "need_count": need_count });
        set_if_nonempty(&mut business, "tag", &params.get_str("tag"));
        let insert_ids = split_csv(&params.get_str("insert_comment_ids"));
        if !insert_ids.is_empty() {
            business["insert_comment_ids"] = json!(insert_ids);
        }
        let mut body = json!({
            "business_param": business,
            "comment_source": 1,
            "comment_type": 2,
            "count": int_default(&params.get_str("count"), 10),
            "group_id": series_id,
            "group_type": 1,
            "server_channel": 34,
            "sort": int_default(&params.get_str("sort"), 1),
        });
        set_if_nonempty(&mut body, "cursor", &cursor);

        Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{BOOK_REVIEWS_PATH}{}/v1/", go_path_escape(&series_id)),
                reading724_params(),
                &body,
            )
            .await
    })
}

fn handle_playlet_comment_digg<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let comment_id = params.get_str("comment_id");
        if comment_id.is_empty() {
            return Err(ApiError::BadRequest("缺少comment_id参数".to_string()));
        }
        let mut body = json!({
            "comment_id": comment_id,
            "digg_type": if params.get_str("liked") != "false" { 1 } else { 3 },
            "target_type": int_default(&params.get_str("target_type"), 1),
        });
        set_if_nonempty(&mut body, "book_id", &params.get_str("book_id"));

        Upstream::new(ctx.up.clone())
            .device_post_json(COMMENT_DIGG_PATH.to_string(), reading724_params(), &body)
            .await
    })
}

fn handle_playlet_comment_reply<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let text = params.get_str("text");
        if text.trim().is_empty() {
            return Err(ApiError::BadRequest("缺少text参数".to_string()));
        }
        let series_id = params.get_str("series_id");
        if series_id.is_empty() {
            return Err(ApiError::BadRequest("缺少series_id参数".to_string()));
        }
        let reply_to_comment_id = params.get_str("reply_to_comment_id");
        if reply_to_comment_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少reply_to_comment_id参数".to_string(),
            ));
        }
        let mut body = json!({
            "business_param": { "book_id": series_id },
            "commit_source": 13,
            "data_type": 2,
            "group_id": series_id,
            "group_type": 1,
            "reply_to_comment_id": reply_to_comment_id,
            "text": text,
        });
        set_if_nonempty(
            &mut body,
            "reply_to_replyid",
            &params.get_str("reply_to_reply_id"),
        );
        set_if_nonempty(
            &mut body,
            "reply_to_userid",
            &params.get_str("reply_to_user_id"),
        );

        Upstream::new(ctx.up.clone())
            .device_post_json(
                COMMENT_REPLY_ADD_PATH.to_string(),
                reading724_params(),
                &body,
            )
            .await
    })
}

fn handle_playlet_comment_add<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let text = params.get_str("text");
        if text.trim().is_empty() {
            return Err(ApiError::BadRequest("缺少text参数".to_string()));
        }
        let series_id = params.get_str("series_id");
        if series_id.is_empty() {
            return Err(ApiError::BadRequest("缺少series_id参数".to_string()));
        }
        let is_danmaku = params.get_str("mode") == "danmaku";
        let vid = params.get_str("vid");
        if is_danmaku && vid.is_empty() {
            return Err(ApiError::BadRequest("缺少vid参数".to_string()));
        }

        let (group_id, group_type, data_type, commit_source) = if is_danmaku {
            (vid.as_str(), 30, 20, 1500)
        } else {
            (
                series_id.as_str(),
                1,
                int_default(&params.get_str("data_type"), 2),
                12,
            )
        };
        let mut business = json!({
            "book_id": series_id,
            "score": int_default(&params.get_str("score"), 0),
        });
        if is_danmaku {
            let offset_ms = int_default(&params.get_str("offset"), 0);
            if offset_ms > 0 {
                business["offset"] = json!(offset_ms);
            }
            business["shark_param"] = json!({ "type": "short_play" });
        }
        let mut body = json!({
            "business_param": business,
            "comment_type": int_default(&params.get_str("comment_type"), 0),
            "commit_source": commit_source,
            "data_type": data_type,
            "group_id": group_id,
            "group_type": group_type,
            "text": text,
        });
        if !is_danmaku {
            set_if_nonempty(&mut body, "vid", &vid);
        }

        Upstream::new(ctx.up.clone())
            .device_post_json(
                COMMENT_ADD_PATH.to_string(),
                reading724_with(&[("aid", "1967")]),
                &body,
            )
            .await
    })
}

fn handle_playlet_hot_comments<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let series_id = params.get_str("series_id");
        if series_id.is_empty() {
            return Err(ApiError::BadRequest("缺少series_id参数".to_string()));
        }
        let vid = params.get_str("vid");
        let group_id = if vid.is_empty() { series_id } else { vid };
        let mut business = json!({ "book_id": group_id, "need_count": true });
        let insert_ids = split_csv(&params.get_str("insert_comment_ids"));
        if !insert_ids.is_empty() {
            business["insert_comment_ids"] = json!(insert_ids);
        }
        let body = json!({
            "business_param": business,
            "comment_source": 4,
            "comment_type": 4,
            "count": 20,
            "group_id": group_id,
            "group_type": 30,
            "server_channel": int_default(&params.get_str("server_channel"), 17),
            "sort": 1,
        });

        Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{BOOK_REVIEWS_PATH}{}/v1/", go_path_escape(&group_id)),
                reading724_params(),
                &body,
            )
            .await
    })
}

fn handle_playlet_danmaku<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let vid = params.get_str("vid");
        if vid.is_empty() {
            return Err(ApiError::BadRequest("缺少vid参数".to_string()));
        }
        let series_id = params.get_str("series_id");
        if series_id.is_empty() {
            return Err(ApiError::BadRequest("缺少series_id参数".to_string()));
        }
        // Playback often starts before the decoder reports its duration.
        // A zero-length window can look like a successful terminal page.
        let seconds = int_default(&params.get_str("playlet_item_duration"), 0);
        let duration_ms = if seconds > 0 {
            seconds.min(86_400) * 1000
        } else {
            3_600_000
        };
        let body = json!({
            "aid": 8662,
            "compliance_status": 0,
            "cursor": params.get_str("cursor"),
            "business_param": {
                "book_id": series_id,
                "playlet_item_duration": duration_ms,
                "start_offset_time": int_default(&params.get_str("start_offset_time"), 0).max(0),
                "need_danmaku_guide_type": [1, 3, 4, 2],
            },
            "comment_source": 601,
            "comment_type": 20,
            "count": 90,
            "group_id": vid,
            "group_type": 30,
            "server_channel": 1000,
            "sort": 1,
        });
        let path = format!("{BOOK_REVIEWS_PATH}{}/v1/", go_path_escape(&vid));
        // This list belongs to the short-video client. Using the ordinary
        // reading transport can yield HTTP 200 with Code=110001 and no data.
        let bytes = serde_json::to_vec(&body).map_err(|e| ApiError::Internal(e.to_string()))?;
        let raw = Upstream::new(ctx.up.clone())
            .v5_playback(&format!("{HOST_FQNOVELA}{path}"), &bytes)
            .await?;
        crate::endpoints::util::raw_json(&raw)
    })
}

fn handle_idea_list<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let item_id = params.get_str("item_id");
        if item_id.is_empty() {
            return Err(ApiError::BadRequest("缺少item_id参数".to_string()));
        }
        let body = json!({
            "comment_source": int_default(&params.get_str("comment_source"), 3),
            "compliance_status": 0,
            "item_id": item_id,
            "item_version": params.get_str("item_version"),
            "server_channel": 7,
        });

        Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{IDEA_LIST_PATH}{}/v1/", go_path_escape(&item_id)),
                reading724_params(),
                &body,
            )
            .await
    })
}

fn handle_book_comments_legacy<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let count = default_val(&params.get_str("count"), "10");
        let offset = default_val(&params.get_str("offset"), "0");
        let query = [
            ("app_name", "novelapp"),
            ("channel", "0"),
            ("book_id", book_id.as_str()),
            ("device_type", "Honor10"),
            ("aid", "1967"),
            ("version_name", "5.1.5.32"),
            ("count", count.as_str()),
            ("os_version", "9.3.5"),
            ("device_platform", "android"),
            ("version_code", "515"),
            ("device_id", "{device_id}"),
            ("offset", offset.as_str()),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();

        Upstream::new(ctx.up.clone())
            .device_get(BOOK_COMMENTS_LEGACY_HOST, BOOK_COMMENTS_LEGACY_PATH, query)
            .await
    })
}

fn handle_playlet_comment_replies<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let comment_id = params.get_str("comment_id");
        let series_id = params.get_str("series_id");
        if comment_id.is_empty() || series_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: comment_id / series_id 均为必填".to_string(),
            ));
        }
        let ref_reply_id = params.get_str("ref_reply_id");
        let mut business = json!({
            "book_id": series_id,
            "need_count": true,
            "real_level": 3,
        });
        let mut insert_ids = split_csv(&params.get_str("insert_reply_ids"));
        let source = if ref_reply_id.is_empty() {
            501
        } else {
            if insert_ids.is_empty() {
                insert_ids.push(ref_reply_id.clone());
            }
            business["ref_reply_id"] = json!(ref_reply_id);
            business["insert_reply_ids"] = json!(insert_ids);
            1002
        };
        let body = json!({
            "business_param": business,
            "comment_id": comment_id,
            "comment_source": source,
            "comment_type": 2,
            "count": int_default(&params.get_str("count"), 5).clamp(1, 50),
            "cursor": params.get_str("cursor"),
            "group_id": series_id,
            "group_type": 1,
            "server_channel": 34,
        });

        Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{COMMENT_REPLIES_PATH}{}/v1/", go_path_escape(&comment_id)),
                reading724_params(),
                &body,
            )
            .await
    })
}

fn handle_comment_replies<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let comment_id = params.get_str("comment_id");
        let group_id = params.get_str("group_id");
        let book_id = params.get_str("book_id");
        if comment_id.is_empty() || group_id.is_empty() || book_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: comment_id / group_id / book_id 均为必填".to_string(),
            ));
        }
        let source = int_default(&params.get_str("comment_source"), 501);
        let mut query = reading724_large_screen_params();
        if source == 503 {
            // Request JPEG/PNG avatars for paragraph replies. HEIC support varies by device.
            set_param(&mut query, "os_api", "28");
            set_param(&mut query, "os_version", "9");
        }
        let cursor = params.get_str("cursor");
        let mut body = json!({
            "business_param": {
                "book_id": book_id,
                "need_count": cursor.is_empty(),
            },
            "comment_id": comment_id,
            "comment_source": source,
            "comment_type": int_default(&params.get_str("comment_type"), 2),
            "count": int_default(&params.get_str("count"), 20).clamp(1, 50),
            "group_id": group_id,
            "group_type": int_default(&params.get_str("group_type"), 1),
        });
        set_if_nonempty(&mut body, "cursor", &cursor);
        if let Ok(channel) = params.get_str("server_channel").trim().parse::<i64>() {
            body["server_channel"] = json!(channel);
        }
        set_if_nonempty(
            &mut body["business_param"],
            "item_id",
            &params.get_str("item_id"),
        );
        set_if_nonempty(
            &mut body["business_param"],
            "item_version",
            &params.get_str("item_version"),
        );
        if let Ok(para_index) = params.get_str("para_index").trim().parse::<i64>() {
            body["business_param"]["para_index"] = json!(para_index);
        }

        Upstream::new(ctx.up.clone())
            .device_post_json(
                format!("{COMMENT_REPLIES_PATH}{}/v1/", go_path_escape(&comment_id)),
                query,
                &body,
            )
            .await
    })
}

fn handle_chapter_summary<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let item_ids = params.get_str("item_ids");
        if item_ids.is_empty() {
            return Err(ApiError::BadRequest("缺少item_ids参数".to_string()));
        }
        let item_ids = clean_item_ids(&item_ids);
        let book_id = params.get_str("book_id");
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                CHAPTER_SUMMARY_PATH,
                reading724_with(&[("item_ids", &item_ids), ("book_id", &book_id)]),
            )
            .await
    })
}

fn user_config_headers() -> Vec<(String, String)> {
    let mut headers = reading_list_headers();
    headers.push(("Content-Type".to_string(), CONTENT_TYPE_JSON.to_string()));
    headers
}

/// `GET /api/v1/comments/config?book_id=...` -> 官方 `user_config/get`。
fn handle_user_config_get<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let source = int_default(&params.get_str("comment_source"), 1501);
        let body = json!({
            "book_id": book_id,
            "comment_source": source,
        });
        let bytes = serde_json::to_vec(&body)
            .map_err(|e| ApiError::Internal(format!("marshal user config body: {e}")))?;
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                method: Some("POST".to_string()),
                host: HOST_FQNOVELC.to_string(),
                path: USER_CONFIG_GET_PATH.to_string(),
                params: reading724_with(&[("klink_egdi", KLINK_EGDI), ("cdid", "{cdid}")]),
                body: Some(bytes),
                headers: user_config_headers(),
                ..Default::default()
            })
            .await
    })
}

/// `POST /api/v1/comments/config/set` -> 官方 `user_config/set`。
///
/// body 形如 `{"config":{"4":1,"1":1},"commit_source":4}`；dispatch 会把
/// JSON body 合并进 `Params`，这里再取出来。
fn handle_user_config_set<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let raw = params.get_str("config");
        if raw.is_empty() {
            return Err(ApiError::BadRequest("缺少config参数".to_string()));
        }
        let config: Value = serde_json::from_str(&raw)
            .map_err(|_| ApiError::BadRequest("config 必须是 JSON 对象".to_string()))?;
        if !config.is_object() {
            return Err(ApiError::BadRequest("config 必须是 JSON 对象".to_string()));
        }
        let commit_source = int_default(&params.get_str("commit_source"), 4);
        let body = json!({
            "commit_source": commit_source,
            "config": config,
        });
        let bytes = serde_json::to_vec(&body)
            .map_err(|e| ApiError::Internal(format!("marshal user config body: {e}")))?;
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                method: Some("POST".to_string()),
                host: HOST_FQNOVELC.to_string(),
                path: USER_CONFIG_SET_PATH.to_string(),
                params: reading724_with(&[("klink_egdi", KLINK_EGDI), ("cdid", "{cdid}")]),
                body: Some(bytes),
                headers: user_config_headers(),
                ..Default::default()
            })
            .await
    })
}

pub fn register(s: &mut Server) {
    s.add_route("book_reviews", handle_book_reviews);
    s.add_route("playlet_comments", handle_playlet_comments);
    s.add_route("playlet_comment_replies", handle_playlet_comment_replies);
    s.add_route("playlet_danmaku", handle_playlet_danmaku);
    s.add_route("playlet_hot_comments", handle_playlet_hot_comments);
    s.add_route("playlet_comment_add", handle_playlet_comment_add);
    s.add_route("playlet_comment_digg", handle_playlet_comment_digg);
    s.add_route("playlet_comment_reply", handle_playlet_comment_reply);
    s.add_route("idea_list", handle_idea_list);
    s.add_route("book_comments_legacy", handle_book_comments_legacy);
    s.add_route("comment_replies", handle_comment_replies);
    s.add_route("chapter_summary", handle_chapter_summary);
    s.add_route("user_config_get", handle_user_config_get);
    s.add_route("user_config_set", handle_user_config_set);
}
