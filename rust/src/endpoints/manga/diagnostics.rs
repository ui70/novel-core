//! One process-local sequence per chapter operation, shared with its fallback.
//! Never format an upstream body, ID, URL, header, or arbitrary error here.
use crate::error::ApiError;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) fn next() -> u64 {
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

fn outcome(message: &str) -> &'static str {
    match message {
        "manga chapter: empty response" => "empty",
        "manga chapter: invalid response" => "invalid_json",
        "manga chapter: missing content" => "missing_content",
        "manga chapter: unreadable content" => "unreadable_content",
        "manga images: no usable pages" => "no_pages",
        "manga chapter: book mismatch" => "book_mismatch",
        "manga chapter: chapter mismatch" => "chapter_mismatch",
        "manga chapter: upstream rejected request (code=110)" => "rejected code=110",
        "manga chapter: upstream rejected request (code=401)" => "rejected code=401",
        "manga chapter: upstream rejected request (code=403)" => "rejected code=403",
        "manga chapter: upstream rejected request (code=429)" => "rejected code=429",
        "manga chapter: upstream rejected request" => "rejected code=other",
        m if m.starts_with("get device:") => "device_unavailable",
        _ => "request_failed",
    }
}

fn status(message: &str) -> Option<u16> {
    let raw = message.strip_prefix("HTTP ")?;
    raw.parse::<u16>()
        .ok()
        .filter(|n| raw.len() == 3 && (100..=599).contains(n))
}

pub(super) fn record(id: u64, stage: &'static str, bytes: Option<usize>, err: Option<&ApiError>) {
    // The transport returns bytes only for HTTP 200. A transport error has no
    // known body length and must not be counted as a zero-byte HTTP 200.
    let reason = err.map_or("ok", |e| outcome(e.message()));
    let http = bytes
        .map(|_| 200)
        .or_else(|| err.and_then(|e| status(e.message())));
    log::info!(
        "manga trace request={id} stage={stage} http={} bytes={} outcome={reason}",
        http.map_or_else(|| "unknown".to_owned(), |n| n.to_string()),
        bytes.map_or_else(|| "unknown".to_owned(), |n| n.to_string())
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_fixed_classifications_are_logged() {
        assert_eq!(status("HTTP 404"), Some(404));
        assert_eq!(status("HTTP 403 private"), None);
        assert_eq!(outcome("get device: private"), "device_unavailable");
        assert_eq!(
            outcome("HTTP 500 https://example.invalid/private"),
            "request_failed"
        );
        assert_eq!(outcome("manga chapter: empty response"), "empty");
        assert_eq!(
            outcome("manga chapter: upstream rejected request (code=110)"),
            "rejected code=110"
        );
    }
}
