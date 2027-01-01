//! Book-family endpoints: `book_detail_legacy`, `book`, `directory`, `novel_detail`,
//! `related`, `forum_id`, `item_info`, `book_share`, `playlet_share`, `share_short_url`.

mod directory;

use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use rand::Rng;
use regex::Regex;
use serde_json::{json, Value};

use crate::endpoints::base::{
    dragon_read_headers, dragon_read_json_headers, reading724_large_screen_params, reading724_with,
    Upstream, UpstreamMode, UpstreamRequestSpec, HOST_FQNOVEL, HOST_FQNOVELC, HOST_NOVEL_SNSSDK,
    UA_ANDROID_BROWSER,
};
use crate::endpoints::util::{clean_item_ids, default_val, go_query_escape, user_agent_headers};
use crate::endpoints::{Ctx, Params, RawOut, Server};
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

// Append caller-controlled IDs after expanding the fixed query template.
// encode_query restores device placeholders, which IDs must never introduce.
pub(super) fn comic_url(path: &str, book_id: &str, fields: &[(&str, &str)]) -> String {
    let mut params = reading724_with(&[("klink_egdi", KLINK_EGDI), ("cdid", "{cdid}")]);
    params.extend(fields.iter().map(|&(k, v)| (k.to_owned(), v.to_owned())));
    let base = crate::endpoints::util::build_upstream_url(HOST_FQNOVELC, path, &params);
    format!("{base}&book_id={}", go_query_escape(book_id))
}

fn comic_book_request(book_id: &str, directory: bool) -> UpstreamRequestSpec {
    let mut query = vec![];
    let path = if directory {
        query.extend([
            ("book_type", "1"),
            ("book_info_md5", ""),
            ("catalog_data_md5", ""),
            ("item_data_list_md5", ""),
            ("need_version", "false"),
            ("unlock_mode", "0"),
            ("ug_lock_mode", "0"),
        ]);
        DIRECTORY_READING_PATH
    } else {
        query.push(("lite", "false"));
        "/reading/bookapi/comic_tab/comic_detail/v"
    };
    UpstreamRequestSpec {
        mode: UpstreamMode::DeviceSigned,
        raw_url: Some(comic_url(path, book_id, &query)),
        headers: reading_list_headers(),
        ..Default::default()
    }
}

fn book_detail_legacy<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        if params.get_str("api_type") == "manga" {
            return Upstream::new(ctx.up.clone())
                .json(&comic_book_request(&book_id, false))
                .await;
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
    Box::pin(async move { crate::endpoints::util::raw_json(&directory_bytes(ctx, params).await?) })
}

fn directory_response<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<RawOut>> {
    Box::pin(async move {
        let bytes = directory_bytes(ctx, params).await?;
        Ok(RawOut {
            status: 200,
            content_type: crate::endpoints::base::CONTENT_TYPE_JSON.to_string(),
            body: directory::encode(bytes)?,
        })
    })
}

