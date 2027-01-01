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
    let mut refusal = None;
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
                Some(n @ (401 | 403 | 429)) => refusal = Some(n),
                _ => rejected = true,
            }
        }
    }
    if let Some(code) = refusal {
        return Err(ApiError::internal(format!(
            "manga chapter: upstream rejected request (code={code})"
        )));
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

pub(super) fn check_item(item: &Value, id: &str, book_id: &mut String) -> ApiResult<()> {
    for meta in [item, &item["novel_data"]] {
        check_status(meta)?;
        for key in ["item_id", "itemId"] {
            if meta.get(key).is_some_and(|v| !same_id(v, id)) {
                return Err(ApiError::internal("manga chapter: chapter mismatch"));
            }
        }
        for key in ["book_id", "bookId"] {
            let Some(value) = meta.get(key) else { continue };
            // Legacy requests can omit the book. Bind any inferred ID to
            // this request and require all other explicit IDs to agree.
            if book_id.is_empty() {
                match value {
                    Value::String(s) => book_id.push_str(s),
                    Value::Number(n) => *book_id = n.to_string(),
                    _ => continue,
                }
            }
            if !same_id(value, book_id) {
                return Err(ApiError::internal("manga chapter: book mismatch"));
            }
        }
    }
    Ok(())
}

pub(super) fn primary<'a>(root: &'a Value, id: &str, book_id: &mut String) -> ApiResult<&'a Value> {
    check_item(root, id, book_id)?;
    let data = &root["data"];
    check_item(data, id, book_id)?;
    // Some responses use a map keyed by item ID even for a single chapter.
    if let Some(item) = data.get(id).filter(|v| v.is_object()) {
        check_item(item, id, book_id)?;
        return Ok(item);
    }
    Ok(data)
}

pub(super) fn fallback(
    mut root: Value,
    id: &str,
    book_id: &mut String,
) -> ApiResult<Option<Value>> {
    check_item(&root, id, book_id)?;
    check_item(&root["data"], id, book_id)?;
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
        check_item(item, id, book_id)?;
    } else if infos.as_array().is_some_and(|a| !a.is_empty())
        || infos.as_object().is_some_and(|m| !m.is_empty())
    {
        return Err(ApiError::internal("manga chapter: chapter mismatch"));
    }
    Ok(item)
}

/// Match only transport errors emitted by the local chapter client. Errors
/// from device registration and unrelated URLs must not become refusals.
pub(super) fn http_refusal(message: &str) -> Option<ApiError> {
    let detail = if let Some(rest) = message.strip_prefix("device request failed after ") {
        let (count, detail) = rest.split_once(" retries: device failed: ")?;
        if count.is_empty() || !count.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        detail
    } else {
        message.strip_prefix("device failed: ").unwrap_or(message)
    };
    let code = match detail {
        "HTTP 401" => 401,
        "HTTP 403" => 403,
        "HTTP 429" => 429,
        _ => return None,
    };
    Some(ApiError::internal(format!(
        "manga chapter: upstream rejected request (code={code})"
    )))
}

pub(super) fn chapter_error(err: ApiError) -> ApiError {
    http_refusal(err.message()).unwrap_or(err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_only_explicit_chapter_http_refusals() {
        for (message, code) in [
            ("HTTP 429", 429),
            ("device failed: HTTP 401", 401),
            (
                "device request failed after 3 retries: device failed: HTTP 403",
                403,
            ),
        ] {
            let error = chapter_error(ApiError::internal(message));
            assert_eq!(
                error.message(),
                format!("manga chapter: upstream rejected request (code={code})")
            );
        }
        for msg in [
            "HTTP 404",
            "HTTP 403 extra",
            "get device: HTTP 401",
            "device_register: HTTP 429",
        ] {
            assert_eq!(chapter_error(ApiError::internal(msg)).message(), msg);
        }
    }
}
