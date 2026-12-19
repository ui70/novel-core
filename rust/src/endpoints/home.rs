//! `homepage_recommend`, `series_feed`, `channel_tabs`, `ugc_stories`, and `series_related`.

use futures::future::BoxFuture;
use serde_json::Value;

use crate::endpoints::base::{
    dragon_read_headers, reading724_with, Upstream, UpstreamMode, UpstreamRequestSpec,
    HOST_FQNOVEL, HOST_FQNOVELA, HOST_FQNOVELC,
};
use crate::endpoints::book::KLINK_EGDI;
use crate::endpoints::session::{record_device_session, session_id_from_response};
use crate::endpoints::util::{default_val, raw_json};
use crate::endpoints::{Ctx, Params, Server, INTERNAL_DEVICE_PIN_KEY};
use crate::error::{ApiError, ApiResult};

const HOMEPAGE_RECOMMEND_PATH: &str = "/reading/bookapi/bookmall/tab/v";
const SERIES_FEED_PATH: &str = "/reading/bookapi/bookmall/cell/change/v";
const SERIES_RELATED_PATH: &str = "/reading/bookapi/plan/v";
const UGC_STORY_FEED_PATH: &str = "/reading/ugc/feed/cell_data/v";
const PROGRESS_RECOMMEND_PATH: &str = "/reading/bookapi/read_progress/recommend/";

/// Shared bookmall telemetry & style query parameters.
const BOOKMALL_COMMON: &[(&str, &str)] = &[
    ("last_search_query_from_rec", "false"),
    ("ClickedContent", ""),
    ("classic_tab_style", "v3"),
    ("first_use_category_select", "false"),
    ("last_session_video_tab_type", "0"),
    ("current_name", ""),
    ("disable_digg_stat", "false"),
    ("ecom_refresh_type", "0"),
    ("pad_column_cover", "0"),
    ("last_tab_type", "0"),
    ("req_rank_category_id", "0"),
    ("video_tab_cold_start", "0"),
    ("video_type_preferences_str", "[]"),
    ("auth_aweme", "false"),
    ("cold_start_is_double_gd", "false"),
    ("page_entry_time", "0"),
    ("cold_start_session", "1"),
    ("lore_tab_style", "v5"),
    ("device_level", "3"),
    ("unlimited_short_series_change_type", "0"),
    ("book_id", "0"),
    ("ecom_impression_start_time", "0"),
    ("enable_search_box_collapse", "false"),
    ("landing_bottom_tab_type", "0"),
    ("bottom_tab_type", "0"),
    ("top_tab_extra", ""),
    ("migration_top_tab_enable", "false"),
    ("auth_backward", "true"),
    ("pad_column_detail", "0"),
    ("after_genre_preference_popup", "0"),
    ("req_rank_algo", "101"),
    ("unlimited_short_series_next_offset", "0"),
    ("normal_session_cnt_in_day", "6"),
    ("cold_start_session_cnt_in_day", "2"),
    ("sys_mini_window", "1"),
    ("app_mini_window", "0"),
    ("har_status", "0"),
    ("cold_start_session_cnt_in_life", "2"),
    ("charging", "0"),
    ("normal_session_cnt_in_life", "6"),
    ("is_power_save_mode", "0"),
    ("app_dark_mode", "0"),
    ("screen_brightness", "36"),
    ("battery_pct", "10"),
    ("down_speed", "51430"),
    ("sys_dark_mode", "0"),
    ("font_scale", "100"),
    ("network_type", "4"),
    ("current_volume", "0"),
];

pub(crate) fn reading724_params() -> Params {
    Params::from_pairs(crate::endpoints::base::reading724_params())
}

fn strip_indexes(params: &Params) -> (String, String) {
    let tab_index = default_val(&params.get_str("tab_index"), "0");
    let last_tab_index = default_val(&params.get_str("last_tab_index"), tab_index.as_str());
    (tab_index, last_tab_index)
}

