//! Book-family endpoints: `book_detail_legacy`, `book`, `directory`, `novel_detail`,
//! `related`, `forum_id`, `item_info`, `book_share`, `playlet_share`, `share_short_url`.

use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use rand::Rng;
use regex::Regex;
use serde_json::{json, Value};

use crate::endpoints::base::{
    dragon_read_headers, dragon_read_json_headers, reading724_large_screen_params, reading724_with,
    Upstream, UpstreamMode, UpstreamRequestSpec, HOST_FQNOVEL, HOST_NOVEL_SNSSDK,
    UA_ANDROID_BROWSER,
};
use crate::endpoints::util::{clean_item_ids, default_val, go_query_escape, user_agent_headers};
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};
use crate::sign::abogus::generate_a_bogus;

const BOOK_DETAIL_LEGACY_PATH: &str = "/reading/bookapi/detail/v";
const BOOK_DETAIL_LEGACY_QUERY_SUFFIX: &str = "&aid=1967&app_name=novelapp&channel=xiaomi_1967_64&version_code=65132&version_name=6.5.1.32&device_platform=android&os=android&device_id={device_id}&iid={install_id}&ssmix=a&device_type=FRD-AL10&device_brand=honor&language=zh&os_api=28&os_version=9&manifest_version_code=65132&resolution=1080*1920&dpi=480&update_version_code=65132&pv_player=65132&ac=wifi&host_abi=arm64-v8a&dragon_device_type=phone&rom_version=FRD-AL10%2B8.0.0.556%28C00%29&compliance_status=0";

const BOOK_DIRECTORY_DETAIL_URL: &str = "https://fanqienovel.com/api/reader/directory/detail?";
const BOOK_USER_AGENT: &str = "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Mobile Safari/537.36";
const MS_TOKEN_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const DIRECTORY_READING_PATH: &str = "/reading/bookapi/directory/all_items/v";
const DIRECTORY_READING_QUERY_SUFFIX: &str = "&book_info_md5=&need_version=true&device_id={device_id}&ac=wifi&channel=xiaomi_1967_64&aid=1967&app_name=novelapp&version_code=65132&version_name=6.5.1.32&device_platform=android&os=android&ssmix=a&device_type=FRD-AL10&device_brand=honor&language=zh&os_api=28&os_version=9&manifest_version_code=65132&resolution=1080*1920&dpi=480&update_version_code=65132&pv_player=65132&=&need_personal_recommend=1&player_so_load=1&is_android_pad_screen=0&host_abi=arm64-v8a&dragon_device_type=phone&rom_version=FRD-AL10+8.0.0.556%28C00%29&compliance_status=0";
const DIRECTORY_NOVEL_PATH: &str = "/api/novel/book/directory/list/v1/";
const DIRECTORY_NOVEL_BOOK_ID_PREFIX: &str =
    "&channel=tt_huawei2019_yz&version_code=708&device_platform=android&parent_enterfrom=&book_id=";
const DIRECTORY_NOVEL_QUERY_SUFFIX: &str = concat!(
    "&aid=13&device_type=25053RT47C&os_version=15",
    "&openudid={openudid}",
    "&manifest_version_code=708&update_version_code=70899",
);