async fn directory_bytes(ctx: &Ctx, params: &Params) -> ApiResult<Vec<u8>> {
    let book_id = params.get_str("book_id");
    if book_id.is_empty() {
        return Err(ApiError::BadRequest(
            "missing book_id parameter".to_string(),
        ));
    }
    let up = Upstream::new(ctx.up.clone());
    if params.get_str("api_type") == "manga" {
        return up.raw(&comic_book_request(&book_id, true)).await;
    }
    if params.get_str("api_type") == "novel" {
        let device_id = random_chars(b"0123456789", 16);
        let u = format!(
            "{HOST_NOVEL_SNSSDK}{DIRECTORY_NOVEL_PATH}?app_name=news_article&version_name=7.0.8&app_version=7.0.8&device_id={device_id}{DIRECTORY_NOVEL_BOOK_ID_PREFIX}{}{DIRECTORY_NOVEL_QUERY_SUFFIX}",
            go_query_escape(&book_id)
        );
        return up
            .device_raw_url_bytes(u, user_agent_headers("com.ss.android.article.news"))
            .await;
    }
    let u = format!(
        "{HOST_FQNOVEL}{DIRECTORY_READING_PATH}?book_type=0&item_data_list_md5=&catalog_data_md5=&book_id={}{DIRECTORY_READING_QUERY_SUFFIX}",
        go_query_escape(&book_id)
    );
    up.device_raw_url_bytes(u, user_agent_headers(UA_ANDROID_BROWSER))
        .await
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

// -------------------------------------------------------------------------
// multi_detail / directory_all_infos / book_extra / book_update_query
// -------------------------------------------------------------------------
//
// 官方 7.0.9.32 抓包（`接口更新.har`）里，书架、历史、搜索结果的列表页都不再
// 逐本打 `detail/v`，而是：
//
// * `GET /reading/bookapi/multi-detail/v` 批量取详情（`book_id` 逗号拼串，
//   单次上限 100 本，已实测 100 本 / 368 KB 正常返回）；
// * `GET /reading/bookapi/directory/all_infos/v` 批量取章节元数据
//   （`item_ids` 逗号拼串，抓包里单次 50 条，带上每个章的有声时长）；
// * `GET /reading/bookapi/book_update/query/v` 取「有新章节待预载」的
//   book_id 列表，是书架更新探测的批量入口；
// * `GET /reading/bookapi/book_extra/v` 取每本书的附加开关。
//
// 三个列表端点的请求头与 `novel_detail` 完全一致（`x-xs-from-web`、`lc`、
// `sdk-version`、`passport-sdk-version`、`x-tt-store-region*`、`x-ss-dp`），
// 只是共用 a/c 域，所以照抄同一套 Cronet 头。

const MULTI_DETAIL_PATH: &str = "/reading/bookapi/multi-detail/v";
const DIRECTORY_ALL_INFOS_PATH: &str = "/reading/bookapi/directory/all_infos/v";
const BOOK_EXTRA_PATH: &str = "/reading/bookapi/book_extra/v";
const BOOKMARK_LIST_PATH: &str = "/reading/reader/bookmark/list/";
const READER_STRATEGY_PATH: &str = "/reading/reader/strategy/v";
const BOOK_UPDATE_QUERY_PATH: &str = "/reading/bookapi/book_update/query/v";

/// 官方列表类接口里固定下发的长效参数（`klink_egdi`）。它不承担鉴权，
/// 是番茄侧做灰度分组用的公开标识；抓包里每个列表请求都会带，缺了它
/// 部分书会返回空壳数据，所以照抄进来。
pub(crate) const KLINK_EGDI: &str = "AALICSHyibT6nso6vVhSmUYe_M0JfTI3jPPJpWMYHGCMGTCBcTviDZNx";

/// 单次上游请求的 id 上限：官方 App 批量详情一次最多 100 本、章节信息
/// 一次 50 章；超限上游直接回非 0 code，所以在核心内部按这个上限切片，
/// 把结果合并后再回给壳侧，调用方不用关心分片。
const MULTI_DETAIL_BATCH: usize = 100;
const ALL_INFOS_BATCH: usize = 50;

/// 列表端点的请求头：与 `novel_detail` 同一套（同一个 Cronet 客户端）。
pub(crate) fn reading_list_headers() -> Vec<(String, String)> {
    pairs(&[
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
    ])
}

/// 一次批量请求的规格：路径、承载 id 列表的查询键、单批上限、附加参数。
struct BatchSpec<'a> {
    host: &'a str,
    path: &'a str,
    param_key: &'a str,
    batch: usize,
    extra: Vec<(String, String)>,
}

