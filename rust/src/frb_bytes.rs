//! FRB 2.13 generates a cursor write for each byte. After regenerating the
//! bindings, remove only the generated `impl SseEncode for Vec<u8>`. Keeping
//! this impl outside the generated file makes a regression a compile error.

use crate::frb_generated::SseEncode;
use flutter_rust_bridge::for_generated::SseSerializer;
use std::io::Write;

impl SseEncode for Vec<u8> {
    fn sse_encode(self, serializer: &mut SseSerializer) {
        (self.len() as i32).sse_encode(serializer);
        serializer.cursor.write_all(&self).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::BridgeResponse;
    use flutter_rust_bridge::for_generated::Rust2DartAction;

    #[test]
    fn response_matches_the_framed_sse_wire_format() {
        let status = 206u16;
        let content_type = "application/json; note=中文";
        for body in [Vec::new(), (0..=255).collect(), vec![0xa5; 368 * 1024]] {
            let mut expected = vec![Rust2DartAction::Success as u8];
            expected.extend(status.to_ne_bytes());
            expected.extend((content_type.len() as i32).to_ne_bytes());
            expected.extend(content_type.as_bytes());
            expected.extend((body.len() as i32).to_ne_bytes());
            expected.extend(&body);

            let mut serializer = SseSerializer::new();
            (Rust2DartAction::Success as u8).sse_encode(&mut serializer);
            BridgeResponse {
                status,
                content_type: content_type.into(),
                body,
            }
            .sse_encode(&mut serializer);
            assert_eq!(serializer.cursor.position(), expected.len() as u64);
            assert_eq!(serializer.cursor.into_inner(), expected);
        }
    }
}
