//! The manga endpoint.
//!
//! Fetches a manga chapter from a book-aware full endpoint or legacy content
//! API. When the decrypted body carries picInfos + encrypt_key,
//! downloads each image, AES-256-GCM decrypts it, writes it under the runtime
//! src dir and returns the served URLs (or an HTML page when show_html=1).
//!
//! Signed and device-bound. Query params: item_ids (required),
//! api_type ("full"|"batch"), book_id (optional), show_html ("1").

use std::collections::{HashMap, HashSet};

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes::Aes256;
use futures::future::BoxFuture;
use once_cell::sync::Lazy;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::endpoints::base::{
    dragon_read_headers, Upstream, UpstreamMode, UpstreamRequestSpec, UA_WINDOWS_BROWSER,
};
use crate::endpoints::content::build_content_url;
use crate::endpoints::full;
use crate::endpoints::util::{default_val, go_query_escape, user_agent_headers};
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};

mod diagnostics;
mod download;
mod response;

/// mangaMaterialPayload.
#[derive(Debug, Default, Deserialize)]
struct MangaMaterialPayload {
    #[serde(default)]
    materials: Option<HashMap<String, MangaMaterial>>,
    #[serde(default)]
    skeleton: MangaSkeleton,
}

#[derive(Debug, Default, Deserialize)]
struct MangaMaterial {
    #[serde(default, rename = "type")]
    material_type: String,
    #[serde(default)]
    data: MangaMaterialData,
}

#[derive(Debug, Default, Deserialize)]
struct MangaMaterialData {
    #[serde(default, rename = "web_uri")]
    web_uri: String,
    #[serde(default, rename = "encrypt_web_uri")]
    encrypt_web_uri: String,
}

#[derive(Debug, Default, Deserialize)]
struct MangaSkeleton {
    #[serde(default)]
    data: Option<Vec<MangaSkeletonItem>>,
}

#[derive(Debug, Default, Deserialize)]
struct MangaSkeletonItem {
    #[serde(default, rename = "elementInfo")]
    element_info: String,
}

/// A skeleton describes page positions, not a set of unique files. Several
/// positions can intentionally refer to the same image (e.g. a blank page).
fn material_images(payload: MangaMaterialPayload) -> Option<Vec<String>> {
    let materials = payload.materials?;
    let mut urls = Vec::new();
    let mut append = |material: &MangaMaterial| {
        if material.material_type == "img" {
            let data = &material.data;
            let uri = if data.web_uri.trim().is_empty() {
                data.encrypt_web_uri.trim()
            } else {
                data.web_uri.trim()
            };
            if uri.is_empty() {
                return None;
            }
            urls.push(manga_origin_image_url(uri));
        }
        Some(())
    };
    if let Some(order) = payload.skeleton.data.filter(|items| !items.is_empty()) {
        for item in order {
            append(materials.get(&item.element_info)?)?;
        }
    } else {
        let mut keys: Vec<_> = materials.keys().collect();
        keys.sort();
        for key in keys {
            append(&materials[key])?;
        }
    }
    (!urls.is_empty()).then_some(urls)
}

/// mangaOriginImageURL.
fn manga_origin_image_url(uri: &str) -> String {
    if uri.is_empty() {
        return String::new();
    }
    if uri.starts_with("http://") || uri.starts_with("https://") {
        return uri.to_string();
    }
    format!(
        "https://p3-novel.byteimg.com/origin/{}",
        uri.trim_start_matches('/')
    )
}

/// mangaImageHTML.
fn manga_image_html(images: &[String]) -> String {
    let mut b = String::new();
    for (i, image_url) in images.iter().enumerate() {
        b.push_str("<img src=\"");
        b.push_str(&html_escape(image_url));
        b.push_str(
            "\" style=\"max-width: 100%; height: auto; display: block; margin: 0 auto;\" alt=\"图片",
        );
        b.push_str(&i.to_string());
        b.push_str("\">");
    }
    b
}

/// mangaPayload.
#[derive(Debug, Default, Deserialize)]
struct MangaPayload {
    #[serde(default, rename = "encrypt_key")]
    encrypt_key: String,
    #[serde(default, rename = "picInfos")]
    pic_infos: Option<Vec<MangaPicInfo>>,
}

#[derive(Debug, Default, Deserialize)]
struct MangaPicInfo {
    #[serde(default, rename = "picUrl")]
    pic_url: String,
}

