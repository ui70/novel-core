//! Audio endpoints: book detail, chapter playinfo, audio play, and speech-text timeline.

use futures::future::BoxFuture;
use serde_json::{json, Map, Value};

use crate::endpoints::base::{
    dragon_read_json_headers, reading724_with, Upstream, UpstreamMode, UpstreamRequestSpec,
    HOST_FQNOVEL,
};
use crate::endpoints::util::{default_val, int_default, raw_json};
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};

const AUDIO_BOOK_DETAIL_PATH: &str = "/reading/bookapi/audio/detail/";
const AUDIO_CHAPTER_INFO_PATH: &str = "/reading/reader/audio/playinfo/";
const AUDIO_PLAY_HOST: &str = "https://api5-sinfonlineb.novelfm.com";
const AUDIO_PLAY_PATH: &str = "/novelfm/playerapi/video_model/mget/v1";
const AUDIO_PLAY_ATTEMPTS: usize = 4;

fn handle_book_detail<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                AUDIO_BOOK_DETAIL_PATH,
                reading724_with(&[("version", "v3"), ("book_id", &book_id)]),
            )
            .await
    })
}

fn handle_chapter_info<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        let chapter_id = params.get_str("chapter_id");
        if book_id.is_empty() || chapter_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: book_id / chapter_id 均为必填".to_string(),
            ));
        }
        let tone_id = default_val(&params.get_str("tone_id"), "0");
        let mut payload = Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                AUDIO_CHAPTER_INFO_PATH,
                reading724_with(&[
                    ("book_id", &book_id),
                    ("item_ids", &chapter_id),
                    ("tone_id", &tone_id),
                    ("req_type", "0"),
                    ("is_local_book", "false"),
                ]),
            )
            .await?;
        patch_playinfo_keys(&mut payload);
        Ok(payload)
    })
}

fn patch_model_stream_keys(model: &mut Map<String, Value>) -> bool {
    let Some(list) = model.get_mut("video_list").and_then(Value::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in list.iter_mut() {
        let Some(encryption) = item
            .as_object_mut()
            .and_then(|s| s.get_mut("encrypt_info"))
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if !encryption
            .get("encrypt")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let spade_a = encryption
            .get("spade_a")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let key = crate::endpoints::video::derive_spade_content_key(&spade_a);
        if key.len() == 16 {
            encryption.insert("key_hex".to_string(), Value::String(hex::encode(&key)));
            changed = true;
        }
    }
    changed
}

fn patch_video_model_rows(rows: &mut [Value]) {
    for row in rows {
        let Some(entry) = row.as_object_mut() else {
            continue;
        };
        let Some(raw_model) = entry
            .get("video_model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let Some(mut model) = crate::endpoints::video::decode_video_model_str(&raw_model) else {
            continue;
        };
        if patch_model_stream_keys(&mut model) {
            if let Ok(patched) = serde_json::to_string(&model) {
                entry.insert("video_model".to_string(), Value::String(patched));
            }
        }
    }
}

fn patch_playinfo_keys(v: &mut Value) {
    if let Some(rows) = v.pointer_mut("/data").and_then(Value::as_array_mut) {
        patch_video_model_rows(rows);
    }
}

fn patch_encrypted_audio_keys(v: &mut Value) {
    if let Some(rows) = v
        .pointer_mut("/data/video_model_datas")
        .and_then(Value::as_array_mut)
    {
        patch_video_model_rows(rows);
    }
}

fn handle_play<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let item_ids = params.get_str("item_ids");
        let book_id = params.get_str("book_id");
        if item_ids.is_empty() || book_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: item_ids / book_id 均为必填".to_string(),
            ));
        }
        let p: Vec<(String, String)> = [
            ("os", "android"),
            ("aid", "3040"),
            ("ssmix", "a"),
            ("manifest_version_code", "632"),
            ("dpi", "440"),
            ("device_brand", "Redmi"),
            ("language", "zh"),
            ("os_api", "35"),
            ("comment_tag_c", "5"),
            ("vip_state", "0"),
            ("host_abi", "arm64-v8a"),
            ("category_style", "1"),
            ("need_personal_recommend", "1"),
            ("rom_version", "miui_V816_OS3.0.1.0.VMRCNXM"),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect();

        let ids: Vec<String> = item_ids.split(',').map(|s| s.trim().to_string()).collect();
        let body = serde_json::to_vec(&json!({
            "audio_type": 0,
            "bgm_used": 0,
            "book_id": book_id,
            "device_score": 0,
            "item_ids": ids,
            "multi_shift": false,
            "source": "default",
            "tone_id": int_default(&params.get_str("tone_id"), 0),
            "user_select_start_para": 0,
            "user_select_start_para_off": 0,
        }))
        .map_err(|e| ApiError::Internal(format!("marshal audio play body: {e}")))?;

        let spec = UpstreamRequestSpec {
            mode: UpstreamMode::Signed,
            host: AUDIO_PLAY_HOST.to_string(),
            path: AUDIO_PLAY_PATH.to_string(),
            params: p,
            body: Some(body),
            headers: dragon_read_json_headers(),
            ..Default::default()
        };

        let upstream = Upstream::new(ctx.up.clone());
        let mut v = Value::Null;
        let mut last_err: Option<ApiError> = None;
        for _ in 0..AUDIO_PLAY_ATTEMPTS {
            match upstream.raw(&spec).await.and_then(|raw| raw_json(&raw)) {
                Ok(value) => {
                    v = value;
                    last_err = None;
                    if !audio_play_device_rejected(&v) {
                        break;
                    }
                }
                Err(err) if err.is_retryable() => last_err = Some(err),
                Err(err) => return Err(err),
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        if audio_play_device_rejected(&v) {
            log::warn!(
                "audio_play: every attempt was rejected at the body level (401/403/429); \
                 no stream will be available"
            );
        }
        patch_encrypted_audio_keys(&mut v);
        Ok(json!({ "code": 0, "message": "success", "video_info": v }))
    })
}

