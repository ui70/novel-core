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
pub const HEADER_INSTANCE: &str = "x-fq-instance";
pub const HEADER_SERVER_TIME: &str = "x-fq-server-time";

pub const SIGNED_MAX_TTL_SECS: i64 = 3600;
pub const MIN_REPLAY_CACHE_CAPACITY: usize = 65_536;

const ALLOWED_SRC_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "gif", "heic", "mp4", "m4s", "mp3", "ts",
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

/// An install-instance ID is exactly 32 lowercase hex characters. It is
/// generated per client install and is the isolation key for the upstream
/// device pool, media cache, filter config, and rate-limit bucket.
pub fn is_valid_instance_id(s: &str) -> bool {
    s.len() == 32
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// On-disk directory key for an instance: first 32 hex chars of
/// `sha256(instance)`, so the raw install ID never appears in paths/logs.
pub fn instance_dir_key(instance: &str) -> String {
    sha256_hex(instance.as_bytes())[..32].to_string()
}

/// HMAC canonical string (7 lines): METHOD, PATH, QUERY, TIMESTAMP, NONCE,
/// BODY_SHA256, INSTANCE. Binding the instance into the signature means a
/// captured request cannot be replayed under a different instance.
pub fn canonical_request_string(
    method: &str,
    raw_path: &str,
    raw_query: &str,
    timestamp: &str,
    nonce: &str,
    body_sha256_hex: &str,
    instance: &str,
) -> String {
    let normalized_path = if raw_path.is_empty() { "/" } else { raw_path };
    format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        normalized_path,
        raw_query,
        timestamp,
        nonce,
        body_sha256_hex,
        instance
    )
}

pub fn signed_src_message(exp: &str, instance: &str) -> String {
    format!("SRC-CAP\n{exp}\n{instance}")
}

#[derive(Debug, Clone)]
pub struct ParsedHmacHeaders {
    pub timestamp_raw: String,
    pub timestamp: i64,
    pub nonce: String,
    pub signature: [u8; 32],
    pub instance: String,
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
    let instance = headers
        .get(HEADER_INSTANCE)
        .and_then(|v| v.to_str().ok())
        .ok_or(HeaderAuthError::MissingOrInvalid(
            "missing X-FQ-Instance header",
        ))?;
    if !is_valid_instance_id(instance) {
        return Err(HeaderAuthError::MissingOrInvalid(
            "invalid X-FQ-Instance format",
        ));
    }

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
        instance: instance.to_string(),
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
    entries: HashMap<String, (i64, u64)>,
    expiry_heap: BinaryHeap<Reverse<(i64, String)>>,
    capacity: usize,
    generation: u64,
    previous_entries: usize,
    previous_limit: usize,
}

impl ReplayCacheInner {
    fn capacity(&self) -> usize {
        // Repeated policy changes must not stack another full allowance per edit.
        self.capacity
            .saturating_add(self.previous_entries.min(self.previous_limit))
    }

    fn resize(&mut self, capacity: usize) {
        if capacity < self.capacity && !self.entries.is_empty() {
            self.generation = self.generation.wrapping_add(1);
            self.previous_entries = self.entries.len();
            self.previous_limit = self.previous_limit.max(self.capacity);
        }
        self.capacity = capacity;
    }
}

/// Bounded replay cache that fails closed when full rather than evicting
/// unexpired nonces.
pub struct ReplayCache {
    inner: Mutex<ReplayCacheInner>,
}

impl ReplayCache {
    pub fn for_config(global_rps: u32, skew_secs: u64) -> Self {
        Self::with_capacity(Self::required_capacity(global_rps, skew_secs))
    }

    fn required_capacity(global_rps: u32, skew_secs: u64) -> usize {
        let computed = (global_rps as usize)
            .saturating_mul(2)
            .saturating_mul(skew_secs as usize);
        MIN_REPLAY_CACHE_CAPACITY.max(computed)
    }