/// Parse JSON before unescaping to preserve literal query parameters in
/// signed URLs. Escaped chapter markup needs exactly one decoding pass.
fn chapter_payload(content: &str) -> Option<Value> {
    fn parse(s: &str) -> Option<Value> {
        serde_json::from_str(s.get(s.find('{')?..=s.rfind('}')?)?).ok()
    }
    parse(content).or_else(|| parse(&html_unescape(content)))
}

async fn parse_and_download(ctx: &Ctx, payload: Value, show_html: bool) -> Option<Value> {
    let payload: MangaPayload = serde_json::from_value(payload).ok()?;
    let pic_infos = payload.pic_infos?;
    if payload.encrypt_key.is_empty() || pic_infos.is_empty() {
        return None;
    }
    let key_bytes = match hex::decode(&payload.encrypt_key) {
        Ok(k) if k.len() == 32 => k,
        _ => return None,
    };

    if std::fs::create_dir_all(&ctx.src_dir).is_err() {
        return None;
    }

    let downloaded = download::download_pictures(ctx, &key_bytes, &pic_infos).await;

    let failed: Vec<usize> = downloaded
        .iter()
        .enumerate()
        .filter_map(|(i, page)| page.is_none().then_some(i + 1))
        .collect();
    let mut urls: Vec<String> = Vec::new();
    let mut html = String::new();
    let mut chapter_files = HashSet::new();
    for (i, name) in downloaded.into_iter().flatten() {
        chapter_files.insert(std::path::Path::new(&ctx.src_dir).join(&name));
        let served = format!("/src/{name}");
        urls.push(served.clone());
        if show_html {
            html.push_str("<img src=\"");
            html.push_str(&served);
            html.push_str(
                "\" style=\"max-width: 100%; height: auto; display: block; margin: 0 auto;\" alt=\"图片",
            );
            html.push_str(&i.to_string());
            html.push_str("\">");
        }
    }
    if urls.is_empty() {
        return None;
    }
    // Reused pages can be the oldest cache entries. Protect every URL in
    // this response during its own eviction pass, including cache hits.
    crate::endpoints::video::schedule_prune_src_cache(&ctx.src_dir, chapter_files);
    let mut response = if show_html {
        json!({"content": html})
    } else {
        json!({"images": urls})
    };
    // Keep legacy ordering while allowing new readers to reject incomplete
    // chapters before persisting a shifted page index or an offline copy.
    if !failed.is_empty() {
        response["page_count"] = json!(pic_infos.len());
        response["failed_pages"] = json!(failed);
    }
    Some(response)
}

fn image_file_name(image: &[u8], format: &str) -> String {
    format!("img_{}.{format}", hex::encode(Sha256::digest(image)))
}

fn matches_image(path: &std::path::Path, image: &[u8]) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == image.len() as u64)
        && std::fs::read(path).is_ok_and(|bytes| bytes == image)
}

/// Run the whole atomic write in one blocking job. Cancelling a chapter may
/// drop the join handle but cannot strand a temporary file between awaits.
fn write_image_once(path: &std::path::Path, image: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if matches_image(path, image) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("{}.part", rand::random::<u64>()));
    let mut file = std::fs::File::create_new(&tmp)?;
    let result = file.write_all(image);
    drop(file);
    if let Err(err) = result.and_then(|_| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        if !matches_image(path, image) {
            return Err(err);
        }
    }
    Ok(())
}

/// Keep retries inside the request deadline and the chapter budget. CDN
/// authorization errors must never trigger device retirement or a retry of
/// the same rejected URL. Keep signed URLs out of logs and error responses.
async fn download_image(
    ctx: &Ctx,
    url: &str,
    extra: &std::sync::atomic::AtomicUsize,
) -> Option<Vec<u8>> {
    use crate::upstream::client::{ClientError, UpstreamRequest};
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    let req = UpstreamRequest {
        url: url.to_owned(),
        no_sign: true,
        headers: user_agent_headers(UA_WINDOWS_BROWSER),
        ..Default::default()
    };
    let fetch = || {
        ctx.up
            .do_request_capped(&req, crate::upstream::http::API_BODY_LIMIT_BYTES)
    };
    for delay in [200, 800, 2000] {
        let (message, retry_after) = match fetch().await {
            Ok((bytes, _)) => return Some(bytes),
            Err(ClientError::Transient {
                message,
                retry_after,
            }) => (message, retry_after),
            Err(_) => return None,
        };
        // Keep the original single retry for rate limits and transport errors.
        // Only short-lived gateway failures justify more attempts.
        if delay != 200
            && (!matches!(message.as_str(), "HTTP 502" | "HTTP 503" | "HTTP 504")
                || extra
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                    .is_err())
        {
            return None;
        }
        let wait = Duration::from_millis(delay).max(retry_after.unwrap_or_default());
        if !crate::upstream::budget::retry_pause(wait).await {
            return None;
        }
    }
    fetch().await.ok().map(|(bytes, _)| bytes)
}