const NOVEL_DETAIL_HOST: &str = "https://api3-normal-sinfonlinea.fqnovel.com";
const NOVEL_DETAIL_PATH: &str = "/reading/ugc/postdata/detail/v";
const RELATED_PATH: &str = "/reading/reader/book/recommend_data_plan/v";
const FORUM_ID_PATH: &str = "/reading/ugc/item/mix_data/get/v";
const ITEM_INFO_PATH: &str = "/api/novel/book/directory/detail/v/";
const SHARE_INFO_PATH: &str = "/reading/user/share/info/v";
const SHARE_SHORT_URL_PATH: &str = "/reading/user/share/short_url/";
const BOOK_SHARE_INFO_PATH: &str = "/reading/user/share/info/v?tone_id=0&share_type=0&group_id=";
const BOOK_SHARE_INFO_URL_SUFFIX: &str = "&only_share_status=false&status=0&ac=wifi&channel=xiaomi_1967_64&aid=1967&app_name=novelapp&version_code=65132&version_name=6.5.1.32&device_platform=android&os=android&ssmix=a&device_type=FRD-AL10&device_brand=honor&language=zh&os_api=28&os_version=9&manifest_version_code=65132&resolution=1080*1920&dpi=480&update_version_code=65132&pv_player=65132&gender=2&need_personal_recommend=1&player_so_load=1&is_android_pad_screen=0&host_abi=arm64-v8a&dragon_device_type=phone&rom_version=FRD-AL10+8.0.0.556%28C00%29&compliance_status=0";
const BOOK_SHARE_EXCERPT_PATH: &str = "/reading/bookapi/excerpt/list/v?limit=0&book_id=";
const BOOK_SHARE_EXCERPT_URL_SUFFIX: &str = "&iid={install_id}&device_id={device_id}&ac=wifi&channel=xiaomi_1967_64&aid=1967&app_name=novelapp&version_code=65132&version_name=6.5.1.32&device_platform=android&os=android&ssmix=a&device_type=FRD-AL10&device_brand=honor&language=zh&os_api=28&os_version=9&manifest_version_code=65132&resolution=1080*1920&dpi=480&update_version_code=65132&pv_player=65132&=&need_personal_recommend=1&player_so_load=1&is_android_pad_screen=0&host_abi=arm64-v8a&dragon_device_type=phone&rom_version=FRD-AL10+8.0.0.556%28C00%29&compliance_status=0";

static ITEM_IDS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\d+(,\d+)*$").expect("item ids re"));

fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn random_chars(alphabet: &[u8], n: usize) -> String {
    let mut rng = rand::thread_rng();
    let bytes: Vec<u8> = (0..n)
        .map(|_| alphabet[rng.gen_range(0..alphabet.len())])
        .collect();
    String::from_utf8(bytes).unwrap_or_default()
}

fn book_detail_legacy<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let u = format!(
            "{HOST_FQNOVEL}{BOOK_DETAIL_LEGACY_PATH}?book_id={}{BOOK_DETAIL_LEGACY_QUERY_SUFFIX}",
            go_query_escape(&book_id)
        );
        Upstream::new(ctx.up.clone())
            .device_raw_url(u, dragon_read_headers())
            .await
    })
}

fn book<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let query_string = format!("bookId={book_id}");
        let a_bogus = generate_a_bogus(&query_string, BOOK_USER_AGENT);
        let ms_token = random_chars(MS_TOKEN_CHARS, 182);
        let u = format!(
            "{BOOK_DIRECTORY_DETAIL_URL}{query_string}&msToken={}&a_bogus={}",
            go_query_escape(&ms_token),
            go_query_escape(&a_bogus)
        );
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::NoSign,
                raw_url: Some(u),
                headers: pairs(&[
                    ("User-Agent", BOOK_USER_AGENT),
                    ("Accept", "application/json"),
                ]),
                ..Default::default()
            })
            .await
    })
}

fn directory<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest(
                "missing book_id parameter".to_string(),
            ));
        }
        let up = Upstream::new(ctx.up.clone());
        if params.get_str("api_type") == "novel" {
            let device_id = random_chars(b"0123456789", 16);
            let u = format!(
                "{HOST_NOVEL_SNSSDK}{DIRECTORY_NOVEL_PATH}?app_name=news_article&version_name=7.0.8&app_version=7.0.8&device_id={device_id}{DIRECTORY_NOVEL_BOOK_ID_PREFIX}{}{DIRECTORY_NOVEL_QUERY_SUFFIX}",
                go_query_escape(&book_id)
            );
            return up
                .device_raw_url(u, user_agent_headers("com.ss.android.article.news"))
                .await;
        }
        let u = format!(
            "{HOST_FQNOVEL}{DIRECTORY_READING_PATH}?book_type=0&item_data_list_md5=&catalog_data_md5=&book_id={}{DIRECTORY_READING_QUERY_SUFFIX}",
            go_query_escape(&book_id)
        );
        up.device_raw_url(u, user_agent_headers(UA_ANDROID_BROWSER))
            .await
    })
}