    // Reserve room for new traffic while pre-change nonces expire naturally.
    pub(crate) fn resize(&self, global_rps: u32, skew_secs: u64) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(Self::required_capacity(global_rps, skew_secs));
    }

    pub fn with_capacity(capacity: usize) -> Self {
        let cap = capacity.max(1);
        ReplayCache {
            inner: Mutex::new(ReplayCacheInner {
                entries: HashMap::new(),
                expiry_heap: BinaryHeap::new(),
                capacity: cap,
                generation: 0,
                previous_entries: 0,
                previous_limit: 0,
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .capacity()
    }

    /// Checks whether `nonce` is already present and inserts it if not.
    /// Must be called ONLY AFTER HMAC signature verification succeeds.
    pub fn check_and_insert(
        &self,
        instance: &str,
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
                if let Some(&(ts, generation)) = inner.entries.get(&popped_nonce) {
                    if ts != popped_ts {
                        continue;
                    }
                    inner.entries.remove(&popped_nonce);
                    if generation != inner.generation {
                        inner.previous_entries -= 1;
                        if inner.previous_entries == 0 {
                            inner.previous_limit = 0;
                        }
                    }
                }
            } else {
                break;
            }
        }

        // Nonces are scoped per instance: one install cannot burn another
        // install's nonce space (the signature binds instance + nonce).
        let key = format!("{instance}\n{nonce}");
        if inner.entries.contains_key(&key) {
            return Err(ReplayError::Replayed);
        }

        if inner.entries.len() >= inner.capacity() {
            return Err(ReplayError::CacheFull);
        }

        let owned = key;
        let generation = inner.generation;
        inner.entries.insert(owned.clone(), (ts, generation));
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

/// A verified signed-media capability: the instance it was minted for
/// (whose isolated `src/` cache serves it) and the rewritten `/src/*` path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedSrc {
    pub instance: String,
    pub path: String,
}

/// Validates and rewrites `/_signed/{exp}/{instance}/{sig}/src/{rest}`
/// -> `/src/{rest}` for that instance. The legacy instance-less format
/// `/_signed/{exp}/{sig}/src/{rest}` is rejected: its 64-hex signature
/// lands in the instance slot and fails the 32-hex instance check.
pub fn verify_signed_src_path(
    raw_path: &str,
    now_secs: i64,
    primary_secret: &str,
    prev_secret: Option<&str>,
) -> Result<SignedSrc, SignedSrcError> {
    let after_prefix = raw_path
        .strip_prefix("/_signed/")
        .ok_or(SignedSrcError::InvalidFormat)?;
    let (exp_str, after_exp) = after_prefix
        .split_once('/')
        .ok_or(SignedSrcError::InvalidFormat)?;
    let (instance, after_instance) = after_exp
        .split_once('/')
        .ok_or(SignedSrcError::InvalidFormat)?;
    if !is_valid_instance_id(instance) {
        return Err(SignedSrcError::InvalidFormat);
    }
    let (sig_str, target) = after_instance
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
    let msg = signed_src_message(exp_str, instance);
    if !verify_hmac_signature(&msg, &sig_bytes, primary_secret, prev_secret) {
        return Err(SignedSrcError::InvalidSignature);
    }

    if !validate_src_subpath(rest) {
        return Err(SignedSrcError::ForbiddenPath);
    }

    Ok(SignedSrc {
        instance: instance.to_string(),
        path: format!("/src/{rest}"),
    })
}

/// Strict allowlist check for `/src/{rest}` paths.
///
/// Rejects empty paths, `.`, `..`, any dot-prefixed segment, drive/ADS colons,
/// backslashes, NUL bytes, `.key`/`.tmp`/`.part` suffixes, and any extension
/// outside the media allowlist (`jpg|jpeg|png|webp|gif|heic|mp4|m4s|mp3|ts`).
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

    const INST_A: &str = "0123456789abcdef0123456789abcdef";
    const INST_B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn instance_id_format_and_dir_key() {
        assert!(is_valid_instance_id(INST_A));
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",   // 31 chars
            "0123456789abcdef0123456789abcdef0", // 33 chars
            "0123456789ABCDEF0123456789ABCDEF",  // uppercase
            "0123456789abcdef0123456789abcdeg",  // non-hex
            "../0123456789abcdef0123456789ab",   // traversal attempt
        ] {
            assert!(!is_valid_instance_id(bad), "expected invalid: {bad}");
        }
        let key = instance_dir_key(INST_A);
        assert_eq!(key.len(), 32);
        assert_eq!(key, &sha256_hex(INST_A.as_bytes())[..32]);
        assert_ne!(key, instance_dir_key(INST_B));
    }

    #[test]
    fn canonical_string_has_instance_as_seventh_line() {
        let canonical = canonical_request_string(
            "get",
            "/api/v1/books",
            "a=1",
            "1700000000",
            "nonce_0001",
            &sha256_hex(b""),
            INST_A,
        );
        assert_eq!(
            canonical,
            format!(
                "GET\n/api/v1/books\na=1\n1700000000\nnonce_0001\n{}\n{INST_A}",
                sha256_hex(b"")
            )
        );
        assert_eq!(canonical.lines().count(), 7);
    }

    #[test]
    fn replay_cache_scopes_nonces_per_instance() {
        let cache = ReplayCache::with_capacity(4);
        let now = 1_700_000_000;
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_same", now, now, 300),
            Ok(())
        );
        // Same nonce under a different instance is not a replay.
        assert_eq!(
            cache.check_and_insert(INST_B, "nonce_same", now, now, 300),
            Ok(())
        );
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_same", now, now, 300),
            Err(ReplayError::Replayed)
        );
    }

    #[test]
    fn empty_body_sha256_matches_protocol_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn replay_cache_shrink_preserves_nonces_and_reclaims_only_old_slots() {
        let cache = ReplayCache::with_capacity(3);
        let now = 1_700_000_000;
        let skew = 300;
        let insert = |nonce, ts, time| cache.check_and_insert(INST_A, nonce, ts, time, skew);
        for nonce in ["first", "second", "third"] {
            assert_eq!(insert(nonce, now + 1, now), Ok(()));
        }
        cache.inner.lock().unwrap().resize(1);
        assert_eq!(cache.capacity(), 4);
        assert_eq!(insert("first", now, now), Err(ReplayError::Replayed));
        assert_eq!(insert("short", now - 300, now), Ok(()));
        assert_eq!(insert("full", now, now), Err(ReplayError::CacheFull));
        // Expiry of a newer, backdated request must not consume the reserve.
        assert_eq!(insert("new", now + 2, now + 1), Ok(()));
        assert_eq!(cache.capacity(), 4);
        assert_eq!(
            insert("first", now + 1, now + 301),
            Err(ReplayError::Replayed)
        );
        assert_eq!(
            insert("more", now + 302, now + 302),
            Err(ReplayError::CacheFull)
        );
        assert_eq!(cache.capacity(), 1);
        assert_eq!(insert("more", now + 303, now + 303), Ok(()));
    }

    #[test]
    fn replay_cache_repeated_rate_changes_do_not_stack_reserves() {
        let cache = ReplayCache::for_config(500, 300);
        let now = 1_700_000_000;
        cache
            .check_and_insert(INST_A, "issued", now, now, 300)
            .unwrap();
        cache.resize(100, 300);
        assert_eq!(cache.capacity(), MIN_REPLAY_CACHE_CAPACITY + 1);
        cache.resize(100, 300);
        cache.resize(500, 300);
        cache.resize(100, 300);
        assert_eq!(cache.capacity(), MIN_REPLAY_CACHE_CAPACITY + 1);
        assert_eq!(
            cache.check_and_insert(INST_A, "issued", now, now, 300),
            Err(ReplayError::Replayed)
        );
    }

    #[test]
    fn replay_cache_fails_closed_when_full_and_purges_expired() {
        let cache = ReplayCache::with_capacity(2);
        let now = 1_700_000_000;
        let skew = 300;

        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0001", now, now, skew),
            Ok(())
        );
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0001", now, now, skew),
            Err(ReplayError::Replayed)
        );
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0002", now, now, skew),
            Ok(())
        );
        // Unexpired cache is full: must fail closed instead of evicting nonce_0001.
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0003", now, now, skew),
            Err(ReplayError::CacheFull)
        );
        // Existing unexpired nonce must still be rejected as replayed.
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0001", now, now, skew),
            Err(ReplayError::Replayed)
        );

        // Advance time past skew so previous entries expire.
        let later = now + (skew as i64) + 1;
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_0003", later, later, skew),
            Ok(())
        );
    }

    #[test]
    fn replay_cache_rejects_expired_or_future_timestamps_without_inserting() {
        let cache = ReplayCache::with_capacity(4);
        let now = 1_700_000_000;
        let skew = 300;

        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_old", now - 301, now, skew),
            Err(ReplayError::Replayed)
        );
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_future", now + 301, now, skew),
            Err(ReplayError::Replayed)
        );
        // Valid timestamp at the boundary still succeeds and wasn't poisoned.
        assert_eq!(
            cache.check_and_insert(INST_A, "nonce_old", now, now, skew),
            Ok(())
        );
    }

    #[test]
    fn validate_src_subpath_enforces_strict_media_allowlist() {
        for ok in [
            "cover.jpg",
            "manga/12345/01.JPEG",
            "img/a.png",
            "img/b.webp",
            "img/c.heic",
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

        let sig_primary = compute_hmac_hex(primary, &signed_src_message(&exp_str, INST_A));
        let path_primary = format!("/_signed/{exp_str}/{INST_A}/{sig_primary}/src/manga/1.webp");
        assert_eq!(
            verify_signed_src_path(&path_primary, now, primary, Some(prev)),
            Ok(SignedSrc {
                instance: INST_A.to_string(),
                path: "/src/manga/1.webp".to_string(),
            })
        );

        let sig_prev = compute_hmac_hex(prev, &signed_src_message(&exp_str, INST_A));
        let path_prev = format!("/_signed/{exp_str}/{INST_A}/{sig_prev}/src/video/clip.mp4");
        assert_eq!(
            verify_signed_src_path(&path_prev, now, primary, Some(prev)).map(|s| s.path),
            Ok("/src/video/clip.mp4".to_string())
        );

        // Signature minted for INST_A does not verify under INST_B: a signed
        // URL cannot be transplanted into another instance's src cache.
        let transplanted = format!("/_signed/{exp_str}/{INST_B}/{sig_primary}/src/manga/1.webp");
        assert_eq!(
            verify_signed_src_path(&transplanted, now, primary, None),
            Err(SignedSrcError::InvalidSignature)
        );

        // Legacy instance-less format is rejected outright.
        let legacy = format!("/_signed/{exp_str}/{sig_primary}/src/manga/1.webp");
        assert_eq!(
            verify_signed_src_path(&legacy, now, primary, None),
            Err(SignedSrcError::InvalidFormat)
        );

        // Malformed instance segment is rejected.
        let bad_instance = format!("/_signed/{exp_str}/not-an-instance/{sig_primary}/src/a.jpg");
        assert_eq!(
            verify_signed_src_path(&bad_instance, now, primary, None),
            Err(SignedSrcError::InvalidFormat)
        );

        // Non-src route rejected even with valid signature.
        let bad_target = format!("/_signed/{exp_str}/{INST_A}/{sig_primary}/api/v1/health");
        assert_eq!(
            verify_signed_src_path(&bad_target, now, primary, None),
            Err(SignedSrcError::InvalidFormat)
        );

        // Key sidecar rejected with ForbiddenPath.
        let key_path = format!("/_signed/{exp_str}/{INST_A}/{sig_primary}/src/video/clip.mp4.key");
        assert_eq!(
            verify_signed_src_path(&key_path, now, primary, None),
            Err(SignedSrcError::ForbiddenPath)
        );

        // Expired rejected.
        let expired_str = (now - 1).to_string();
        let sig_exp = compute_hmac_hex(primary, &signed_src_message(&expired_str, INST_A));
        let expired_path = format!("/_signed/{expired_str}/{INST_A}/{sig_exp}/src/a.jpg");
        assert_eq!(
            verify_signed_src_path(&expired_path, now, primary, None),
            Err(SignedSrcError::ExpiredOrFuture { server_time: now })
        );

        // Too far in future (> 3600s) rejected.
        let far_str = (now + 3601).to_string();
        let sig_far = compute_hmac_hex(primary, &signed_src_message(&far_str, INST_A));
        let far_path = format!("/_signed/{far_str}/{INST_A}/{sig_far}/src/a.jpg");
        assert_eq!(
            verify_signed_src_path(&far_path, now, primary, None),
            Err(SignedSrcError::ExpiredOrFuture { server_time: now })
        );
    }
}