/// decryptMangaImage: AES-256-GCM with a 12-byte nonce prefix and a 16-byte tag
/// suffix. The aes-gcm crate is not a dependency, so GCM is implemented
/// directly on top of the aes block cipher (NIST SP 800-38D).
fn decrypt_manga_image(data: &[u8], key: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 28 {
        return Err("image too short".to_string());
    }
    if key.len() != 32 {
        return Err("bad key length".to_string());
    }
    let iv = &data[..12];
    let tag = &data[data.len() - 16..];
    let ct = &data[12..data.len() - 16];

    let cipher = Aes256::new_from_slice(key).map_err(|e| format!("aes key: {e}"))?;

    // H = AES_K(0^128); J0 = IV || 0^31 || 1 (96-bit IV).
    let h = aes256_encrypt_block(&cipher, &[0u8; 16]);
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(iv);
    j0[15] = 1;

    // GHASH over C || pad || len(A)=0 || len(C) (AAD is nil in Go).
    let mut ghash_in = Vec::with_capacity(ct.len() + 32);
    ghash_in.extend_from_slice(ct);
    let pad = (16 - ct.len() % 16) % 16;
    ghash_in.extend(std::iter::repeat_n(0u8, pad));
    let mut len_block = [0u8; 16];
    len_block[8..16].copy_from_slice(&((ct.len() as u64) * 8).to_be_bytes());
    ghash_in.extend_from_slice(&len_block);

    let s = ghash(&h, &ghash_in);
    let ek = aes256_encrypt_block(&cipher, &j0);
    let mut expected = [0u8; 16];
    for i in 0..16 {
        expected[i] = ek[i] ^ s[i];
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= expected[i] ^ tag[i];
    }
    if diff != 0 {
        return Err("gcm: authentication failed".to_string());
    }

    // P = C XOR GCTR_K(inc32(J0), C).
    let mut out = Vec::with_capacity(ct.len());
    let mut counter = j0;
    increment32(&mut counter);
    for chunk in ct.chunks(16) {
        let ks = aes256_encrypt_block(&cipher, &counter);
        for (i, b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
        increment32(&mut counter);
    }
    Ok(out)
}

fn aes256_encrypt_block(cipher: &Aes256, block: &[u8; 16]) -> [u8; 16] {
    let mut b = GenericArray::clone_from_slice(block);
    cipher.encrypt_block(&mut b);
    let mut out = [0u8; 16];
    out.copy_from_slice(&b[..]);
    out
}

/// Go GCM inc32: increments the last 32 bits big-endian, wrapping.
fn increment32(block: &mut [u8; 16]) {
    for i in (12..16).rev() {
        block[i] = block[i].wrapping_add(1);
        if block[i] != 0 {
            break;
        }
    }
}

/// GHASH: Y = (Y ^ X) * H over GF(2^128). data is 16-byte aligned.
fn ghash(h: &[u8; 16], data: &[u8]) -> [u8; 16] {
    let mut y = [0u8; 16];
    for chunk in data.chunks(16) {
        let mut block = [0u8; 16];
        block[..chunk.len()].copy_from_slice(chunk);
        for i in 0..16 {
            y[i] ^= block[i];
        }
        y = gf_mul(&y, h);
    }
    y
}

/// Carry-less multiplication in GF(2^128) with the GCM reduction polynomial.
fn gf_mul(x: &[u8; 16], y: &[u8; 16]) -> [u8; 16] {
    let mut z = [0u8; 16];
    let mut v = *y;
    for i in 0..128 {
        if (x[i / 8] >> (7 - (i % 8))) & 1 == 1 {
            for j in 0..16 {
                z[j] ^= v[j];
            }
        }
        let lsb = v[15] & 1;
        for j in (1..16).rev() {
            v[j] = (v[j] >> 1) | ((v[j - 1] & 1) << 7);
        }
        v[0] >>= 1;
        if lsb == 1 {
            v[0] ^= 0xe1;
        }
    }
    z
}

/// detectImageFormat: prefers the URL extension, else sniffs the magic bytes.
fn detect_image_format(data: &[u8], u: &str) -> String {
    // CDN paths may be extensionless or name a different rendition.
    // Only classify HEVC still-image brands, never generic BMFF or AVIF.
    if data.len() >= 16 && &data[4..8] == b"ftyp" {
        let size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
        if (16..=data.len()).contains(&size) && matches!(&data[8..12], b"heic" | b"heix") {
            return "heic".to_string();
        }
    }
    let path = url_path(u);
    let ext_raw = go_path_ext(&path);
    let ext = ext_raw.strip_prefix('.').unwrap_or("").to_lowercase();
    match ext.as_str() {
        // "jpeg" folds into "jpg" (what sniffing already yields) so one image
        // cannot land under two extensions.
        "jpg" | "jpeg" => return "jpg".to_string(),
        "png" | "gif" | "webp" => return ext,
        _ => {}
    }
    if data.len() >= 3 && data[0] == 0xFF && data[1] == 0xD8 && data[2] == 0xFF {
        return "jpg".to_string();
    }
    if data.len() >= 4 && data[0] == 0x89 && &data[1..4] == b"PNG" {
        return "png".to_string();
    }
    if data.len() >= 4 && &data[..4] == b"GIF8" {
        return "gif".to_string();
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return "webp".to_string();
    }
    "png".to_string()
}

/// Go url.Parse(...).Path: the decoded path, or (for relative references that
/// Go accepts but the url crate rejects) the part before any query/fragment.
fn url_path(u: &str) -> String {
    match url::Url::parse(u) {
        Ok(parsed) => percent_encoding::percent_decode_str(parsed.path())
            .decode_utf8_lossy()
            .into_owned(),
        Err(_) => {
            let mut s = u;
            if let Some(idx) = s.find(['?', '#']) {
                s = &s[..idx];
            }
            percent_encoding::percent_decode_str(s)
                .decode_utf8_lossy()
                .into_owned()
        }
    }
}

/// Go path.Ext.
fn go_path_ext(path: &str) -> &str {
    let b = path.as_bytes();
    let mut i = b.len() as isize - 1;
    while i >= 0 {
        if b[i as usize] == b'/' {
            break;
        }
        if b[i as usize] == b'.' {
            return &path[i as usize..];
        }
        i -= 1;
    }
    ""
}

/// Go html.EscapeString.
fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '\'' => out.push_str("&#39;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&#34;"),
            _ => out.push(c),
        }
    }
    out
}