fn audio_play_device_rejected(v: &Value) -> bool {
    v.get("code")
        .and_then(Value::as_f64)
        .is_some_and(|code| matches!(code as i64, 401 | 403 | 429))
}

pub fn register(s: &mut Server) {
    s.add_route("audio_book_detail", handle_book_detail);
    s.add_route("audio_chapter_info", handle_chapter_info);
    s.add_route("audio_play", handle_play);
    s.add_route(
        "audio_timeline",
        crate::endpoints::audio_text::handle_timeline,
    );
    s.add_route(
        "audio_timepoint",
        crate::endpoints::audio_text::handle_timepoint,
    );
}

#[cfg(test)]
mod key_vectors {
    //! key_hex golden vectors from the reference test suite.

    use super::*;
    use serde_json::json;

    fn audio_model(spade_a: &str, kid: &str) -> String {
        format!(
            r#"{{"status":10,"media_type":"audio","video_duration":229.96,"video_list":[{{"main_url":"https://cdn/x","backup_url":"https://cdn/y","encrypt_info":{{"encrypt":true,"kid":"{kid}","spade_a":"{spade_a}","encryption_method":"cenc-aes-ctr"}}}}]}}"#
        )
    }

    #[test]
    fn patches_cenc_audio_keys_in_the_audio_play_shape() {
        let model = audio_model(
            "l7wZ+1azG8pUsS7NVIcYzWKCGvlWhCrVV5sa1lWsK+NnqC+2tg==",
            "692e7c06f8818b927094fff40092363a",
        );
        let mut value = json!({
            "data": { "video_model_datas": [ { "item_id": "7579131531361258521", "video_model": model } ] }
        });
        patch_encrypted_audio_keys(&mut value);

        let raw = value["data"]["video_model_datas"][0]["video_model"]
            .as_str()
            .unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        let enc = &parsed["video_list"][0]["encrypt_info"];
        assert_eq!(enc["key_hex"], "61826b7eceb342a9ad4fd9d7556be625");
        assert_eq!(enc["encryption_method"], "cenc-aes-ctr");
    }

    #[test]
    fn leaves_plain_audio_streams_untouched() {
        let model =
            r#"{"status":10,"media_type":"audio","video_list":[{"main_url":"https://cdn/x"}]}"#;
        let mut value = json!({
            "data": { "video_model_datas": [ { "video_model": model } ] }
        });
        patch_encrypted_audio_keys(&mut value);
        assert_eq!(
            value["data"]["video_model_datas"][0]["video_model"],
            json!(model)
        );
    }

    #[test]
    fn patches_playinfo_keys_in_the_chapter_shape() {
        let model = audio_model(
            "nbwTwF23F/5phBHDb4Qjz3KBC/lBtzrJcLI4y2qGEc9dhRWhoQ==",
            "677752d8f8818bb4b2223c0e00f7a81a",
        );
        let mut value = json!({
            "code": 0,
            "data": [ { "item_id": "7181453438667096588", "video_model": model } ]
        });
        patch_playinfo_keys(&mut value);

        let raw = value["data"][0]["video_model"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed["video_list"][0]["encrypt_info"]["key_hex"],
            "0f7a32fda0f04388ba27cf1d0a95b024"
        );
    }
}
