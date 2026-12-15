//! Experimental, read-only account history adapter (`GetReadHistoryRequest`).

use serde::Deserialize;
use serde_json::Value;

use crate::dispatch::{Request, Response};
use crate::endpoints::account_library::{
    account_url, failure, response, signed_account_headers, valid_account_cookie, RESPONSE_LIMIT,
};
use crate::endpoints::Ctx;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HistoryRequest {
    cookie: String,
    offset: u32,
    last_min_read_timestamp_ms: u64,
    is_first_load: bool,
    device_id: Option<String>,
}

pub async fn handle(ctx: &Ctx, req: &Request) -> Response {
    if req.method != "POST" {
        let mut resp = failure(405, "请使用 POST 读取历史");
        resp.headers.push(("allow".into(), "POST".into()));
        return resp;
    }
    if req.body.len() > crate::dispatch::ACCOUNT_REQUEST_BODY_LIMIT || !req.query.is_empty() {
        return failure(400, "历史读取参数无效或过长");
    }
    let Ok(input) = serde_json::from_slice::<HistoryRequest>(&req.body) else {
        return failure(400, "历史读取参数无效");
    };
    let Some(cookie) = valid_account_cookie(&input.cookie).filter(|_| {
        input.offset <= 100_000 && input.last_min_read_timestamp_ms <= 8_640_000_000_000_000
    }) else {
        return failure(400, "未取得有效登录态，请重新在官方页面登录");
    };
    let device = match input.device_id {
        Some(id) if !id.is_empty() => ctx.pool.get_by_id(&id).await,
        _ => ctx.pool.get().await,
    };
    let Ok(device) = device else {
        return failure(503, "读取历史所需设备不可用，请重新开始导入");
    };
    let Ok(mut url) = account_url("/reading/bookapi/read_history/list/v1/", &device) else {
        return failure(500, "历史接口配置无效");
    };
    url.query_pairs_mut().extend_pairs([
        ("book_type", "0"),
        ("limit", "0"),
        ("offset", &input.offset.to_string()),
        ("last_min_read_timestamp_ms", "0"),
        ("full_field", "false"),
        (
            "is_first_load",
            if input.is_first_load { "true" } else { "false" },
        ),
        ("query_soft_deleted", "false"),
    ]);
    let Ok(client) = crate::upstream::http::account_transport() else {
        return failure(503, "无法初始化历史读取连接");
    };
    let headers = signed_account_headers(url.query().unwrap_or(""), cookie, None);
    let Ok(upstream) = client
        .request_bounded("GET", url.as_str(), &headers, RESPONSE_LIMIT)
        .await
    else {
        return failure(502, "无法连接番茄历史接口，请稍后重试");
    };
    if upstream.status != 200 {
        return failure(502, "番茄未接受历史读取请求，网页登录态可能不兼容 App 接口");
    }
    if upstream.body.len() > RESPONSE_LIMIT {
        return failure(502, "番茄历史响应过大，已停止读取");
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&upstream.body) else {
        return failure(502, "番茄历史响应格式不受支持");
    };
    if payload.get("code").and_then(Value::as_i64) != Some(0) {
        return failure(
            401,
            "读取历史未获授权，请重新登录；网页账号可能无法读取 App 历史",
        );
    }
    let mut payload = Value::Object(payload);
    if !payload
        .pointer("/data/data_list")
        .is_some_and(Value::is_array)
    {
        return failure(502, "响应未包含历史列表，未将其当作空历史导入");
    }
    payload["_fqapp_device_id"] = Value::String(device.device_id);
    response(200, payload)
}