/// Go html.UnescapeString (attribute=false): decodes the full HTML5 named and
/// numeric character references; unknown references are left untouched.
fn html_unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut last = 0usize;
    while i < b.len() {
        if b[i] != b'&' {
            i += 1;
            continue;
        }
        if let Some((consumed, decoded)) = decode_entity(&s[i..]) {
            out.push_str(&s[last..i]);
            out.push_str(&decoded);
            i += consumed;
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&s[last..]);
    out
}

/// Go's unescapeEntity (attribute=false), returning the number of bytes
/// consumed and the replacement text. None means "leave the & alone".
fn decode_entity(rest: &str) -> Option<(usize, String)> {
    const LONGEST_ENTITY_WITHOUT_SEMICOLON: usize = 6;

    let b = rest.as_bytes();
    if b.len() <= 1 || b[0] != b'&' {
        return None;
    }

    if b[1] == b'#' {
        if b.len() <= 3 {
            return None;
        }
        let mut i = 2usize;
        let hex = b[i] == b'x' || b[i] == b'X';
        if hex {
            i += 1;
        }
        let mut x: u32 = 0;
        while i < b.len() {
            let c = b[i];
            i += 1;
            if hex {
                if c.is_ascii_digit() {
                    x = x.wrapping_mul(16).wrapping_add((c - b'0') as u32);
                    continue;
                }
                if (b'a'..=b'f').contains(&c) {
                    x = x.wrapping_mul(16).wrapping_add((c - b'a' + 10) as u32);
                    continue;
                }
                if (b'A'..=b'F').contains(&c) {
                    x = x.wrapping_mul(16).wrapping_add((c - b'A' + 10) as u32);
                    continue;
                }
            } else if c.is_ascii_digit() {
                x = x.wrapping_mul(10).wrapping_add((c - b'0') as u32);
                continue;
            }
            if c != b';' {
                i -= 1;
            }
            break;
        }
        if i <= 3 {
            return None;
        }
        let ch = if (0x80..=0x9f).contains(&x) {
            WINDOWS_1252[(x - 0x80) as usize]
        } else if x == 0 || (0xd800..=0xdfff).contains(&x) || x > 0x10ffff {
            '\u{fffd}'
        } else {
            char::from_u32(x).unwrap_or('\u{fffd}')
        };
        return Some((i, ch.to_string()));
    }

    // Consume the maximum alphanumeric run (plus a trailing ';').
    let mut i = 1usize;
    while i < b.len() {
        let c = b[i];
        i += 1;
        if c.is_ascii_alphanumeric() {
            continue;
        }
        if c != b';' {
            i -= 1;
        }
        break;
    }

    let entity_name = &rest[1..i];
    if !entity_name.is_empty() {
        if let Some(v) = NAMED_ENTITIES.get(entity_name) {
            return Some((i, v.clone()));
        }
        let mut max_len = entity_name.len().saturating_sub(1);
        if max_len > LONGEST_ENTITY_WITHOUT_SEMICOLON {
            max_len = LONGEST_ENTITY_WITHOUT_SEMICOLON;
        }
        let mut j = max_len;
        while j > 1 {
            if let Some(v) = NAMED_ENTITIES.get(&entity_name[..j]) {
                return Some((j + 1, v.clone()));
            }
            j -= 1;
        }
    }
    None
}