async fn fetch_with_session(
    ctx: &Ctx,
    path: &str,
    params: Params,
    pin_device: String,
    session_id: &str,
) -> ApiResult<Value> {
    let spec = UpstreamRequestSpec {
        mode: UpstreamMode::DeviceSigned,
        host: HOST_FQNOVEL.to_string(),
        path: path.to_string(),
        params: params.to_pairs(),
        headers: dragon_read_headers(),
        pin_device,
        ..Default::default()
    };
    let (raw, dev) = Upstream::new(ctx.up.clone()).raw_with_device(&spec).await?;
    if !dev.device_id.is_empty() {
        let opened = session_id_from_response(&raw);
        if !opened.is_empty() {
            record_device_session(&opened, &dev.device_id);
        }
        if !session_id.is_empty() {
            record_device_session(session_id, &dev.device_id);
        }
    }
    raw_json(&raw)
}

fn homepage_recommend<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let client_template = default_val(&params.get_str("client_template"), "0");
        let tab_type = default_val(&params.get_str("tab_type"), "2");
        let offset = default_val(&params.get_str("offset"), "0");
        let (tab_index, last_tab_index) = strip_indexes(params);
        let session_id = params.get_str("session_id");

        let mut p = reading724_params();
        p.set_all(BOOKMALL_COMMON);
        p.set_all(&[
            ("client_template", &client_template),
            ("last_tab_index", &last_tab_index),
            ("screen_width_px", "1281"),
            ("tab_type", &tab_type),
            ("offset", &offset),
            ("tab_index", &tab_index),
            ("client_req_type", "1"),
        ]);
        if !session_id.is_empty() {
            p.set("session_id", session_id.clone());
        }
        fetch_with_session(
            ctx,
            HOMEPAGE_RECOMMEND_PATH,
            p,
            params.get_str(INTERNAL_DEVICE_PIN_KEY),
            &session_id,
        )
        .await
    })
}

fn ugc_stories<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let raw_offset = params.get_str("offset");
        let offset = if raw_offset.is_empty() {
            0
        } else {
            raw_offset
                .parse::<u64>()
                .map_err(|_| ApiError::BadRequest("offset必须是非负整数".to_string()))?
        };
        let mut p = Params::new();
        p.set("offset", offset.to_string());
        p.set_all(&[("tab_type_new", "8"), ("aid", "1967")]);
        let session_id = params.get_str("session_id");
        if !session_id.is_empty() {
            p.set("session_id", session_id);
        }
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::NoSign,
                host: HOST_FQNOVELA.to_string(),
                path: UGC_STORY_FEED_PATH.to_string(),
                params: p.to_pairs(),
                headers: dragon_read_headers(),
                ..Default::default()
            })
            .await
    })
}

fn series_feed<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let cell_id = params.get_str("cell_id");
        if cell_id.is_empty() {
            return Err(ApiError::BadRequest("缺少cell_id参数".to_string()));
        }
        let tab_type = default_val(&params.get_str("tab_type"), "16");
        let client_template = default_val(&params.get_str("client_template"), "2");
        let client_req_type = default_val(&params.get_str("client_req_type"), "2");
        let selector_change_type =
            default_val(&params.get_str("unlimited_selector_change_type"), "2");
        let screen_width_px = default_val(&params.get_str("screen_width_px"), "1281");
        let offset = default_val(&params.get_str("offset"), "0");
        let session_id = params.get_str("session_id");

        let mut p = reading724_params();
        p.set_all(BOOKMALL_COMMON);
        p.set_all(&[
            ("cell_id", &cell_id),
            ("client_template", &client_template),
            ("last_tab_index", "0"),
            ("screen_width_px", &screen_width_px),
            ("tab_type", &tab_type),
            ("offset", &offset),
            ("tab_index", "0"),
            ("unlimited_selector_change_type", &selector_change_type),
            ("client_req_type", &client_req_type),
        ]);
        for key in [
            "cell_name",
            "cell_sub_id",
            "selected_items",
            "sub_selected_items",
            "session_id",
            "filter_ids",
        ] {
            let val = params.get_str(key);
            if !val.is_empty() {
                p.set(key, val);
            }
        }
        fetch_with_session(
            ctx,
            SERIES_FEED_PATH,
            p,
            params.get_str(INTERNAL_DEVICE_PIN_KEY),
            &session_id,
        )
        .await
    })
}

