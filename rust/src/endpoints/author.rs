//! Author, rank, and tones endpoints.

use futures::future::BoxFuture;
use serde_json::Value;

use crate::endpoints::base::{reading724_with, Upstream, HOST_FQNOVEL};
use crate::endpoints::util::default_val;
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};

const AUTHOR_INFO_PATH: &str = "/reading/user/basic_info/get/v";
const AUTHOR_BOOKSHELF_PATH: &str = "/reading/ugc/person/bookshelf/v";
const RANK_PATH: &str = "/reading/bookapi/bookmall/cell/change/v1/";
const TONES_PATH: &str = "/reading/bookapi/audio/toneinfo/";

fn handle_author_info<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let author_id = params.get_str("author_id");
        if author_id.is_empty() {
            return Err(ApiError::BadRequest("缺少author_id参数".to_string()));
        }
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                AUTHOR_INFO_PATH,
                reading724_with(&[("user_id", &author_id)]),
            )
            .await
    })
}

fn handle_author_bookshelf<'a>(
    ctx: &'a Ctx,
    params: &'a Params,
) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let author_id = params.get_str("author_id");
        if author_id.is_empty() {
            return Err(ApiError::BadRequest("缺少author_id参数".to_string()));
        }
        let count = default_val(&params.get_str("count"), "30");
        let offset = default_val(&params.get_str("offset"), "0");
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                AUTHOR_BOOKSHELF_PATH,
                reading724_with(&[
                    ("user_id", &author_id),
                    ("count", &count),
                    ("offset", &offset),
                    ("tab_name", ""),
                ]),
            )
            .await
    })
}

fn handle_rank_data<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let rank_id = params.get_str("rank_id");
        if rank_id.is_empty() {
            return Err(ApiError::BadRequest("缺少rank_id参数".to_string()));
        }
        let offset = default_val(&params.get_str("offset"), "0");
        let genre_tab = default_val(&params.get_str("genre_tab"), "2");
        let rank_sub_info_id = default_val(&params.get_str("rank_sub_info_id"), "2");
        let algo_type = default_val(&params.get_str("algo_type"), "101");

        let query = reading724_with(&[
            ("cell_gender", "2"),
            (
                "main_algo_type",
                "101,100,108,207,109,102,200,208,188,111,205",
            ),
            ("genre_tab", &genre_tab),
            ("gender_list_type", "1"),
            ("change_type", "1"),
            ("rank_list_sub_tab_type_list", "1,2"),
            ("algo_type", &algo_type),
            ("web_page_version_code", "1"),
            ("tab_type", "2"),
            ("list_gender", "1"),
            ("limit", "12"),
            ("genre_tab_name_list", "小说,出版,短剧,漫剧,听书,短篇"),
            ("support_gender_list", "true"),
            ("cell_id", &rank_id),
            ("rank_sub_info_type", "0"),
            ("book_type", "0"),
            ("genre_tab_list", "2,3,4,5,6,7"),
            ("rank_sub_info_id", &rank_sub_info_id),
            ("offset", &offset),
            ("web_page_key", "common-rank-list-v1"),
            (
                "main_algo_name",
                "推荐榜,完本榜,新书榜,书友榜,追更榜,黑马榜,巅峰榜,书荒榜,礼物榜,阅读榜,作者榜",
            ),
            ("list_type", "daily"),
            ("rank_list_style_type", "1"),
            ("client_req_type", "1"),
            ("normal_session_cnt_in_day", "65"),
            ("gender", "2"),
            ("cold_start_session_cnt_in_day", "3"),
            ("sys_mini_window", "1"),
            ("app_mini_window", "0"),
            ("har_status", "0"),
            ("cold_start_session_cnt_in_life", "3"),
            ("charging", "0"),
            ("normal_session_cnt_in_life", "65"),
            ("is_power_save_mode", "0"),
            ("app_dark_mode", "0"),
            ("screen_brightness", "40"),
            ("battery_pct", "5"),
            ("down_speed", "51412"),
            ("sys_dark_mode", "0"),
            ("font_scale", "100"),
            ("network_type", "4"),
            ("current_volume", "0"),
        ]);
        Upstream::new(ctx.up.clone())
            .device_get(HOST_FQNOVEL, RANK_PATH, query)
            .await
    })
}

fn handle_tones<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                TONES_PATH,
                reading724_with(&[
                    ("book_id", &book_id),
                    ("is_exempt", "false"),
                    ("is_local_book", "false"),
                ]),
            )
            .await
    })
}

pub fn register(s: &mut Server) {
    s.add_route("author_info", handle_author_info);
    s.add_route("author_bookshelf", handle_author_bookshelf);
    s.add_route("rank_data", handle_rank_data);
    s.add_route("tones", handle_tones);
}