/// Windows-1252 replacements Go applies to numeric references in 0x80..=0x9F.
const WINDOWS_1252: [char; 32] = [
    '\u{20ac}', '\u{0081}', '\u{201a}', '\u{0192}', '\u{201e}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02c6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008d}', '\u{017d}', '\u{008f}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201c}', '\u{201d}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02dc}', '\u{2122}', '\u{0161}', '\u{203a}', '\u{0153}', '\u{009d}', '\u{017e}', '\u{0178}',
];

/// Named HTML5 entities, extracted verbatim from Go's src/html/entity.go (the
/// table behind html.UnescapeString): one reference per line as
/// <name> <hex codepoint>[ <hex codepoint>].
/// Zlib-compressed, base64-encoded Go `html/entity.go` HTML5 entity table.
const ENTITY_DATA_ZLIB_B64: &str = concat!(
    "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",
    "XNkj",
);

static NAMED_ENTITIES: Lazy<HashMap<String, String>> = Lazy::new(|| {
    use base64::Engine as _;
    use std::io::Read as _;
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(ENTITY_DATA_ZLIB_B64)
        .expect("entity table base64");
    let mut raw = String::new();
    flate2::read::ZlibDecoder::new(compressed.as_slice())
        .read_to_string(&mut raw)
        .expect("entity table zlib");
    let mut map = HashMap::with_capacity(2300);
    for line in raw.lines() {
        let mut parts = line.split(' ');
        let Some(key) = parts.next().filter(|k| !k.is_empty()) else {
            continue;
        };
        let value: String = parts
            .filter_map(|p| u32::from_str_radix(p, 16).ok().and_then(char::from_u32))
            .collect();
        map.insert(key.to_string(), value);
    }
    map
});

fn chapter_url(item_id: &str, book_id: &str, api_type: &str) -> String {
    let item = go_query_escape(item_id);
    if book_id.is_empty() {
        return build_content_url(&item, api_type);
    }
    if api_type != "full" {
        let book = go_query_escape(book_id);
        return build_content_url(&item, api_type).replacen(
            "&book_id=0&",
            &format!("&book_id={book}&"),
            1,
        );
    }
    let base = super::book::comic_url(
        "/reading/reader/full/v",
        book_id,
        &[
            ("req_type", "0"),
            ("unlock_mode", "0"),
            ("key_register_ts", "0"),
        ],
    );
    format!("{base}&item_id={item}")
}

async fn chapter_images(
    ctx: &Ctx,
    content: &str,
    item_id: &str,
    book_id: &mut String,
    show_html: bool,
) -> ApiResult<Option<Value>> {
    // The only explicit itemId may be inside the chapter itself. Validate
    // it before issuing any image requests or writing to the image cache.
    if let Some(payload) = chapter_payload(content) {
        response::check_item(&payload, item_id, book_id)?;
        // A legacy material chapter can also contain an empty picture list.
        // Never substitute a shorter material list for a failed download.
        if payload
            .get("picInfos")
            .is_some_and(|v| !v.is_null() && !v.as_array().is_some_and(Vec::is_empty))
        {
            return Ok(parse_and_download(ctx, payload, show_html).await);
        }
        if payload.get("materials").is_some() {
            let images = serde_json::from_value(payload)
                .ok()
                .and_then(material_images);
            return Ok(images.map(|images| {
                if show_html {
                    json!({"content": manga_image_html(&images)})
                } else {
                    json!({"images": images})
                }
            }));
        }
    }
    // Preserve legacy HTML chapters but never expose a failed picture payload.
    if !content.contains("picInfos") && content.to_ascii_lowercase().contains("<img") {
        return Ok(Some(json!({"content": content})));
    }
    Ok(None)
}