fn channel_tabs<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let tab_type = default_val(&params.get_str("tab_type"), "16");
        let last_tab_type = default_val(&params.get_str("last_tab_type"), "-1");
        let mut p = reading724_params();
        p.set_all(&[
            ("tab_type", &tab_type),
            ("last_tab_type", &last_tab_type),
            ("client_template", "0"),
            ("bottom_tab_type", "7"),
            ("landing_bottom_tab_type", "0"),
            ("client_req_type", "3"),
            ("app_mode", "0"),
            ("classic_tab_style", "v3"),
            ("lore_tab_style", "v5"),
            ("migration_top_tab_enable", "false"),
            ("auth_aweme", "false"),
            ("auth_backward", "true"),
            ("cold_start_is_double_gd", "false"),
            ("after_genre_preference_popup", "0"),
            ("first_use_category_select", "false"),
            ("current_name", ""),
            ("book_id", "0"),
            ("last_tab_index", "0"),
            ("enable_search_box_collapse", "false"),
            ("top_tab_extra", ""),
        ]);
        fetch_with_session(
            ctx,
            HOMEPAGE_RECOMMEND_PATH,
            p,
            params.get_str(INTERNAL_DEVICE_PIN_KEY),
            "",
        )
        .await
    })
}

fn series_related<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let series_id = params.get_str("series_id");
        if series_id.is_empty() || !series_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ApiError::BadRequest("缺少有效的series_id参数".to_string()));
        }
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                SERIES_RELATED_PATH,
                reading724_with(&[
                    ("scene", "10"),
                    ("from", "series_short_play_info"),
                    ("book_id", &series_id),
                    ("filter_ids", &series_id),
                ]),
            )
            .await
    })
}

/// `GET /api/v1/recommend/read-progress` -> 官方 `read_progress/recommend`。
///
/// 开屏/首页的「继续阅读」推荐：匿名可拉，返回一个完整的 book 对象。
/// `latest_launch_time` 是客户端上次启动的秒级时间戳，缺省用当前时间。
fn progress_recommend<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let landing = default_val(&params.get_str("landing_tab_type"), "16");
        let provided = params.get_str("latest_launch_time");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .to_string();
        let latest = if provided.is_empty() { &now } else { &provided };

        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVELC,
                PROGRESS_RECOMMEND_PATH,
                reading724_with(&[
                    ("landing_tab_type", &landing),
                    ("client_ab_group", "1"),
                    ("latest_launch_time", latest),
                    ("klink_egdi", KLINK_EGDI),
                    ("cdid", "{cdid}"),
                ]),
            )
            .await
    })
}

pub fn register(s: &mut Server) {
    s.add_route("homepage_recommend", homepage_recommend);
    s.add_route("ugc_stories", ugc_stories);
    s.add_route("channel_tabs", channel_tabs);
    s.add_route("series_feed", series_feed);
    s.add_route("series_related", series_related);
    s.add_route("progress_recommend", progress_recommend);
}

#[cfg(test)]
mod tests {
    use super::strip_indexes;
    use crate::endpoints::Params;

    fn params(pairs: &[(&str, &str)]) -> Params {
        Params::from_pairs(
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        )
    }

    #[test]
    fn audio_tab_reports_its_own_index() {
        let (tab_index, last_tab_index) =
            strip_indexes(&params(&[("tab_type", "5"), ("tab_index", "5")]));
        assert_eq!(tab_index, "5");
        assert_eq!(last_tab_index, "5", "没带 last 时跟上当前下标");
    }

    #[test]
    fn the_previous_index_is_forwarded_as_sent() {
        let (tab_index, last_tab_index) = strip_indexes(&params(&[
            ("tab_type", "5"),
            ("tab_index", "5"),
            ("last_tab_index", "0"),
        ]));
        assert_eq!(tab_index, "5");
        assert_eq!(last_tab_index, "0");
    }

    #[test]
    fn legacy_callers_still_land_on_the_first_tab() {
        let (tab_index, last_tab_index) = strip_indexes(&params(&[("tab_type", "2")]));
        assert_eq!(tab_index, "0");
        assert_eq!(last_tab_index, "0");
    }
}