/// 按 `spec.batch` 切片请求，把各片的 `data` 数组合并成一个响应。
///
/// 任一非成功响应（`code != 0`）直接原样透出——壳侧本来就按上游 code
/// 统一报错，核心不替它编错误文案。
async fn fetch_batches(ctx: &Ctx, spec: &BatchSpec<'_>, ids: &[String]) -> ApiResult<Value> {
    let mut merged: Option<Value> = None;
    for chunk in ids.chunks(spec.batch) {
        let joined = chunk.join(",");
        let mut overrides: Vec<(&str, &str)> = Vec::with_capacity(spec.extra.len() + 3);
        for (key, value) in &spec.extra {
            overrides.push((key.as_str(), value.as_str()));
        }
        overrides.push((spec.param_key, joined.as_str()));
        overrides.push(("klink_egdi", KLINK_EGDI));
        overrides.push(("cdid", "{cdid}"));

        let resp = Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: spec.host.to_string(),
                path: spec.path.to_string(),
                params: reading724_with(&overrides),
                headers: reading_list_headers(),
                ..Default::default()
            })
            .await?;

        if resp.get("code").and_then(Value::as_i64).unwrap_or(0) != 0 {
            return Ok(resp);
        }

        merged = Some(match merged {
            None => resp,
            Some(mut acc) => {
                if let (Some(dst), Some(src)) = (
                    acc.get_mut("data").and_then(Value::as_array_mut),
                    resp.get("data").and_then(Value::as_array),
                ) {
                    dst.extend(src.iter().cloned());
                }
                acc
            }
        });
    }

    merged.ok_or_else(|| ApiError::BadRequest("缺少book_id参数".to_string()))
}

/// 逗号列表：去空白、去首尾逗号后校验「纯数字 + 逗号」。
fn parse_id_list(raw: &str, field: &str) -> ApiResult<Vec<String>> {
    let cleaned = clean_item_ids(raw);
    if cleaned.is_empty() {
        return Err(ApiError::BadRequest(format!("缺少{field}参数")));
    }
    if !ITEM_IDS_RE.is_match(&cleaned) {
        return Err(ApiError::BadRequest(format!(
            "{field} format invalid (comma-separated numeric ids)"
        )));
    }
    Ok(cleaned.split(',').map(|s| s.to_string()).collect())
}

/// 取参数，空串时用默认值（`Params` 只有 `get_str`，没有带默认值的读法）。
fn param_or(params: &Params, key: &str, default: &str) -> String {
    let value = params.get_str(key);
    if value.is_empty() {
        default.to_string()
    } else {
        value
    }
}

/// `GET /api/v1/books/batch?ids=1,2,3` -> 官方 `multi-detail`。
///
/// 兼容三种入口键：`book_ids`（核心内部）、`ids`（壳侧简写）、
/// `book_id`（与单本详情同名的历史调用）。
fn book_multi_detail<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let raw = ["book_ids", "ids", "book_id"]
            .iter()
            .map(|key| params.get_str(key))
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        let ids = parse_id_list(&raw, "book_id")?;

        fetch_batches(
            ctx,
            &BatchSpec {
                host: HOST_FQNOVELC,
                path: MULTI_DETAIL_PATH,
                param_key: "book_id",
                batch: MULTI_DETAIL_BATCH,
                extra: vec![
                    ("book_type".to_string(), param_or(params, "book_type", "0")),
                    (
                        "use_shelf_book_type".to_string(),
                        param_or(params, "use_shelf_book_type", "0"),
                    ),
                    ("from".to_string(), param_or(params, "from", "2")),
                    (
                        "get_related_audio_infos".to_string(),
                        param_or(params, "get_related_audio_infos", "1"),
                    ),
                    (
                        "need_special_url".to_string(),
                        param_or(params, "need_special_url", "false"),
                    ),
                ],
            },
            &ids,
        )
        .await
    })
}

