//! Only inspect the response envelope and requested chapter. Other chapters
//! in a batch may have unrelated errors or belong to a different volume.
use crate::error::{ApiError, ApiResult};
use serde_json::Value;

pub(super) fn parse(raw: &[u8]) -> ApiResult<Value> {
    let raw = raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(raw);
    if raw.iter().all(u8::is_ascii_whitespace) {
        return Err(ApiError::internal("manga chapter: empty response"));
    }
    serde_json::from_slice::<Value>(raw)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::internal("manga chapter: invalid response"))
}

fn check_status(value: &Value) -> ApiResult<()> {
    let mut rejected = value["success"] == false;
    for envelope in [value, &value["BaseResp"], &value["base_resp"]] {
        for key in ["code", "Code", "StatusCode", "status_code"] {
            let code = match &envelope[key] {
                Value::Number(n) => n.as_i64(),
                Value::String(s) if !s.trim().is_empty() => s.trim().parse().ok(),
                _ => continue,
            };
            match code {
                Some(0 | 200) => (),
                Some(110) => {
                    return Err(ApiError::internal(
                        "manga chapter: upstream rejected request (code=110)",
                    ))
                }
                _ => rejected = true,
            }
        }
    }
    if rejected {
        return Err(ApiError::internal(
            "manga chapter: upstream rejected request",
        ));
    }
    Ok(())
}

fn same_id(value: &Value, expected: &str) -> bool {
    match value {
        Value::String(s) => s == expected,
        Value::Number(n) => n.to_string() == expected,
        _ => false,
    }
}

pub(super) fn check_item(item: &Value, id: &str) -> ApiResult<()> {
    check_status(item)?;
    for key in ["item_id", "itemId"] {
        if item.get(key).is_some_and(|v| !same_id(v, id)) {
            return Err(ApiError::internal("manga chapter: chapter mismatch"));
        }
    }
    Ok(())
}

pub(super) fn primary<'a>(root: &'a Value, id: &str) -> ApiResult<&'a Value> {
    check_item(root, id)?;
    let data = &root["data"];
    check_item(data, id)?;
    // Some responses use a map keyed by item ID even for a single chapter.
    if let Some(item) = data.get(id).filter(|v| v.is_object()) {
        check_item(item, id)?;
        return Ok(item);
    }
    Ok(data)
}

pub(super) fn fallback(mut root: Value, id: &str) -> ApiResult<Option<Value>> {
    check_item(&root, id)?;
    check_item(&root["data"], id)?;
    let Some(infos) = root.get_mut("data").and_then(|d| d.get_mut("item_infos")) else {
        return Ok(None);
    };
    let item = match infos {
        Value::Object(map) => map.remove(id),
        Value::Array(items) => {
            let mut matches = items
                .iter_mut()
                .filter(|item| same_id(&item["item_id"], id) || same_id(&item["itemId"], id));
            let first = matches.next().map(Value::take);
            if matches.next().is_some() {
                return Err(ApiError::internal("manga chapter: chapter mismatch"));
            }
            first
        }
        _ => None,
    };
    if let Some(item) = &item {
        check_item(item, id)?;
    } else if infos.as_array().is_some_and(|a| !a.is_empty())
        || infos.as_object().is_some_and(|m| !m.is_empty())
    {
        return Err(ApiError::internal("manga chapter: chapter mismatch"));
    }
    Ok(item)
}
