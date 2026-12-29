use std::path::Path;
use std::sync::Arc;

use aes::{Aes128, Aes192, Aes256};
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use ctr::Ctr128BE;
use fqapi_core::dispatch::{Response as DispatchResponse, ResponseBody};
use fqapi_core::endpoints::video::CencIndex;
use futures::StreamExt;
use http_body_util::BodyExt;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tokio_util::sync::CancellationToken;

use crate::metrics::Metrics;

const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Keep a lease through streaming and client cancellation, not just response creation.
pub(crate) fn hold<T: Send + 'static>(response: AxumResponse, guard: T) -> AxumResponse {
    response.map(|body| {
        Body::new(body.map_frame(move |frame| {
            let _lease = &guard;
            frame
        }))
    })
}

/// Outbound business payloads include JSON and error responses. Record
/// bytes as they are pulled, even if the stream is later cancelled.
pub(crate) fn measure_traffic(
    response: AxumResponse,
    store: Arc<crate::store::Store>,
    key: Option<String>,
    route: &'static str,
) -> AxumResponse {
    response.map(|body| {
        Body::new(body.map_frame(move |frame| {
            if let Some(data) = frame.data_ref().filter(|data| !data.is_empty()) {
                store.traffic_add(key.as_deref(), route, data.len() as u64);
            }
            frame
        }))
    })
}

/// Count only data frames pulled by HTTP, never the declared size of a
/// download the client may abandon. Forward the original frames unchanged.
pub(crate) fn measure_media(
    response: AxumResponse,
    metrics: Arc<Metrics>,
    storage: Option<(Arc<crate::store::Store>, String)>,
) -> AxumResponse {
    response.map(|body| {
        Body::new(body.map_frame(move |frame| {
            if let Some(data) = frame.data_ref() {
                metrics.add_media_bytes(data.len());
                if let Some((store, key)) = &storage {
                    store.media(key, data.len() as u64);
                }
            }
            frame
        }))
    })
}

/// Exact 128-bit big-endian counter addition matching `fqapi_core`'s CENC
/// implementation (`rust/src/cenc.rs`).
fn ctr_counter_plus(counter0: &[u8; 16], blocks: u64) -> [u8; 16] {
    let hi = u64::from_be_bytes(counter0[0..8].try_into().unwrap());
    let lo = u64::from_be_bytes(counter0[8..16].try_into().unwrap());
    let (lo, carry) = lo.overflowing_add(blocks);
    let hi = hi.wrapping_add(carry as u64);
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&hi.to_be_bytes());
    out[8..16].copy_from_slice(&lo.to_be_bytes());
    out
}

fn validate_aes_key(key: &[u8]) -> Result<(), String> {
    match key.len() {
        16 | 24 | 32 => Ok(()),
        _ => Err("invalid CENC content key length".to_string()),
    }
}

fn apply_aes_ctr_slice(
    key: &[u8],
    counter0: &[u8; 16],
    stream_pos: u64,
    data: &mut [u8],
) -> Result<(), String> {
    let block_counter = ctr_counter_plus(counter0, stream_pos / 16);
    let byte_offset = (stream_pos % 16) as usize;
    match key.len() {
        16 => {
            let mut cipher = Ctr128BE::<Aes128>::new_from_slices(key, &block_counter)
                .map_err(|_| "invalid AES-128 key".to_string())?;
            cipher.seek(byte_offset);
            cipher.apply_keystream(data);
        }
        24 => {
            let mut cipher = Ctr128BE::<Aes192>::new_from_slices(key, &block_counter)
                .map_err(|_| "invalid AES-192 key".to_string())?;
            cipher.seek(byte_offset);
            cipher.apply_keystream(data);
        }
        32 => {
            let mut cipher = Ctr128BE::<Aes256>::new_from_slices(key, &block_counter)
                .map_err(|_| "invalid AES-256 key".to_string())?;
            cipher.seek(byte_offset);
            cipher.apply_keystream(data);
        }
        _ => return Err("invalid CENC content key length".to_string()),
    }
    Ok(())
}

/// Applies CENC header patches and AES-CTR sample decryption for `buf` located
/// at absolute file offset `buf_off`. Matches `fqapi_core`'s CENC transform
/// byte-for-byte.
pub fn apply_cenc_index(
    buf: &mut [u8],
    buf_off: u64,
    index: &CencIndex,
    content_key: &[u8],
) -> Result<(), String> {
    validate_aes_key(content_key)?;
    let buf_start = buf_off;
    let buf_end = buf_off.saturating_add(buf.len() as u64);

    for patch in &index.patches {
        if patch.off >= buf_end {
            break;
        }
        let patch_end = patch.off.saturating_add(patch.bytes.len() as u64);
        let s = patch.off.max(buf_start);
        let e = patch_end.min(buf_end);
        if s < e {
            let src = &patch.bytes[(s - patch.off) as usize..(e - patch.off) as usize];
            buf[(s - buf_start) as usize..(e - buf_start) as usize].copy_from_slice(src);
        }
    }

    let first = index
        .ranges
        .partition_point(|r| r.off.saturating_add(r.size) <= buf_start);
    for range in &index.ranges[first..] {
        if range.off >= buf_end {
            break;
        }
        let s = range.off.max(buf_start);
        let e = range.off.saturating_add(range.size).min(buf_end);
        if s >= e {
            continue;
        }
        let stream_pos = range.base.saturating_add(s - range.off);
        let dst_start = (s - buf_start) as usize;
        let dst_end = (e - buf_start) as usize;
        apply_aes_ctr_slice(
            content_key,
            &range.counter0,
            stream_pos,
            &mut buf[dst_start..dst_end],
        )?;
    }
    Ok(())
}

