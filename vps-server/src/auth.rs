use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::HeaderMap;
use hmac::{Hmac, Mac};
use percent_encoding::percent_decode_str;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

type HmacSha256 = Hmac<Sha256>;

pub const HEADER_TIMESTAMP: &str = "x-fq-timestamp";
pub const HEADER_NONCE: &str = "x-fq-nonce";
pub const HEADER_SIGNATURE: &str = "x-fq-signature";
pub const HEADER_SERVER_TIME: &str = "x-fq-server-time";

pub const SIGNED_MAX_TTL_SECS: i64 = 3600;
pub const MIN_REPLAY_CACHE_CAPACITY: usize = 65_536;

const ALLOWED_SRC_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "mp4", "m4s", "mp3", "ts",
];

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn compute_hmac_bytes(secret: &str, message: &str) -> [u8; 32] {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(message.as_bytes());
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

pub fn compute_hmac_hex(secret: &str, message: &str) -> String {
    hex::encode(compute_hmac_bytes(secret, message))
}

pub fn canonical_request_string(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    timestamp: &str,
    nonce: &str,
    body_sha256_hex: &str,
) -> String {
    let normalized_path = if raw_path.is_empty() { "/" } else { raw_path };
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        normalized_path,
        raw_query,
        timestamp,
        nonce,
        body_sha256_hex
    )
}

pub fn signed_src_message(exp: &str) -> String {
    format!("SRC-CAP\n{exp}")
}

