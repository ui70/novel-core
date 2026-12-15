//! 听书文本同步端点：字幕时间轴（`timeline`）与朗读位置映射（`timepoint`）。

use futures::future::BoxFuture;
use serde_json::Value;

use crate::endpoints::base::{reading724_with, set_param, Upstream, HOST_FQNOVEL};
use crate::endpoints::util::default_val;
use crate::endpoints::{Ctx, Params};
use crate::error::{ApiError, ApiResult};

pub const AUDIO_SPEECH_TEXT_HOST: &str = "https://api-sinfonlinea.fanqiesdk.com";
pub const AUDIO_SPEECH_TEXT_PATH: &str = "/api/novel/audio/speech/text/v1/";
const AUDIO_TIMEPOINT_PATH: &str = "/reading/reader/audio/timepoint/";

pub(crate) fn handle_timeline<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let item_id = default_val(&params.get_str("item_id"), &params.get_str("item_ids"));
        if item_id.is_empty() {
            return Err(ApiError::BadRequest("缺少item_id参数".to_string()));
        }
        let genre = default_val(&params.get_str("genre"), "4");
        let tone_id = default_val(&params.get_str("tone_id"), "99");

        let mut p = Vec::new();
        for (k, v) in [
            ("item_id", item_id.as_str()),
            ("genre", &genre),
            ("tone_id", &tone_id),
            ("device_platform", "android"),
            ("os", "android"),
            ("ssmix", "a"),
            ("aid", "6589"),
            ("app_name", "gold_browser"),
            ("version_code", "150800"),
            ("version_name", "15.8.0"),
            ("manifest_version_code", "15800"),
            ("update_version_code", "158004"),
            ("ab_group", "94569,102754"),
            ("ab_feature", "94563,102749"),
            ("resolution", "1080*1920"),
            ("dpi", "480"),
            ("device_type", "FRD-AL10"),
            ("device_brand", "honor"),
            ("language", "zh"),
            ("os_api", "28"),
            ("os_version", "9"),
            ("ac", "wifi"),
            ("current_launch_mode", "enter_launch"),
            ("pass_through", "update64"),
            ("recommend_switch", "true"),
            ("current_launch_mode_hot", "enter_launch"),
            ("is_db", "0"),
            ("today_first_launch_mode", "enter_launch"),
            ("dq_param", "1"),
            ("isTTWebViewHeifSupport", "0"),
            ("plugin", "0"),
            ("openlive_plugin_status", "0"),
            ("client_vid", "13599182,15697199,13812938"),
            ("rom_version", "28"),
            ("iid", "{install_id}"),
            ("device_id", "{device_id}"),
        ] {
            set_param(&mut p, k, v);
        }

        Upstream::new(ctx.up.clone())
            .device_get(AUDIO_SPEECH_TEXT_HOST, AUDIO_SPEECH_TEXT_PATH, p)
            .await
    })
}

pub(crate) fn handle_timepoint<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        let item_id = default_val(&params.get_str("item_id"), &params.get_str("chapter_id"));
        if book_id.is_empty() || item_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: book_id / item_id 均为必填".to_string(),
            ));
        }
        let tone_id = default_val(&params.get_str("tone_id"), "0");
        let req_type = default_val(&params.get_str("req_type"), "3");

        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                AUDIO_TIMEPOINT_PATH,
                reading724_with(&[
                    ("book_id", &book_id),
                    ("item_id", &item_id),
                    ("tone_id", &tone_id),
                    ("req_type", &req_type),
                ]),
            )
            .await
    })
}