fn novel_detail<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let post_id = params.get_str("post_id");
        if post_id.is_empty() {
            return Err(ApiError::BadRequest("缺少post_id参数".to_string()));
        }
        let query = pairs(&[
            ("relative_id", "0"),
            ("source_type", "16"),
            ("relative_type", "5"),
            ("post_id", &post_id),
            ("ac", "wifi"),
            ("channel", "43536133a"),
            ("aid", "1967"),
            ("app_name", "novelapp"),
            ("version_code", "70932"),
            ("version_name", "7.0.9.32"),
            ("device_platform", "android"),
            ("os", "android"),
            ("ssmix", "a"),
            ("device_type", "2112123AC"),
            ("device_brand", "Xiaomi"),
            ("language", "zh"),
            ("os_api", "33"),
            ("os_version", "13"),
            ("manifest_version_code", "70932"),
            ("resolution", "1080*2313"),
            ("dpi", "440"),
            ("update_version_code", "70932"),
            ("host_abi", "armeabi-v7a"),
            ("dragon_device_type", "phone"),
            ("pv_player", "70932"),
            ("compliance_status", "0"),
            ("need_personal_recommend", "1"),
            ("player_so_load", "1"),
            ("is_android_pad_screen", "0"),
            ("rom_version", "miui_V816_V816.0.10.0.TLDCNXM"),
        ]);
        let headers = pairs(&[
            ("User-Agent", "com.dragon.read/70932 (Linux; U; Android 13; zh_CN; 2112123AC; Build/TKQ1.221114.001; Cronet/TTNetVersion:b9c3e521 2025-09-09 QuicVersion:c67e9834 2025-09-08)"),
            ("Accept", "application/json; charset=utf-8,application/x-protobuf"),
            ("x-xs-from-web", "0"),
            ("x-vc-bdturing-sdk-version", "4.0.3.cn"),
            ("lc", "101"),
            ("sdk-version", "2"),
            ("passport-sdk-version", "5051451"),
            ("x-tt-store-region", "cn-sc"),
            ("x-tt-store-region-src", "uid"),
            ("x-ss-dp", "1967"),
        ]);
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::Signed,
                host: NOVEL_DETAIL_HOST.to_string(),
                path: NOVEL_DETAIL_PATH.to_string(),
                params: query,
                headers,
                ..Default::default()
            })
            .await
    })
}

fn related<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest(
                "missing book_id parameter".to_string(),
            ));
        }
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVEL.to_string(),
                path: RELATED_PATH.to_string(),
                params: reading724_with(&[
                    ("book_id", &book_id),
                    ("source", "5"),
                    ("cdid", "{cdid}"),
                ]),
                headers: user_agent_headers(UA_ANDROID_BROWSER),
                ..Default::default()
            })
            .await
    })
}

/// Go `json.Marshal` HTML-escapes `<`, `>`, `&`.
fn go_escape_json_html(body: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len());
    for b in body {
        match b {
            b'<' => out.extend_from_slice(b"\\u003c"),
            b'>' => out.extend_from_slice(b"\\u003e"),
            b'&' => out.extend_from_slice(b"\\u0026"),
            _ => out.push(b),
        }
    }
    out
}

fn forum_id<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let author_user_id = params.get_str("author_user_id");
        let book_id = params.get_str("book_id");
        let item_id = params.get_str("item_id");
        if author_user_id.is_empty() || book_id.is_empty() || item_id.is_empty() {
            return Err(ApiError::BadRequest(
                "缺少参数: author_user_id / book_id / item_id 均为必填".to_string(),
            ));
        }
        let body = go_escape_json_html(
            serde_json::to_vec(&json!({
                "author_user_id": author_user_id,
                "book_id": book_id,
                "count": 0,
                "include_other_item_data": false,
                "item_id": item_id,
                "should_not_impr": false,
                "source_type": 38,
            }))
            .map_err(|e| ApiError::Internal(e.to_string()))?,
        );
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVEL.to_string(),
                path: FORUM_ID_PATH.to_string(),
                params: reading724_large_screen_params(),
                body: Some(body),
                headers: dragon_read_json_headers(),
                ..Default::default()
            })
            .await
    })
}

