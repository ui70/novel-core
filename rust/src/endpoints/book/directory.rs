//! Encode common chapter lists without allocating a JSON tree for every row.

use std::borrow::Cow;

use serde::{Deserialize, Deserializer, Serialize};

use crate::endpoints::util::raw_json;
use crate::error::ApiResult;

// Keep field order identical to serde_json::Value's sorted object keys.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Directory<'a> {
    code: u64,
    #[serde(borrow)]
    data: Data<'a>,
    #[serde(
        default,
        deserialize_with = "message",
        skip_serializing_if = "Option::is_none"
    )]
    message: Option<String>,
}

// Missing fields stay absent. An explicit null must take the general path.
fn message<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Data<'a> {
    #[serde(borrow)]
    item_data_list: Vec<Chapter<'a>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Chapter<'a> {
    item_id: &'a str,
    #[serde(borrow)]
    title: Cow<'a, str>,
    version: &'a str,
    #[serde(borrow)]
    volume_name: Cow<'a, str>,
}

fn borrowed_directory(raw: &[u8]) -> Option<Directory<'_>> {
    // Reject incompatible rows as we encounter them, without a full pre-scan.
    let directory = serde_json::from_slice(raw).ok()?;
    // Serde can decode positional arrays into structs. Only the chapter list
    // itself may be an array, or encoding it again could change the shape.
    // A literal '[' in a title simply takes the general path.
    if memchr::memchr_iter(b'[', raw).nth(1).is_some() {
        return None;
    }
    Some(directory)
}

pub(super) fn encode(mut raw: Vec<u8>) -> ApiResult<Vec<u8>> {
    if let Some(directory) = borrowed_directory(&raw) {
        let mut body = Vec::with_capacity(raw.len());
        serde_json::to_writer(&mut body, &directory)?;
        return Ok(body);
    }
    // Retain all other fields, escaping, duplicate-key semantics and errors.
    let value = raw_json(&raw)?;
    raw.clear();
    serde_json::to_writer(&mut raw, &value)?;
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_directory_borrows_chapters_in_either_key_order() {
        let app = r#"{"code":0,"data":{"item_data_list":[{"item_id":"c1","title":"第1章","volume_name":"第一卷：默认","version":"abc_1_def"}]}}"#;
        let sorted = serde_json::to_vec(&raw_json(app.as_bytes()).unwrap()).unwrap();
        for raw in [app.as_bytes(), sorted.as_slice()] {
            let directory = borrowed_directory(raw).expect("common chapter list");
            assert!(matches!(
                directory.data.item_data_list[0].title,
                Cow::Borrowed("第1章")
            ));
            assert_eq!(encode(raw.to_vec()).unwrap(), sorted);
        }
    }

    #[test]
    fn escaped_title_and_trailing_message_keep_the_typed_path() {
        let input = r#"{"code":0,"data":{"item_data_list":[{"item_id":"c1","title":"\u7b2c\"1\"章","volume_name":"一","version":"v"}]},"message":"ok"}"#;
        let raw = input.as_bytes();
        let directory = borrowed_directory(raw).unwrap();
        assert_eq!(directory.data.item_data_list[0].title, "第\"1\"章");
        assert_eq!(
            encode(raw.to_vec()).unwrap(),
            serde_json::to_vec(&raw_json(raw).unwrap()).unwrap()
        );
    }

    #[test]
    fn other_shapes_and_errors_match_value_encoding() {
        for input in [
            r#"{"code":7,"message":"busy","data":null}"#,
            r#"{"code":0,"data":{"item_data_list":[]},"message":null}"#,
            r#"{"code":0,"data":{"item_data_list":[{"item_id":"c","other":{"a":1}}]}}"#,
            r#"{"code":0,"data":{"item_data_list":[{"item_id":"c","title":"[1]","version":"v","volume_name":"a"}]}}"#,
            r#"{"code":0,"data":{"item_data_list":[{"item_id":"c","title":"\u7b2c","version":"v","volume_name":"a"}]}}"#,
            r#"{"code":0,"data":{"item_data_list":[{"title":"a","title":"b","version":null}]}}"#,
            r#"{"code":0,"data":{"item_data_list":[["id","title","v","vol"]]}}"#,
            r#"[0,[[]]]"#,
            r#"{"code":-0,"data":{"item_data_list":[]}}"#,
            r#"{"code":1e9999,"data":{"item_data_list":[]}}"#,
            r#"{"code":0,"data":{"item_data_list":[{"title":"\ud800"}]}}"#,
        ] {
            let raw = input.as_bytes();
            let expected = raw_json(raw).map(|value| serde_json::to_vec(&value).unwrap());
            assert_eq!(encode(raw.to_vec()), expected, "{input}");
        }
        let invalid_utf8 = b"{\"code\":0,\"data\":{\"item_data_list\":[]},\"message\":\"\xff\"}";
        assert_eq!(
            encode(invalid_utf8.to_vec()).unwrap_err(),
            raw_json(invalid_utf8).unwrap_err()
        );
    }
}