fn stream_error_response() -> AxumResponse {
    let body = r#"{"success":false,"error":"failed to stream media"}"#;
    AxumResponse::builder()
        .status(StatusCode::INTERNAL_SERVER_ERROR)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Converts a `fqapi_core::dispatch::Response` into a streaming Axum response
/// with standard security headers and shutdown cancellation.
pub async fn into_axum_response(
    resp: DispatchResponse,
    shutdown: CancellationToken,
) -> AxumResponse {
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = AxumResponse::builder()
        .status(status)
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_str(&resp.content_type)
                .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
        );

    for (name, value) in &resp.headers {
        if name.eq_ignore_ascii_case("cache-control")
            || name.eq_ignore_ascii_case("referrer-policy")
        {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            builder = builder.header(n, v);
        }
    }

    match resp.body {
        ResponseBody::Bytes(bytes) => builder
            .body(Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        ResponseBody::File {
            path,
            offset,
            length,
            ..
        } => match stream_file(&path, offset, length, shutdown).await {
            Ok(body) => builder
                .body(body)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            Err(err) => {
                log::warn!("stream file error: {err}");
                stream_error_response()
            }
        },
        ResponseBody::FileDecrypted {
            path,
            offset,
            length,
            index,
            key,
            ..
        } => match stream_decrypted_file(&path, offset, length, index, &key, shutdown).await {
            Ok(body) => builder
                .body(body)
                .unwrap_or_else(|_| stream_error_response()),
            Err(err) => {
                log::warn!("stream decrypted file error: {err}");
                stream_error_response()
            }
        },
    }
}

async fn stream_file(
    path: &Path,
    offset: u64,
    length: u64,
    shutdown: CancellationToken,
) -> Result<Body, String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| e.to_string())?;
    }
    let limited = file.take(length);
    let stream = ReaderStream::with_capacity(limited, STREAM_CHUNK_SIZE)
        .take_until(shutdown.cancelled_owned());
    Ok(Body::from_stream(stream))
}

async fn stream_decrypted_file(
    path: &Path,
    offset: u64,
    length: u64,
    index: Arc<CencIndex>,
    key: &[u8],
    shutdown: CancellationToken,
) -> Result<Body, String> {
    validate_aes_key(key)?;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    if offset > 0 {
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(|e| e.to_string())?;
    }
    let limited = file.take(length);
    let key = key.to_vec();
    let mut pos = offset;
    let stream = ReaderStream::with_capacity(limited, STREAM_CHUNK_SIZE)
        .map(move |chunk| {
            chunk.map(|bytes| {
                let mut buf = bytes.to_vec();
                let _ = apply_cenc_index(&mut buf, pos, &index, &key);
                pos = pos.saturating_add(buf.len() as u64);
                axum::body::Bytes::from(buf)
            })
        })
        .take_until(shutdown.cancelled_owned());
    Ok(Body::from_stream(stream))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fqapi_core::endpoints::video::{CencEncRange, CencPatch};

    #[test]
    fn counter_addition_carries_from_low_to_high_word() {
        let mut c0 = [0u8; 16];
        c0[7] = 0x01;
        c0[8..16].fill(0xff);
        let next = ctr_counter_plus(&c0, 2);
        assert_eq!(next[7], 0x02);
        assert_eq!(&next[8..16], &1u64.to_be_bytes());
    }

    #[test]
    fn cenc_chunked_decrypt_matches_single_pass_across_unaligned_boundaries() {
        let key = [0x42u8; 16];
        let counter0 = [
            0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        let index = CencIndex {
            patches: vec![CencPatch {
                off: 4,
                bytes: b"hvc1".to_vec(),
            }],
            ranges: vec![
                CencEncRange {
                    off: 16,
                    size: 50,
                    counter0,
                    base: 0,
                },
                CencEncRange {
                    off: 80,
                    size: 45,
                    counter0,
                    base: 50,
                },
            ],
        };

        let original: Vec<u8> = (0..150u8).collect();
        let mut whole = original.clone();
        apply_cenc_index(&mut whole, 0, &index, &key).unwrap();
        assert_eq!(&whole[4..8], b"hvc1");

        // Decrypt in 13-byte unaligned chunks and verify exact match.
        let mut chunked = Vec::new();
        let mut off = 0usize;
        while off < original.len() {
            let end = (off + 13).min(original.len());
            let mut slice = original[off..end].to_vec();
            apply_cenc_index(&mut slice, off as u64, &index, &key).unwrap();
            chunked.extend_from_slice(&slice);
            off = end;
        }
        assert_eq!(chunked, whole);
    }
}