async fn fallback_from_full_chapter(
    ctx: &Ctx,
    item_id: &str,
    book_id: &mut String,
    show_html: bool,
    failure: ApiError,
    trace: u64,
) -> ApiResult<Value> {
    if book_id.is_empty() {
        log::info!("manga trace request={trace} stage=fallback outcome=skipped_no_book");
        return Err(failure);
    }
    let mut bytes = None;
    let result = async {
        let (raw, cm) = full::request_chapters(ctx, book_id, &[item_id.to_string()])
            .await
            .map_err(response::chapter_error)?;
        bytes = Some(raw.len());
        let Some(mut item) = response::fallback(response::parse(&raw)?, item_id, book_id)? else {
            log::info!(
                "manga trace request={trace} stage=fallback http=200 bytes={} outcome=missing_item",
                raw.len()
            );
            return Ok(None);
        };
        drop(raw);
        let fields = item
            .as_object_mut()
            .ok_or_else(|| ApiError::internal("manga chapter: invalid response"))?;
        full::decrypt_full_item_content(item_id, fields, &cm, "", &full::ContentFormat::Manga)
            .await;
        let content = item["content"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| ApiError::internal("manga chapter: missing content"))?;
        let images = chapter_images(ctx, content, item_id, book_id, show_html)
            .await?
            .ok_or_else(|| ApiError::internal("manga images: no usable pages"))?;
        Ok(Some(images))
    }
    .await;
    if !matches!(result, Ok(None)) {
        diagnostics::record(trace, "fallback", bytes, result.as_ref().err());
    }
    // Both book endpoints can return HTTP 200 with no chapter at all.
    // Only then try the image-capable reader already used by content.
    // Never route around a refusal, missing identity or transport failure.
    if failure.message() == "manga chapter: empty response"
        && bytes.is_some()
        && result
            .as_ref()
            .is_err_and(|e| e.message() == "manga chapter: empty response")
    {
        let reader = async {
            let root = super::dhcontent::fetch_novel_reader_content(ctx, item_id)
                .await
                .map_err(|err| {
                    response::http_refusal(err.message())
                        .unwrap_or_else(|| ApiError::internal("manga chapter: reader unavailable"))
                })?;
            let item = response::primary(&root, item_id, book_id)?;
            let content = item["content"].as_str().ok_or_else(|| failure.clone())?;
            // Reader also serves prose. Only accept a structured comic chapter.
            let payload = chapter_payload(content).ok_or_else(|| failure.clone())?;
            response::check_item(&payload, item_id, book_id)?;
            let pages = parse_and_download(ctx, payload, show_html)
                .await
                .ok_or_else(|| ApiError::internal("manga images: no usable pages"))?;
            if let Some(missing) = pages["failed_pages"].as_array() {
                log::warn!(
                    "manga trace request={trace} stage=reader missing_pages={}",
                    missing.len()
                );
            }
            Ok(pages)
        }
        .await;
        if !matches!(&reader, Ok(pages) if pages["failed_pages"].is_array()) {
            diagnostics::record(trace, "reader", None, reader.as_ref().err());
        }
        return reader;
    }
    result?.ok_or(failure)
}