#[derive(Debug, Clone)]
pub struct ParsedHmacHeaders {
    pub timestamp_raw: String,
    pub timestamp: i64,
    pub nonce: String,
    pub signature: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderAuthError {
    MissingOrInvalid(&'static str),
    TimestampSkew { server_time: i64 },
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_nonce(s: &str) -> bool {
    (8..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn decode_lowercase_hex_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let bytes = hex::decode(s).ok()?;
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&bytes);
    Some(arr)
}

/// Validates HMAC headers before reading the request body.
pub fn parse_and_validate_hmac_headers(
    headers: &HeaderMap,
    now_secs: i64,
    skew_secs: u64,
) -> Result<ParsedHmacHeaders, HeaderAuthError> {
    let ts_raw = headers
        .get(HEADER_TIMESTAMP)
        .and_then(|v| v.to_str().ok())
        .ok_or(HeaderAuthError::MissingOrInvalid(
            "missing X-FQ-Timestamp header",
        ))?;
    if !is_ascii_digits(ts_raw) {
        return Err(HeaderAuthError::MissingOrInvalid(
            "invalid X-FQ-Timestamp format",
        ));
    }
    let timestamp: i64 = ts_raw
        .parse()
        .map_err(|_| HeaderAuthError::MissingOrInvalid("invalid X-FQ-Timestamp value"))?;

    let nonce = headers
        .get(HEADER_NONCE)
        .and_then(|v| v.to_str().ok())
        .ok_or(HeaderAuthError::MissingOrInvalid(
            "missing X-FQ-Nonce header",
        ))?;
    if !is_valid_nonce(nonce) {
        return Err(HeaderAuthError::MissingOrInvalid(
            "invalid X-FQ-Nonce format",
        ));
    }

    let sig_raw = headers
        .get(HEADER_SIGNATURE)
        .and_then(|v| v.to_str().ok())
        .ok_or(HeaderAuthError::MissingOrInvalid(
            "missing X-FQ-Signature header",
        ))?;
    let signature = decode_lowercase_hex_32(sig_raw).ok_or(HeaderAuthError::MissingOrInvalid(
        "invalid X-FQ-Signature format",
    ))?;

    let skew = skew_secs as i64;
    if timestamp.abs_diff(now_secs) > skew as u64 {
        return Err(HeaderAuthError::TimestampSkew {
            server_time: now_secs,
        });
    }

    Ok(ParsedHmacHeaders {
        timestamp_raw: ts_raw.to_string(),
        timestamp,
        nonce: nonce.to_string(),
        signature,
    })
}

pub fn verify_hmac_signature(
    canonical: &str,
    provided_sig: &[u8; 32],
    primary_secret: &str,
    prev_secret: Option<&str>,
) -> bool {
    let primary_expected = compute_hmac_bytes(primary_secret, canonical);
    if bool::from(primary_expected.ct_eq(provided_sig)) {
        return true;
    }
    if let Some(prev) = prev_secret {
        let prev_expected = compute_hmac_bytes(prev, canonical);
        if bool::from(prev_expected.ct_eq(provided_sig)) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    Replayed,
    CacheFull,
}

struct ReplayCacheInner {
    entries: HashMap<String, i64>,
    expiry_heap: BinaryHeap<Reverse<(i64, String)>>,
}

/// Bounded replay cache that fails closed when full rather than evicting
/// unexpired nonces.
pub struct ReplayCache {
    capacity: usize,
    inner: Mutex<ReplayCacheInner>,
}

impl ReplayCache {
    pub fn for_config(global_rps: u32, skew_secs: u64) -> Self {
        let computed = (global_rps as usize)
            .saturating_mul(2)
            .saturating_mul(skew_secs as usize);
        Self::with_capacity(MIN_REPLAY_CACHE_CAPACITY.max(computed))
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        ReplayCache {
            capacity: cap,
            inner: Mutex::new(ReplayCacheInner {
                entries: HashMap::new(),
                expiry_heap: BinaryHeap::new(),
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Checks whether `nonce` is already present and inserts it if not.
    /// Must be called ONLY AFTER HMAC signature verification succeeds.
    pub fn check_and_insert(
        &self,
        nonce: &str,
        ts: i64,
        now_secs: i64,
        skew_secs: u64,
    ) -> Result<(), ReplayError> {
        let skew_i64 = skew_secs as i64;
        let cutoff = now_secs.saturating_sub(skew_i64);
        if ts < cutoff || ts > now_secs.saturating_add(skew_i64) {
            return Err(ReplayError::Replayed);
        }

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        while let Some(Reverse((entry_ts, _))) = inner.expiry_heap.peek() {
            if *entry_ts < cutoff {
                let Reverse((popped_ts, popped_nonce)) = inner.expiry_heap.pop().unwrap();
                if inner.entries.get(&popped_nonce) == Some(&popped_ts) {
                    inner.entries.remove(&popped_nonce);
                }
            } else {
                break;
            }
        }

        if inner.entries.contains_key(nonce) {
            return Err(ReplayError::Replayed);
        }

        if inner.entries.len() >= self.capacity {
            return Err(ReplayError::CacheFull);
        }

        let owned = nonce.to_string();
        inner.entries.insert(owned.clone(), ts);
        inner.expiry_heap.push(Reverse((ts, owned)));
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignedSrcError {
    InvalidFormat,
    ExpiredOrFuture { server_time: i64 },
    InvalidSignature,
    ForbiddenPath,
}

/// Validates and rewrites `/_signed/{exp}/{sig}/src/{rest}` -> `/src/{rest}`.
pub fn verify_signed_src_path(
    raw_path: &str,
    now_secs: i64,
    primary_secret: &str,
    prev_secret: Option<&str>,
) -> Result<String, SignedSrcError> {
    let after_prefix = raw_path
        .strip_prefix("/_signed/")
        .ok_or(SignedSrcError::InvalidFormat)?;
    let (exp_str, after_exp) = after_prefix
        .split_once('/')
        .ok_or(SignedSrcError::InvalidFormat)?;
    let (sig_str, target) = after_exp
        .split_once('/')
        .ok_or(SignedSrcError::InvalidFormat)?;

    // Capability URLs may ONLY address /src/*.
    let rest = target
        .strip_prefix("src/")
        .ok_or(SignedSrcError::InvalidFormat)?;

    if !is_ascii_digits(exp_str) {
        return Err(SignedSrcError::InvalidFormat);
    }
    let exp: i64 = exp_str.parse().map_err(|_| SignedSrcError::InvalidFormat)?;
    if now_secs > exp || exp > now_secs.saturating_add(SIGNED_MAX_TTL_SECS) {
        return Err(SignedSrcError::ExpiredOrFuture {
            server_time: now_secs,
        });
    }

    let sig_bytes = decode_lowercase_hex_32(sig_str).ok_or(SignedSrcError::InvalidSignature)?;
    let msg = signed_src_message(exp_str);
    if !verify_hmac_signature(&msg, &sig_bytes, primary_secret, prev_secret) {
        return Err(SignedSrcError::InvalidSignature);
    }

    if !validate_src_subpath(rest) {
        return Err(SignedSrcError::ForbiddenPath);
    }

    Ok(format!("/src/{rest}"))
}

/// Strict allowlist check for `/src/{rest}` paths.
///
/// Rejects empty paths, `.`, `..`, any dot-prefixed segment, drive/ADS colons,
/// backslashes, NUL bytes, `.key`/`.tmp`/`.part` suffixes, and any extension
/// outside the media allowlist (`jpg|jpeg|png|webp|gif|mp4|m4s|mp3|ts`).
pub fn validate_src_subpath(rest: &str) -> bool {
    if rest.is_empty() {
        return false;
    }
    if rest.contains('\0') || rest.contains('\\') || rest.contains(':') {
        return false;
    }

    // Validate raw segments first so encoded separators/traversal cannot sneak past.
    if !validate_segments(rest) {
        return false;
    }

    let Ok(decoded) = percent_decode_str(rest).decode_utf8() else {
        return false;
    };
    if decoded.is_empty()
        || decoded.contains('\0')
        || decoded.contains('\\')
        || decoded.contains(':')
        || decoded.split('/').count() != rest.split('/').count()
    {
        return false;
    }
    if !validate_segments(&decoded) {
        return false;
    }

    let Some(filename) = decoded.rsplit('/').next() else {
        return false;
    };
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".key") || lower.ends_with(".tmp") || lower.ends_with(".part") {
        return false;
    }

    let Some((_, ext)) = lower.rsplit_once('.') else {
        return false;
    };
    ALLOWED_SRC_EXTENSIONS.contains(&ext)
}

fn validate_segments(path: &str) -> bool {
    let mut saw_any = false;
    for seg in path.split('/') {
        saw_any = true;
        if seg.is_empty() || seg == "." || seg == ".." || seg.starts_with('.') {
            return false;
        }
    }
    saw_any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_body_sha256_matches_protocol_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn replay_cache_fails_closed_when_full_and_purges_expired() {
        let cache = ReplayCache::with_capacity(2);
        let now = 1_700_000_000;
        let skew = 300;

        assert_eq!(cache.check_and_insert("nonce_0001", now, now, skew), Ok(()));
        assert_eq!(
            cache.check_and_insert("nonce_0001", now, now, skew),
            Err(ReplayError::Replayed)
        );
        assert_eq!(cache.check_and_insert("nonce_0002", now, now, skew), Ok(()));
        // Unexpired cache is full: must fail closed instead of evicting nonce_0001.
        assert_eq!(
            cache.check_and_insert("nonce_0003", now, now, skew),
            Err(ReplayError::CacheFull)
        );
        // Existing unexpired nonce must still be rejected as replayed.
        assert_eq!(
            cache.check_and_insert("nonce_0001", now, now, skew),
            Err(ReplayError::Replayed)
        );

        // Advance time past skew so previous entries expire.
        let later = now + (skew as i64) + 1;
        assert_eq!(
            cache.check_and_insert("nonce_0003", later, later, skew),
            Ok(())
        );
    }

    #[test]
    fn replay_cache_rejects_expired_or_future_timestamps_without_inserting() {
        let cache = ReplayCache::with_capacity(4);
        let now = 1_700_000_000;
        let skew = 300;

        assert_eq!(
            cache.check_and_insert("nonce_old", now - 301, now, skew),
            Err(ReplayError::Replayed)
        );
        assert_eq!(
            cache.check_and_insert("nonce_future", now + 301, now, skew),
            Err(ReplayError::Replayed)
        );
        // Valid timestamp at the boundary still succeeds and wasn't poisoned.
        assert_eq!(cache.check_and_insert("nonce_old", now, now, skew), Ok(()));
    }

    #[test]
    fn validate_src_subpath_enforces_strict_media_allowlist() {
        for ok in [
            "cover.jpg",
            "manga/12345/01.JPEG",
            "img/a.png",
            "img/b.webp",
            "img/c.gif",
            "video/v1.mp4",
            "video/seg.m4s",
            "audio/a.mp3",
            "hls/chunk.ts",
        ] {
            assert!(validate_src_subpath(ok), "expected allowed: {ok}");
        }

        for bad in [
            "",
            ".",
            "..",
            ".env",
            ".hidden.jpg",
            "a/.hidden/b.jpg",
            "../secret.jpg",
            "a/../b.jpg",
            "./a.jpg",
            "%2e%2e/a.jpg",
            "a/%2e%2e/b.jpg",
            "a/b%2fc.jpg",
            "video/v1.mp4.key",
            "video/v1.mp4.tmp",
            "video/v1.mp4.part",
            "config/device_pool.json",
            "a/b.html",
            "a//b.jpg",
            "/a/b.jpg",
            "a/b.jpg/",
            "a\\b.jpg",
            "C:/a.jpg",
            "a/b.jpg\0.png",
        ] {
            assert!(!validate_src_subpath(bad), "expected rejected: {bad}");
        }
    }

    #[test]
    fn signed_src_path_accepts_valid_and_rotates_secret() {
        let now = 1_700_000_000i64;
        let exp = now + 1800;
        let exp_str = exp.to_string();
        let primary = "primary-secret-at-least-16-bytes";
        let prev = "previous-secret-at-least-16-bytes";

        let sig_primary = compute_hmac_hex(primary, &signed_src_message(&exp_str));
        let path_primary = format!("/_signed/{exp_str}/{sig_primary}/src/manga/1.webp");
        assert_eq!(
            verify_signed_src_path(&path_primary, now, primary, Some(prev)),
            Ok("/src/manga/1.webp".to_string())
        );

        let sig_prev = compute_hmac_hex(prev, &signed_src_message(&exp_str));
        let path_prev = format!("/_signed/{exp_str}/{sig_prev}/src/video/clip.mp4");
        assert_eq!(
            verify_signed_src_path(&path_prev, now, primary, Some(prev)),
            Ok("/src/video/clip.mp4".to_string())
        );

        // Non-src route rejected even with valid signature.
        let bad_target = format!("/_signed/{exp_str}/{sig_primary}/api/v1/health");
        assert_eq!(
            verify_signed_src_path(&bad_target, now, primary, None),
            Err(SignedSrcError::InvalidFormat)
        );

        // Key sidecar rejected with ForbiddenPath.
        let key_path = format!("/_signed/{exp_str}/{sig_primary}/src/video/clip.mp4.key");
        assert_eq!(
            verify_signed_src_path(&key_path, now, primary, None),
            Err(SignedSrcError::ForbiddenPath)
        );

        // Expired rejected.
        let expired_str = (now - 1).to_string();
        let sig_exp = compute_hmac_hex(primary, &signed_src_message(&expired_str));
        let expired_path = format!("/_signed/{expired_str}/{sig_exp}/src/a.jpg");
        assert_eq!(
            verify_signed_src_path(&expired_path, now, primary, None),
            Err(SignedSrcError::ExpiredOrFuture { server_time: now })
        );

        // Too far in future (> 3600s) rejected.
        let far_str = (now + 3601).to_string();
        let sig_far = compute_hmac_hex(primary, &signed_src_message(&far_str));
        let far_path = format!("/_signed/{far_str}/{sig_far}/src/a.jpg");
        assert_eq!(
            verify_signed_src_path(&far_path, now, primary, None),
            Err(SignedSrcError::ExpiredOrFuture { server_time: now })
        );
    }
}