/// `GET /api/v1/chapters/infos?ids=...`（或 `?item_ids=...`）-> 官方
/// `directory/all_infos`：一次拿到多章的标题、卷名、字数、md5、有声时长。
fn directory_all_infos<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let raw = ["item_ids", "ids"]
            .iter()
            .map(|key| params.get_str(key))
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        let ids = parse_id_list(&raw, "item_ids")?;

        fetch_batches(
            ctx,
            &BatchSpec {
                host: HOST_FQNOVELC,
                path: DIRECTORY_ALL_INFOS_PATH,
                param_key: "item_ids",
                batch: ALL_INFOS_BATCH,
                extra: Vec::new(),
            },
            &ids,
        )
        .await
    })
}

/// `GET /api/v1/books/{id}/extra` -> 官方 `book_extra`。
fn book_extra<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }

        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVELC.to_string(),
                path: BOOK_EXTRA_PATH.to_string(),
                params: reading724_with(&[("book_id", &book_id), ("klink_egdi", KLINK_EGDI)]),
                headers: reading_list_headers(),
                ..Default::default()
            })
            .await
    })
}

/// `GET /api/v1/books/updates` -> 官方 `book_update/query`。
///
/// 响应 `data.pre_load_data.book_id` 是「有新章节、建议预载」的书 id 列表；
/// 书架更新探测拿它做一轮批量判断，不必逐本打目录。
fn book_update_query<'a>(ctx: &'a Ctx, _params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVELC.to_string(),
                path: BOOK_UPDATE_QUERY_PATH.to_string(),
                params: reading724_with(&[("klink_egdi", KLINK_EGDI)]),
                headers: reading_list_headers(),
                ..Default::default()
            })
            .await
    })
}

/// `GET /api/v1/books/{id}/bookmarks` -> 官方 `reader/bookmark/list`。
///
/// 只读：`limit=0` 表示上游按默认页大小返回，壳侧用 `offset`/`next_id`
/// 翻页。书签内容属于账号数据，不传登录态时上游返回空列表。
fn bookmark_list<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }
        let limit = param_or(params, "limit", "0");
        let offset = param_or(params, "offset", "0");
        let next_id = param_or(params, "next_id", "0");

        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVELC.to_string(),
                path: BOOKMARK_LIST_PATH.to_string(),
                params: reading724_with(&[
                    ("book_id", &book_id),
                    ("limit", &limit),
                    ("offset", &offset),
                    ("next_id", &next_id),
                    ("klink_egdi", KLINK_EGDI),
                    ("cdid", "{cdid}"),
                ]),
                headers: reading_list_headers(),
                ..Default::default()
            })
            .await
    })
}

/// `GET /api/v1/books/{id}/strategy` -> 官方 `reader/strategy`。
///
/// 目前只被用来读 `data.book_end_strategy.enable_recommend`：完结页是否
/// 展示推荐卡。响应原样透出，壳侧按需取字段。
fn reader_strategy<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("缺少book_id参数".to_string()));
        }

        Upstream::new(ctx.up.clone())
            .json(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                host: HOST_FQNOVELC.to_string(),
                path: READER_STRATEGY_PATH.to_string(),
                params: reading724_with(&[
                    ("book_id", &book_id),
                    ("klink_egdi", KLINK_EGDI),
                    ("cdid", "{cdid}"),
                ]),
                headers: reading_list_headers(),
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
    if s.ctx.filters.is_passthrough() {
        s.add_raw("directory", directory_response);
    }
    s.add_route("novel_detail", novel_detail);
    s.add_route("related", related);
    s.add_route("book_multi_detail", book_multi_detail);
    s.add_route("directory_all_infos", directory_all_infos);
    s.add_route("book_extra", book_extra);
    s.add_route("book_update_query", book_update_query);
    s.add_route("bookmark_list", bookmark_list);
    s.add_route("reader_strategy", reader_strategy);
    s.add_route("forum_id", forum_id);
    s.add_route("item_info", item_info);
    s.add_route("book_share", book_share);
    s.add_route("playlet_share", playlet_share);
    s.add_route("share_short_url", share_short_url);
}