fn handle<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let item_id = params.get_str("item_ids");
        if item_id.is_empty() {
            return Err(ApiError::BadRequest("缺少item_ids参数".to_string()));
        }
        let show_html = params.get_str("show_html") == "1";
        let api_type = default_val(&params.get_str("api_type"), "full");
        let mut book_id = params.get_str("book_id");
        let trace = diagnostics::next();
        let mut headers = dragon_read_headers();
        if !book_id.is_empty() && api_type == "full" {
            // Match the comic metadata endpoint's JSON media type. This
            // parser cannot consume protobuf, so do not advertise it.
            headers.push(("Accept".into(), "application/json; charset=utf-8".into()));
        }
        let ready = ctx.pool.ready_count().await;
        log::info!(
            "manga trace request={trace} stage=start has_book={} ready={ready}",
            !book_id.is_empty()
        );
        let primary = Upstream::new(ctx.up.clone())
            .raw_with_device(&UpstreamRequestSpec {
                mode: UpstreamMode::DeviceSigned,
                raw_url: Some(chapter_url(&item_id, &book_id, &api_type)),
                headers,
                ..Default::default()
            })
            .await;
        let mut bytes = None;
        let result = async {
            let (raw, dev) = primary.map_err(response::chapter_error)?;
            bytes = Some(raw.len());
            // Only a missing route or unusable chapter may try the batch
            // endpoint. Never retry business refusals or identity mismatches.
            let parsed = response::parse(&raw);
            drop(raw);
            let root = parsed?;
            let item = response::primary(&root, &item_id, &mut book_id)?;
            let encoded = item["content"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| ApiError::internal("manga chapter: missing content"))?;
            let plain = crate::crypto::decrypt_upstream(encoded.trim(), &dev.secret_key)
                .map_err(|_| ApiError::internal("manga chapter: unreadable content"))?;
            let pages = chapter_images(
                ctx,
                &String::from_utf8_lossy(&plain),
                &item_id,
                &mut book_id,
                show_html,
            )
            .await?;
            pages.ok_or_else(|| ApiError::internal("manga images: no usable pages"))
        }
        .await;
        diagnostics::record(trace, "primary", bytes, result.as_ref().err());
        match result {
            Err(err)
                if matches!(
                    err.message(),
                    "HTTP 404"
                        | "manga chapter: empty response"
                        | "manga chapter: invalid response"
                        | "manga chapter: unreadable content"
                        | "manga chapter: missing content"
                        | "manga images: no usable pages"
                ) =>
            {
                fallback_from_full_chapter(ctx, &item_id, &mut book_id, show_html, err, trace).await
            }
            other => other,
        }
    })
}

pub fn register(s: &mut Server) {
    s.add_route("manga", handle);
}

#[cfg(test)]
mod manga_image_fixture {
    //! Offline contract for image decryption, format detection and file naming.
    //!
    //! The expected values come from `rust/testdata/manga_image_fixture.json`,
    //! produced by the offline fixture generator (AES-256-GCM in the
    //! upstream wire layout plus a round-trip and a tamper check).

    use super::*;
    use base64::Engine as _;
    use serde_json::Value;

    const FIXTURE: &str = include_str!("../../testdata/manga_image_fixture.json");

    #[test]
    fn failed_cache_commit_cleans_up_temporary_page() {
        let dir = std::env::temp_dir().join(format!("comic-write-{}", rand::random::<u64>()));
        let path = dir.join("img_page.jpg");
        std::fs::create_dir_all(&path).unwrap();
        assert!(write_image_once(&path, b"page").is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir(&path).unwrap();
        write_image_once(&path, b"page").unwrap();
        assert!(matches_image(&path, b"page"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn material_pages_preserve_positions_and_reject_gaps() {
        let mut chapter = json!({
            "materials": {
                "a": {"type":"img","data":{"web_uri":"a?x=1&copy;=2"}},
                "b": {"type":"img","data":{"web_uri":"b"}},
                "text": {"type":"txt"}
            },
            "skeleton":{"data":[{"elementInfo":"a"},{"elementInfo":"text"},
                {"elementInfo":"b"},{"elementInfo":"a"}]}
        });
        let parse = |chapter: &Value| {
            material_images(
                serde_json::from_value(chapter_payload(&chapter.to_string()).unwrap()).unwrap(),
            )
        };
        let a = manga_origin_image_url("a?x=1&copy;=2");
        assert_eq!(
            parse(&chapter).unwrap(),
            [a.clone(), manga_origin_image_url("b"), a]
        );
        chapter["materials"]["b"]["data"]["web_uri"] = json!(" ");
        assert!(parse(&chapter).is_none());
        chapter["materials"].as_object_mut().unwrap().remove("b");
        assert!(parse(&chapter).is_none());
    }

    #[test]
    fn chapter_reader_keeps_ids_out_of_the_signed_query_template() {
        let url = chapter_url("2&item_id=1", "23&req_type=1", "full");
        assert!(
            url.starts_with("https://api5-normal-sinfonlinec.fqnovel.com/reading/reader/full/v?")
        );
        assert!(url.contains("&device_id={device_id}&"));
        assert!(url.ends_with("&book_id=23%26req_type%3D1&item_id=2%26item_id%3D1"));
        assert!(chapter_url("{device_id}", "{cdid}", "full")
            .ends_with("&book_id=%7Bcdid%7D&item_id=%7Bdevice_id%7D"));
    }

    fn fixture() -> Value {
        serde_json::from_str(FIXTURE).expect("manga_image_fixture.json")
    }

    fn decode(f: &Value, key: &str) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .decode(f[key].as_str().expect(key))
            .expect("base64 fixture")
    }

    #[test]
    fn decrypts_a_go_generated_gcm_payload() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let key = hex::decode(f["key_hex"].as_str().unwrap()).unwrap();
        let wire = decode(f, "wire_b64");
        let expected = hex::decode(f["plain_hex"].as_str().unwrap()).unwrap();

        let plain = decrypt_manga_image(&wire, &key).expect("decrypt");
        assert_eq!(
            plain, expected,
            "Go-generated ciphertext must decrypt byte for byte"
        );
    }

    #[test]
    fn decrypts_the_go_generated_large_payload() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let key = hex::decode(f["key_hex"].as_str().unwrap()).unwrap();
        let wire = decode(f, "large_wire_b64");
        let expected = hex::decode(f["large_plain_hex"].as_str().unwrap()).unwrap();
        let plain = decrypt_manga_image(&wire, &key).expect("large payload decrypt");
        assert_eq!(plain.len(), expected.len(), "length");
        assert_eq!(plain, expected, "byte for byte");
    }

    #[test]
    fn a_tampered_payload_fails_authentication() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let key = hex::decode(f["key_hex"].as_str().unwrap()).unwrap();
        let tampered = decode(f, "tampered_b64");
        assert!(
            decrypt_manga_image(&tampered, &key).is_err(),
            "a corrupted tag must not be published as an image"
        );
    }