fn item_info<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let raw = params.get_str("item_ids");
        if raw.is_empty() {
            return Err(ApiError::BadRequest(
                "missing item_ids parameter".to_string(),
            ));
        }
        let item_ids = clean_item_ids(&raw);
        if !ITEM_IDS_RE.is_match(&item_ids) {
            return Err(ApiError::BadRequest(
                "item_ids format invalid (comma-separated numeric ids)".to_string(),
            ));
        }
        let referer = format!("{HOST_NOVEL_SNSSDK}/");
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::NoSign,
                host: HOST_NOVEL_SNSSDK.to_string(),
                path: ITEM_INFO_PATH.to_string(),
                params: pairs(&[("aid", "1319"), ("item_ids", &item_ids)]),
                headers: pairs(&[
                    ("User-Agent", "Mozilla/5.0 (iPhone; CPU iPhone OS 16_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/16.5 Mobile/15E148 Safari/604.1"),
                    ("Accept", "application/json"),
                    ("Referer", &referer),
                    ("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8"),
                ]),
                ..Default::default()
            })
            .await
    })
}

fn share_info_device_params() -> Vec<(String, String)> {
    pairs(&[
        ("ac", "wifi"),
        ("channel", "xiaomi_1967_64"),
        ("aid", "1967"),
        ("app_name", "novelapp"),
        ("version_code", "65132"),
        ("version_name", "6.5.1.32"),
        ("device_platform", "android"),
        ("os", "android"),
        ("ssmix", "a"),
        ("device_type", "FRD-AL10"),
        ("device_brand", "honor"),
        ("language", "zh"),
        ("os_api", "28"),
        ("os_version", "9"),
        ("manifest_version_code", "65132"),
        ("resolution", "1080*1920"),
        ("dpi", "480"),
        ("update_version_code", "65132"),
        ("pv_player", "65132"),
        ("need_personal_recommend", "1"),
        ("player_so_load", "1"),
        ("is_android_pad_screen", "0"),
        ("host_abi", "arm64-v8a"),
        ("dragon_device_type", "phone"),
        ("compliance_status", "0"),
    ])
}

fn playlet_share<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let group_id = params.get_str("group_id");
        if group_id.is_empty() {
            return Err(ApiError::BadRequest("缺少group_id参数".to_string()));
        }
        let mut query = pairs(&[
            ("tone_id", "0"),
            ("share_type", "7"),
            ("group_id", &group_id),
            ("only_share_status", "false"),
            ("status", "0"),
        ]);
        for key in [
            "album_id",
            "current_chapter_id",
            "first_chapter_id",
            "share_timestamp",
            "entrance",
            "video_type",
        ] {
            let value = params.get_str(key);
            if !value.is_empty() {
                query.push((key.to_string(), value));
            }
        }
        query.extend(share_info_device_params());
        Upstream::new(ctx.up.clone())
            .device_get(HOST_FQNOVEL, SHARE_INFO_PATH, query)
            .await
    })
}

fn share_short_url<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let target = params.get_str("target");
        if target.is_empty() {
            return Err(ApiError::BadRequest("缺少target参数".to_string()));
        }
        let mut query = vec![("target".to_string(), target)];
        query.extend(share_info_device_params());
        Upstream::new(ctx.up.clone())
            .device_get(HOST_FQNOVEL, SHARE_SHORT_URL_PATH, query)
            .await
    })
}

fn book_share<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let mode = default_val(&params.get_str("mode"), "both");
        let esc = go_query_escape(&book_id);
        let up = Upstream::new(ctx.up.clone());
        match mode.as_str() {
            "share" | "both" => {
                let u = format!(
                    "{HOST_FQNOVEL}{BOOK_SHARE_INFO_PATH}{esc}{BOOK_SHARE_INFO_URL_SUFFIX}"
                );
                up.device_raw_url(u, dragon_read_headers()).await
            }
            "excerpt" => {
                let u = format!(
                    "{HOST_FQNOVEL}{BOOK_SHARE_EXCERPT_PATH}{esc}{BOOK_SHARE_EXCERPT_URL_SUFFIX}"
                );
                up.device_raw_url(u, dragon_read_headers()).await
            }
            _ => Ok(json!({ "excerpts": Value::Null, "share_info": Value::Null })),
        }
    })
}

pub fn register(s: &mut Server) {
    s.add_route("book_detail_legacy", book_detail_legacy);
    s.add_route("book", book);
    s.add_route("directory", directory);
    s.add_route("novel_detail", novel_detail);
    s.add_route("related", related);
    s.add_route("forum_id", forum_id);
    s.add_route("item_info", item_info);
    s.add_route("book_share", book_share);
    s.add_route("playlet_share", playlet_share);
    s.add_route("share_short_url", share_short_url);
}