    #[test]
    fn a_short_payload_is_rejected() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let key = hex::decode(f["key_hex"].as_str().unwrap()).unwrap();
        assert!(decrypt_manga_image(&[0u8; 27], &key).is_err());
    }

    #[test]
    fn hevc_still_images_without_an_extension_keep_their_mime() {
        let header = b"\0\0\0\x10ftypheic\0\0\0\0";
        assert_eq!(detect_image_format(header, "/page"), "heic");
        assert_eq!(detect_image_format(header, "/page.jpg"), "heic");
        assert_eq!(
            crate::dispatch::mime_for(std::path::Path::new("page.heic")),
            "image/heic"
        );
        assert_ne!(detect_image_format(&header[..12], "/page"), "heic");
        assert_ne!(
            detect_image_format(b"\0\0\0\x10ftypavif\0\0\0\0", "/page"),
            "heic"
        );
    }

    #[test]
    fn detects_the_format_from_the_url_then_from_the_magic_bytes() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let plain = hex::decode(f["plain_hex"].as_str().unwrap()).unwrap();

        // The URL extension wins, matching the reference implementation.
        assert_eq!(
            detect_image_format(&plain, f["url_png"].as_str().unwrap()),
            "png"
        );
        assert_eq!(
            detect_image_format(&plain, f["url_with_query"].as_str().unwrap()),
            "jpg"
        );
        // Without a usable extension the magic bytes decide.
        assert_eq!(detect_image_format(&plain, "https://cdn/x"), "png");
        let jpeg = [0xFFu8, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        assert_eq!(detect_image_format(&jpeg, "https://cdn/x"), "jpg");
        let gif = b"GIF89a....";
        assert_eq!(detect_image_format(gif, "https://cdn/x"), "gif");
        // The reference implementation falls back to "png" when nothing matches the magic
        // bytes either (see detectImageFormat's final return).
        assert_eq!(detect_image_format(&[0u8; 4], "https://cdn/x"), "png");
    }

    #[test]
    fn image_names_depend_on_content_and_contain_no_url_path() {
        let fixture = fixture();
        let f = &fixture["manga_image"];
        let plain = hex::decode(f["large_plain_hex"].as_str().unwrap()).unwrap();
        let name = image_file_name(&plain, "png");
        assert!(name.starts_with("img_"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), 4 + 64 + 4);
        assert_eq!(name, image_file_name(&plain, "png"));
        let mut other = plain;
        other[100] ^= 1;
        assert_ne!(name, image_file_name(&other, "png"));
        assert_ne!(name, image_file_name(&other, "jpg"));
    }
}
