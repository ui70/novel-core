//! Unified ISO BMFF / Common Encryption (AES-CTR) indexer and streaming decryptor.
//!
//! Used by both `/src/*` range-decrypted video cache serving (`endpoints::video`,
//! `dispatch`, `server`) and the desktop/iOS loopback player (`desktop_media`).

use std::collections::HashMap;

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockEncrypt, KeyInit};

#[derive(Clone, Copy)]
pub(crate) struct Mp4Box {
    pub(crate) off: usize,
    pub(crate) size: usize,
    pub(crate) header: usize,
    pub(crate) typ: [u8; 4],
}

/// A length-preserving header rewrite (`encv`/`enca` -> original codec,
/// `sinf`/`pssh` -> `free`), expressed as replacement bytes at an absolute file offset.
#[derive(Debug, Clone)]
pub struct CencPatch {
    pub off: u64,
    pub bytes: Vec<u8>,
}

/// One encrypted byte run inside a sample. `base` is the number of encrypted
/// bytes preceding this run within the same sample (CENC CTR keystream is
/// continuous across encrypted subsample runs).
#[derive(Debug, Clone)]
pub struct CencEncRange {
    pub off: u64,
    pub size: u64,
    pub counter0: [u8; 16],
    pub base: u64,
}

#[derive(Debug, Clone, Default)]
pub struct CencIndex {
    /// Sorted by `off`.
    pub patches: Vec<CencPatch>,
    /// Sorted by `off`; ranges never overlap in a well-formed file.
    pub ranges: Vec<CencEncRange>,
}

pub(crate) const MAX_STSZ_SAMPLES: usize = 10_000_000;

fn u16_be(data: &[u8], off: usize) -> u16 {
    data.get(off..off + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .unwrap_or(0)
}

fn u32_be(data: &[u8], off: usize) -> u32 {
    data.get(off..off + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .unwrap_or(0)
}

fn u64_be(data: &[u8], off: usize) -> u64 {
    data.get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map(u64::from_be_bytes)
        .unwrap_or(0)
}

fn iter_boxes(data: &[u8], start: usize, end: usize) -> Vec<Mp4Box> {
    let end = end.min(data.len());
    let mut boxes = Vec::new();
    let mut off = start;
    while off + 8 <= end {
        let mut size = u32_be(data, off) as usize;
        let typ: [u8; 4] = data[off + 4..off + 8].try_into().unwrap();
        let mut header = 8usize;
        if size == 1 {
            if off + 16 > end {
                break;
            }
            let size64 = u64_be(data, off + 8);
            if size64 > isize::MAX as u64 {
                break;
            }
            size = size64 as usize;
            header = 16;
        } else if size == 0 {
            size = end - off;
        }
        if size < header || off + size > end {
            break;
        }
        boxes.push(Mp4Box {
            off,
            size,
            header,
            typ,
        });
        off += size;
    }
    boxes
}

fn box_children_start(typ: &[u8; 4], off: usize, header: usize) -> Option<usize> {
    match typ {
        b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" | b"dinf" | b"edts" | b"udta" => {
            Some(off + header)
        }
        b"stsd" => Some(off + header + 8),
        b"encv" | b"avc1" | b"hvc1" | b"hev1" => Some(off + header + 78),
        b"enca" | b"mp4a" => Some(off + header + 28),
        _ => None,
    }
}

fn walk_boxes(
    data: &[u8],
    child_start: usize,
    child_end: usize,
    found: &mut HashMap<[u8; 4], Vec<Mp4Box>>,
) {
    for b in iter_boxes(data, child_start, child_end) {
        found.entry(b.typ).or_default().push(b);
        if let Some(nested) = box_children_start(&b.typ, b.off, b.header) {
            if nested < b.off + b.size {
                walk_boxes(data, nested, b.off + b.size, found);
            }
        }
    }
}

fn mp4_track_boxes(data: &[u8]) -> Vec<HashMap<[u8; 4], Vec<Mp4Box>>> {
    let mut tracks = Vec::new();
    for b in iter_boxes(data, 0, data.len()) {
        if b.typ != *b"moov" {
            continue;
        }
        for child in iter_boxes(data, b.off + b.header, b.off + b.size) {
            if child.typ == *b"trak" {
                let mut found = HashMap::new();
                walk_boxes(
                    data,
                    child.off + child.header,
                    child.off + child.size,
                    &mut found,
                );
                tracks.push(found);
            }
        }
    }
    tracks
}

pub(crate) fn mp4_needs_cenc_decrypt(data: &[u8]) -> bool {
    mp4_track_boxes(data).iter().any(|boxes| {
        boxes.get(b"encv").is_some_and(|v| !v.is_empty())
            || boxes.get(b"enca").is_some_and(|v| !v.is_empty())
    })
}

fn sample_entry_format(data: &[u8], entry: &Mp4Box) -> Option<[u8; 4]> {
    let child_start = box_children_start(&entry.typ, entry.off, entry.header)?;
    for child in iter_boxes(data, child_start, entry.off + entry.size) {
        if child.typ != *b"sinf" {
            continue;
        }
        for grand in iter_boxes(data, child.off + child.header, child.off + child.size) {
            if grand.typ != *b"frma" || grand.off + 12 > data.len() {
                continue;
            }
            let format: [u8; 4] = data[grand.off + 8..grand.off + 12].try_into().unwrap();
            if format.iter().all(|b| (0x20..=0x7e).contains(b)) {
                return Some(format);
            }
        }
    }
    None
}

fn collect_sample_entry_patches(
    data: &[u8],
    boxes: &HashMap<[u8; 4], Vec<Mp4Box>>,
    base_off: u64,
    out: &mut Vec<CencPatch>,
) {
    for (typ, fallback) in [(b"encv", b"hvc1"), (b"enca", b"mp4a")] {
        let Some(list) = boxes.get(typ) else {
            continue;
        };
        for b in list {
            if b.off + 8 <= data.len() {
                let replacement = sample_entry_format(data, b).unwrap_or(*fallback);
                out.push(CencPatch {
                    off: base_off + (b.off + 4) as u64,
                    bytes: replacement.to_vec(),
                });
            }
            let Some(child_start) = box_children_start(typ, b.off, b.header) else {
                continue;
            };
            for child in iter_boxes(data, child_start, b.off + b.size) {
                if child.typ == *b"sinf" {
                    let mut header = Vec::with_capacity(8);
                    header.extend_from_slice(&8u32.to_be_bytes());
                    header.extend_from_slice(b"free");
                    out.push(CencPatch {
                        off: base_off + child.off as u64,
                        bytes: header,
                    });
                    let start = child.off + 8;
                    let end = (child.off + child.size).min(data.len());
                    if start < end {
                        out.push(CencPatch {
                            off: base_off + start as u64,
                            bytes: vec![0u8; end - start],
                        });
                    }
                    break;
                }
            }
        }
    }
}

pub(crate) fn build_cenc_index(
    data: &[u8],
    base_off: u64,
    file_len: u64,
) -> Result<Option<CencIndex>, String> {
    let mut index = CencIndex::default();
    let mut any_encrypted_entry = false;
    for boxes in mp4_track_boxes(data) {
        if boxes.get(b"encv").is_some_and(|v| !v.is_empty())
            || boxes.get(b"enca").is_some_and(|v| !v.is_empty())
        {
            any_encrypted_entry = true;
        }
        collect_sample_entry_patches(data, &boxes, base_off, &mut index.patches);
        let Some(senc_box) = boxes.get(b"senc").and_then(|v| v.first()) else {
            continue;
        };
        let Some(stsz_box) = boxes.get(b"stsz").and_then(|v| v.first()) else {
            continue;
        };
        let Some(stsc_box) = boxes.get(b"stsc").and_then(|v| v.first()) else {
            continue;
        };
        let Some(chunk_box) = boxes
            .get(b"stco")
            .and_then(|v| v.first())
            .or_else(|| boxes.get(b"co64").and_then(|v| v.first()))
        else {
            continue;
        };

        let sample_sizes = parse_stsz(data, *stsz_box);
        let chunk_offsets = parse_chunk_offsets(data, *chunk_box);
        let stsc_entries = parse_stsc(data, *stsc_box);
        let samples = sample_offsets(&stsc_entries, &chunk_offsets, &sample_sizes);
        let iv_size = match track_iv_size(data, &boxes) {
            0 => 8,
            n => n,
        };
        let senc_entries = parse_senc(data, *senc_box, iv_size);
        for (sample, entry) in samples.iter().zip(&senc_entries) {
            if sample.size == 0 {
                continue;
            }
            let needs_keystream =
                entry.subsamples.is_empty() || entry.subsamples.iter().any(|s| s.encrypted > 0);
            if needs_keystream && entry.iv.len() != 8 && entry.iv.len() != 16 {
                return Err(format!("unsupported CENC IV size: {}", entry.iv.len()));
            }
            let mut counter0 = [0u8; 16];
            let n = entry.iv.len().min(16);
            counter0[..n].copy_from_slice(&entry.iv[..n]);
            let mut base: u64 = 0;
            if !entry.subsamples.is_empty() {
                let mut pos = sample.off;
                for sub in &entry.subsamples {
                    pos += sub.clear;
                    if sub.encrypted > 0 {
                        let (off, size) = (pos as u64, sub.encrypted as u64);
                        if off + size <= file_len {
                            index.ranges.push(CencEncRange {
                                off,
                                size,
                                counter0,
                                base,
                            });
                            base += size;
                        }
                    }
                    pos += sub.encrypted;
                }
            } else {
                let (off, size) = (sample.off as u64, sample.size as u64);
                if off + size <= file_len {
                    index.ranges.push(CencEncRange {
                        off,
                        size,
                        counter0,
                        base: 0,
                    });
                }
            }
        }
    }
    if !any_encrypted_entry {
        return Ok(None);
    }
    index.patches.sort_by_key(|p| p.off);
    index.ranges.sort_by_key(|r| r.off);
    Ok(Some(index))
}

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

enum AesCipher {
    Aes128(aes::Aes128),
    Aes192(aes::Aes192),
    Aes256(aes::Aes256),
}

impl AesCipher {
    fn new(key: &[u8]) -> Result<Self, String> {
        match key.len() {
            16 => aes::Aes128::new_from_slice(key)
                .map(Self::Aes128)
                .map_err(|_| "invalid AES key".to_string()),
            24 => aes::Aes192::new_from_slice(key)
                .map(Self::Aes192)
                .map_err(|_| "invalid AES key".to_string()),
            32 => aes::Aes256::new_from_slice(key)
                .map(Self::Aes256)
                .map_err(|_| "invalid AES key".to_string()),
            _ => Err("invalid CENC content key length".to_string()),
        }
    }

    fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut b = GenericArray::clone_from_slice(block);
        match self {
            Self::Aes128(c) => c.encrypt_block(&mut b),
            Self::Aes192(c) => c.encrypt_block(&mut b),
            Self::Aes256(c) => c.encrypt_block(&mut b),
        }
        let mut out = [0u8; 16];
        out.copy_from_slice(&b);
        out
    }
}

/// Applies header patches and AES-CTR sample decryption for `buf` at `buf_off`.
pub(crate) fn apply_cenc_index(
    buf: &mut [u8],
    buf_off: u64,
    index: &CencIndex,
    content_key: &[u8],
) -> Result<(), String> {
    let cipher = AesCipher::new(content_key)?;
    let buf_start = buf_off;
    let buf_end = buf_off + buf.len() as u64;
    for patch in &index.patches {
        if patch.off >= buf_end {
            break;
        }
        let patch_end = patch.off + patch.bytes.len() as u64;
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
        let e = (range.off + range.size).min(buf_end);
        if s >= e {
            continue;
        }
        let mut stream_pos = range.base + (s - range.off);
        let mut pos = s;
        while pos < e {
            let counter = ctr_counter_plus(&range.counter0, stream_pos / 16);
            let keystream = cipher.encrypt_block(&counter);
            let block_off = (stream_pos % 16) as usize;
            let take = (16 - block_off).min((e - pos) as usize);
            let dst = (pos - buf_start) as usize;
            for i in 0..take {
                buf[dst + i] ^= keystream[block_off + i];
            }
            pos += take as u64;
            stream_pos += take as u64;
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn decrypt_cenc_mp4(data: &mut [u8], content_key: &[u8]) -> Result<(), String> {
    let _ = AesCipher::new(content_key)?;
    let Some(index) = build_cenc_index(data, 0, data.len() as u64)? else {
        return Ok(());
    };
    apply_cenc_index(data, 0, &index, content_key)
}

pub(crate) fn parse_stsz(data: &[u8], b: Mp4Box) -> Vec<usize> {
    let mut p = b.off + 12;
    if p + 8 > data.len() {
        return Vec::new();
    }
    let sample_size = u32_be(data, p) as usize;
    let sample_count = u32_be(data, p + 4) as usize;
    p += 8;
    if sample_size != 0 {
        if sample_count > MAX_STSZ_SAMPLES {
            return Vec::new();
        }
        return match sample_count.checked_mul(sample_size) {
            Some(total) if total <= data.len() => vec![sample_size; sample_count],
            _ => Vec::new(),
        };
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < sample_count && p + i * 4 + 4 <= data.len() {
        out.push(u32_be(data, p + i * 4) as usize);
        i += 1;
    }
    out
}

fn parse_chunk_offsets(data: &[u8], b: Mp4Box) -> Vec<usize> {
    let mut p = b.off + 12;
    if p + 4 > data.len() {
        return Vec::new();
    }
    let entry_count = u32_be(data, p) as usize;
    p += 4;
    let width = if b.typ == *b"co64" { 8 } else { 4 };
    let mut out = Vec::new();
    let mut i = 0;
    while i < entry_count && p + i * width + width <= data.len() {
        let v = if width == 8 {
            u64_be(data, p + i * 8) as usize
        } else {
            u32_be(data, p + i * 4) as usize
        };
        out.push(v);
        i += 1;
    }
    out
}

#[derive(Clone, Copy)]
struct StscEntry {
    first_chunk: usize,
    samples_per_chunk: usize,
}

fn parse_stsc(data: &[u8], b: Mp4Box) -> Vec<StscEntry> {
    let mut p = b.off + 12;
    if p + 4 > data.len() {
        return Vec::new();
    }
    let entry_count = u32_be(data, p) as usize;
    p += 4;
    let mut out = Vec::new();
    let mut i = 0;
    while i < entry_count && p + i * 12 + 12 <= data.len() {
        out.push(StscEntry {
            first_chunk: u32_be(data, p + i * 12) as usize,
            samples_per_chunk: u32_be(data, p + i * 12 + 4) as usize,
        });
        i += 1;
    }
    out
}

#[derive(Clone, Copy)]
struct SampleRange {
    off: usize,
    size: usize,
}

fn sample_offsets(
    stsc_entries: &[StscEntry],
    chunk_offsets: &[usize],
    sample_sizes: &[usize],
) -> Vec<SampleRange> {
    let mut offsets = Vec::new();
    let mut sample_index = 0usize;
    let mut stsc_index = 0usize;
    for (chunk_index, &chunk_off) in chunk_offsets.iter().enumerate() {
        let one_based = chunk_index + 1;
        while stsc_index + 1 < stsc_entries.len()
            && stsc_entries[stsc_index + 1].first_chunk <= one_based
        {
            stsc_index += 1;
        }
        if stsc_index >= stsc_entries.len() {
            break;
        }
        let mut off = chunk_off;
        for _ in 0..stsc_entries[stsc_index].samples_per_chunk {
            if sample_index >= sample_sizes.len() {
                return offsets;
            }
            let size = sample_sizes[sample_index];
            offsets.push(SampleRange { off, size });
            off += size;
            sample_index += 1;
        }
    }
    offsets
}

fn track_iv_size(data: &[u8], boxes: &HashMap<[u8; 4], Vec<Mp4Box>>) -> usize {
    boxes
        .get(b"tenc")
        .and_then(|list| {
            list.iter()
                .find(|b| b.size >= 32 && b.off + 16 <= data.len())
        })
        .map(|b| data[b.off + 15] as usize)
        .unwrap_or(0)
}

struct SubsampleRange {
    clear: usize,
    encrypted: usize,
}

struct SencEntry {
    iv: Vec<u8>,
    subsamples: Vec<SubsampleRange>,
}

fn parse_senc(data: &[u8], b: Mp4Box, iv_size: usize) -> Vec<SencEntry> {
    if b.off + 16 > data.len() {
        return Vec::new();
    }
    let flags = ((data[b.off + 9] as u32) << 16)
        | ((data[b.off + 10] as u32) << 8)
        | data[b.off + 11] as u32;
    let sample_count = u32_be(data, b.off + 12) as usize;
    let mut p = b.off + 16;
    let end = (b.off + b.size).min(data.len());
    let mut entries = Vec::new();
    for _ in 0..sample_count {
        if p + iv_size > end {
            break;
        }
        let iv = data[p..p + iv_size].to_vec();
        p += iv_size;
        let mut subsamples = Vec::new();
        if flags & 0x02 != 0 {
            if p + 2 > end {
                break;
            }
            let subsample_count = u16_be(data, p) as usize;
            p += 2;
            for _ in 0..subsample_count {
                if p + 6 > end {
                    break;
                }
                subsamples.push(SubsampleRange {
                    clear: u16_be(data, p) as usize,
                    encrypted: u32_be(data, p + 2) as usize,
                });
                p += 6;
            }
        }
        entries.push(SencEntry { iv, subsamples });
    }
    entries
}

// ---------------------------------------------------------------------------
// Strict streaming CENC reader for desktop/iOS player (`desktop_media`).
// Replaces the legacy C `sp_stream` + `mp4_cenc` + `tiny_aes` stack while
// preserving fail-closed validation and mdat-skipping open semantics.
// ---------------------------------------------------------------------------

#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "ios",
    target_os = "macos"
))]
pub(crate) use stream::{CencStream, MediaSource};

#[cfg(any(
    target_os = "windows",
    target_os = "linux",
    target_os = "ios",
    target_os = "macos"
))]
mod stream {
    use zeroize::Zeroizing;

    use super::{apply_cenc_index, u16_be, u32_be, u64_be, CencEncRange, CencIndex, CencPatch};

    const READ_BYTES: usize = 64 * 1024;
    const MAX_SCAN_BYTES: u64 = 4 * 1024 * 1024;
    const MAX_MOOV_BYTES: usize = 16 * 1024 * 1024;
    const MAX_TOP_BOXES: usize = 4096;
    const MAX_SAMPLES: usize = 1_000_000;
    const MAX_SUBSAMPLES: usize = 2_000_000;
    const PIFF_SENC_UUID: [u8; 16] = [
        0xa2, 0x39, 0x4f, 0x52, 0x5a, 0x9b, 0x4f, 0x14, 0xa2, 0x44, 0x6c, 0x42, 0x7c, 0x64, 0x8d,
        0xf4,
    ];

    pub(crate) trait MediaSource {
        fn size(&self) -> u64;
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ()>;
        fn is_cancelled(&self) -> bool;
    }

    pub(crate) struct CencStream<S> {
        source: S,
        size: u64,
        moov_offset: u64,
        moov: Vec<u8>,
        index: CencIndex,
        key: Zeroizing<[u8; 16]>,
    }

    #[derive(Clone, Copy)]
    struct BoxSpan {
        start: usize,
        payload: usize,
        end: usize,
        typ: [u8; 4],
    }

    struct ProtectedEntry {
        entry: BoxSpan,
        sinf: BoxSpan,
        orig_fmt: [u8; 4],
        iv_size: usize,
    }

    struct StrictParser<'a> {
        data: &'a [u8],
        moov_offset: u64,
        file_size: u64,
        samples_seen: usize,
        subsamples_seen: usize,
        kid: Option<[u8; 16]>,
        all_spans: Vec<(u64, u32)>,
        enc_ranges: Vec<CencEncRange>,
        moov_patches: Vec<(usize, [u8; 4])>,
    }

    fn read_exact<S: MediaSource>(
        source: &mut S,
        size: u64,
        mut pos: u64,
        mut out: &mut [u8],
    ) -> Result<(), String> {
        if pos > size || out.len() as u64 > size - pos {
            return Err("MP4 metadata extends past the file".to_string());
        }
        while !out.is_empty() {
            if source.is_cancelled() {
                return Err("Stream cancelled".to_string());
            }
            let req = out.len().min(READ_BYTES);
            let n = source
                .read_at(pos, &mut out[..req])
                .map_err(|_| "Cannot read complete MP4 metadata".to_string())?;
            if source.is_cancelled() {
                return Err("Stream cancelled".to_string());
            }
            if n == 0 || n > req {
                return Err("Cannot read complete MP4 metadata".to_string());
            }
            pos += n as u64;
            out = &mut out[n..];
        }
        Ok(())
    }

    fn is_encrypted_entry(typ: &[u8; 4]) -> bool {
        &typ[..3] == b"enc" || typ == b"drmi" || typ == b"drms"
    }

    impl<'a> StrictParser<'a> {
        fn next_box(&self, cursor: &mut usize, parent_end: usize) -> Result<BoxSpan, String> {
            let start = *cursor;
            if start > parent_end || parent_end > self.data.len() || parent_end - start < 8 {
                return Err("MP4 truncated box header".to_string());
            }
            let mut size = u32_be(self.data, start) as u64;
            let typ: [u8; 4] = self.data[start + 4..start + 8].try_into().unwrap();
            let mut header = 8usize;
            if size == 1 {
                if parent_end - start < 16 {
                    return Err("truncated extended size".to_string());
                }
                header = 16;
                size = u64_be(self.data, start + 8);
            } else if size == 0 {
                size = (parent_end - start) as u64;
            }
            if size < header as u64 || size > (parent_end - start) as u64 {
                return Err("box size exceeds containing box".to_string());
            }
            let end = start + size as usize;
            *cursor = end;
            Ok(BoxSpan {
                start,
                payload: start + header,
                end,
                typ,
            })
        }

        fn full_box(
            &self,
            b: BoxSpan,
            max_ver: u8,
            allowed_flags: u32,
        ) -> Result<(u8, u32), String> {
            if b.end - b.payload < 4 {
                return Err("missing FullBox header".to_string());
            }
            let v = u32_be(self.data, b.payload);
            let ver = (v >> 24) as u8;
            let flags = v & 0x00ff_ffff;
            if ver > max_ver || (flags & !allowed_flags) != 0 {
                return Err("unsupported FullBox version or flags".to_string());
            }
            Ok((ver, flags))
        }

        fn set_unique(slot: &mut Option<BoxSpan>, b: BoxSpan) -> Result<(), String> {
            if slot.is_some() {
                return Err("duplicate MP4 box".to_string());
            }
            *slot = Some(b);
            Ok(())
        }

        fn parse_moov(&mut self) -> Result<(), String> {
            let mut cursor = 0;
            let movie = self.next_box(&mut cursor, self.data.len())?;
            if movie.typ != *b"moov"
                || cursor != self.data.len()
                || (u32_be(self.data, 0) == 0
                    && self.data.len() as u64 != self.file_size - self.moov_offset)
            {
                return Err("MP4 parser requires one complete moov box".to_string());
            }
            let mut pos = movie.payload;
            while pos < movie.end {
                let child = self.next_box(&mut pos, movie.end)?;
                match &child.typ {
                    b"mvex" | b"moof" => return Err("fragmented MP4 is not supported".to_string()),
                    b"trak" => self.parse_trak(child)?,
                    b"pssh" => self.remove_pssh(child)?,
                    _ => {}
                }
            }
            self.all_spans.sort_unstable_by_key(|(off, _)| *off);
            let mut prev_end = 0u64;
            let mut have_prev = false;
            for &(off, sz) in &self.all_spans {
                if sz == 0 {
                    continue;
                }
                if have_prev && off < prev_end {
                    return Err("MP4 sample ranges overlap".to_string());
                }
                prev_end = off + sz as u64;
                have_prev = true;
            }
            self.enc_ranges.sort_unstable_by_key(|r| r.off);
            Ok(())
        }

        fn remove_pssh(&mut self, b: BoxSpan) -> Result<(), String> {
            let (ver, _) = self.full_box(b, 1, 0)?;
            if b.end - b.payload < 24 {
                return Err("truncated DRM system header".to_string());
            }
            let mut pos = b.payload + 20;
            if ver == 1 {
                let count = u32_be(self.data, pos) as usize;
                pos += 4;
                if count > (b.end - pos) / 16 {
                    return Err("DRM key ID count exceeds box".to_string());
                }
                pos += count * 16;
            }
            if b.end - pos < 4 || u32_be(self.data, pos) as usize != b.end - pos - 4 {
                return Err("DRM data size mismatch".to_string());
            }
            self.moov_patches.push((b.start + 4, *b"free"));
            Ok(())
        }

        fn find_unique_child(
            &self,
            container: BoxSpan,
            target: &[u8; 4],
        ) -> Result<BoxSpan, String> {
            let mut pos = container.payload;
            let mut found = None;
            while pos < container.end {
                let child = self.next_box(&mut pos, container.end)?;
                if &child.typ == target {
                    Self::set_unique(&mut found, child)?;
                }
            }
            found.ok_or_else(|| "missing required track container".to_string())
        }

        fn parse_trak(&mut self, trak: BoxSpan) -> Result<(), String> {
            let mdia = self.find_unique_child(trak, b"mdia")?;
            let minf = self.find_unique_child(mdia, b"minf")?;
            let mut pos = minf.payload;
            let (mut stbl, mut dinf) = (None, None);
            while pos < minf.end {
                let child = self.next_box(&mut pos, minf.end)?;
                if child.typ == *b"stbl" {
                    Self::set_unique(&mut stbl, child)?;
                } else if child.typ == *b"dinf" {
                    Self::set_unique(&mut dinf, child)?;
                }
            }
            let stbl = stbl.ok_or_else(|| "missing stbl".to_string())?;
            let encrypted = self.parse_stbl(stbl)?;
            if encrypted {
                if let Some(dinf) = dinf {
                    self.check_dinf(dinf)?;
                }
            }
            Ok(())
        }

        fn check_dinf(&self, dinf: BoxSpan) -> Result<(), String> {
            let dref = self.find_unique_child(dinf, b"dref")?;
            let _ = self.full_box(dref, 0, 0)?;
            if dref.end - dref.payload < 8 {
                return Err("missing data reference count".to_string());
            }
            let count = u32_be(self.data, dref.payload + 4) as usize;
            let mut pos = dref.payload + 8;
            if count == 0 || count > (dref.end - pos) / 8 {
                return Err("invalid data reference count".to_string());
            }
            for i in 0..count {
                let entry = self.next_box(&mut pos, dref.end)?;
                if i == 0 {
                    if entry.typ != *b"url " {
                        return Err("only self-contained data references are supported".to_string());
                    }
                    let (_, flags) = self.full_box(entry, 0, 1)?;
                    if flags != 1 || entry.end - entry.payload != 4 {
                        return Err("external sample data is not supported".to_string());
                    }
                }
            }
            if pos != dref.end {
                return Err("trailing data reference entries".to_string());
            }
            Ok(())
        }

        fn parse_stbl(&mut self, stbl: BoxSpan) -> Result<bool, String> {
            let (mut stsd, mut stsz, mut stsc, mut chunks) = (None, None, None, None);
            let (mut senc, mut saiz, mut saio) = (None, None, None);
            let mut pos = stbl.payload;
            while pos < stbl.end {
                let child = self.next_box(&mut pos, stbl.end)?;
                match &child.typ {
                    b"stsd" => Self::set_unique(&mut stsd, child)?,
                    b"stsz" => Self::set_unique(&mut stsz, child)?,
                    b"stz2" => return Err("compact sample sizes are not supported".to_string()),
                    b"stsc" => Self::set_unique(&mut stsc, child)?,
                    b"stco" | b"co64" => Self::set_unique(&mut chunks, child)?,
                    b"senc" => Self::set_unique(&mut senc, child)?,
                    b"saiz" => Self::set_unique(&mut saiz, child)?,
                    b"saio" => Self::set_unique(&mut saio, child)?,
                    b"sgpd" | b"sbgp" => {
                        let max_ver = if child.typ == *b"sgpd" { 2 } else { 1 };
                        let _ = self.full_box(child, max_ver, 0)?;
                        if child.end - child.payload < 8 {
                            return Err("missing grouping type".to_string());
                        }
                        if &self.data[child.payload + 4..child.payload + 8] == b"seig" {
                            return Err("seig overrides are not supported".to_string());
                        }
                    }
                    b"uuid" => {
                        if child.end - child.payload < 16 {
                            return Err("truncated UUID user type".to_string());
                        }
                        if self.data[child.payload..child.payload + 16] == PIFF_SENC_UUID {
                            return Err("PIFF encryption is not supported".to_string());
                        }
                    }
                    _ => {}
                }
            }
            let stsd = stsd.ok_or_else(|| "missing stsd".to_string())?;
            let prot = self.parse_stsd(stsd)?;
            if prot.is_none() && (senc.is_some() || saiz.is_some() || saio.is_some()) {
                return Err("encryption tables exist without a protected sample entry".to_string());
            }
            let (stsz, stsc, chunks) = match (stsz, stsc, chunks) {
                (Some(a), Some(b), Some(c)) => (a, b, c),
                _ => return Err("MP4 track missing required sample table".to_string()),
            };
            let track_samples = self.map_track_samples(stsz, stsc, chunks)?;
            self.samples_seen += track_samples.len();
            self.all_spans.extend_from_slice(&track_samples);

            let Some(ProtectedEntry {
                entry,
                sinf,
                orig_fmt,
                iv_size,
            }) = prot
            else {
                return Ok(false);
            };
            let senc = senc.ok_or_else(|| "encrypted track requires inline senc".to_string())?;
            let (_, senc_flags) = self.full_box(senc, 0, 2)?;
            if senc.end - senc.payload < 8
                || u32_be(self.data, senc.payload + 4) as usize != track_samples.len()
            {
                return Err("senc sample count mismatch".to_string());
            }
            let first_iv = senc.payload + 8;
            let min_entry = iv_size + if senc_flags & 2 != 0 { 2 } else { 0 };
            if track_samples.len() > (senc.end - first_iv) / min_entry {
                return Err("truncated senc records".to_string());
            }
            let aux_sizes = self.parse_auxiliary(saiz, saio, track_samples.len(), first_iv)?;
            self.parse_senc_strict(
                senc,
                first_iv,
                senc_flags,
                iv_size,
                &track_samples,
                aux_sizes,
            )?;

            self.moov_patches.push((entry.start + 4, orig_fmt));
            self.moov_patches.push((sinf.start + 4, *b"free"));
            self.moov_patches.push((senc.start + 4, *b"free"));
            if let (Some(z), Some(o)) = (saiz, saio) {
                self.moov_patches.push((z.start + 4, *b"free"));
                self.moov_patches.push((o.start + 4, *b"free"));
            }
            Ok(true)
        }

        fn parse_stsd(&mut self, stsd: BoxSpan) -> Result<Option<ProtectedEntry>, String> {
            let _ = self.full_box(stsd, 0, 0)?;
            if stsd.end - stsd.payload < 8 {
                return Err("missing stsd count".to_string());
            }
            let count = u32_be(self.data, stsd.payload + 4) as usize;
            let mut pos = stsd.payload + 8;
            if count > (stsd.end - pos) / 8 {
                return Err("stsd count exceeds box".to_string());
            }
            let mut prot = None;
            for _ in 0..count {
                let entry = self.next_box(&mut pos, stsd.end)?;
                if entry.end - entry.payload < 8 {
                    return Err("truncated sample entry".to_string());
                }
                if is_encrypted_entry(&entry.typ) {
                    if count != 1 {
                        return Err("multiple descriptions on an encrypted track".to_string());
                    }
                    prot = Some(self.parse_encrypted_entry(entry)?);
                } else {
                    self.check_clear_entry(entry)?;
                }
            }
            if pos != stsd.end {
                return Err("trailing sample descriptions".to_string());
            }
            Ok(prot)
        }

        fn check_clear_entry(&self, entry: BoxSpan) -> Result<(), String> {
            for prefix in [78usize, 44, 28] {
                if prefix > entry.end - entry.payload {
                    continue;
                }
                let mut pos = entry.payload + prefix;
                let (mut complete, mut has_sinf) = (true, false);
                while pos < entry.end {
                    let Ok(child) = self.next_box(&mut pos, entry.end) else {
                        complete = false;
                        break;
                    };
                    if child.typ == *b"sinf" {
                        has_sinf = true;
                    }
                }
                if complete && has_sinf {
                    return Err("clear sample entry carries protection scheme".to_string());
                }
            }
            Ok(())
        }

        fn parse_encrypted_entry(&mut self, entry: BoxSpan) -> Result<ProtectedEntry, String> {
            let fields = match &entry.typ {
                b"encv" => 78usize,
                b"enca" => {
                    if entry.end - entry.payload < 28 {
                        return Err("truncated audio sample entry".to_string());
                    }
                    match u16_be(self.data, entry.payload + 8) {
                        0 => 28,
                        1 => 44,
                        _ => return Err("unsupported audio sample entry version".to_string()),
                    }
                }
                _ => return Err("only encv/enca entries are supported".to_string()),
            };
            if entry.end - entry.payload < fields {
                return Err("truncated sample entry".to_string());
            }
            if u16_be(self.data, entry.payload + 6) != 1 {
                return Err("only data reference index 1 is supported".to_string());
            }
            let mut pos = entry.payload + fields;
            let mut sinf = None;
            while pos < entry.end {
                let child = self.next_box(&mut pos, entry.end)?;
                if child.typ == *b"sinf" {
                    Self::set_unique(&mut sinf, child)?;
                }
            }
            let sinf = sinf.ok_or_else(|| "encrypted sample entry has no sinf".to_string())?;
            let (orig_fmt, iv_size) = self.parse_sinf(sinf)?;
            Ok(ProtectedEntry {
                entry,
                sinf,
                orig_fmt,
                iv_size,
            })
        }

        fn parse_sinf(&mut self, sinf: BoxSpan) -> Result<([u8; 4], usize), String> {
            let (mut frma, mut schm, mut schi) = (None, None, None);
            let mut pos = sinf.payload;
            while pos < sinf.end {
                let child = self.next_box(&mut pos, sinf.end)?;
                match &child.typ {
                    b"frma" => Self::set_unique(&mut frma, child)?,
                    b"schm" => Self::set_unique(&mut schm, child)?,
                    b"schi" => Self::set_unique(&mut schi, child)?,
                    _ => {}
                }
            }
            let (Some(frma), Some(schm), Some(schi)) = (frma, schm, schi) else {
                return Err("incomplete sinf".to_string());
            };
            if frma.end - frma.payload != 4 {
                return Err("invalid frma".to_string());
            }
            let orig_fmt: [u8; 4] = self.data[frma.payload..frma.payload + 4]
                .try_into()
                .unwrap();
            if orig_fmt == [0; 4] || is_encrypted_entry(&orig_fmt) {
                return Err("frma is not a clear sample entry".to_string());
            }
            let (_, flags) = self.full_box(schm, 0, 1)?;
            let rem = schm.end - schm.payload;
            if rem < 12
                || &self.data[schm.payload + 4..schm.payload + 8] != b"cenc"
                || u32_be(self.data, schm.payload + 8) != 0x0001_0000
            {
                return Err("only cenc v1 scheme is supported".to_string());
            }
            if (flags == 0 && rem != 12)
                || (flags != 0 && (rem < 13 || self.data[schm.end - 1] != 0))
            {
                return Err("invalid schm URI payload".to_string());
            }
            let tenc = self.find_unique_child(schi, b"tenc")?;
            let (ver, _) = self.full_box(tenc, 1, 0)?;
            if tenc.end - tenc.payload != 24 {
                return Err("invalid tenc payload".to_string());
            }
            let p = &self.data[tenc.payload..tenc.end];
            if p[4] != 0 || p[5] != 0 {
                return Err("pattern encryption or reserved field unsupported".to_string());
            }
            if p[6] != 1 {
                return Err("only default protected samples are supported".to_string());
            }
            if p[7] != 8 && p[7] != 16 {
                return Err("only 8- or 16-byte IVs are supported".to_string());
            }
            let kid: [u8; 16] = p[8..24].try_into().unwrap();
            if let Some(prev) = self.kid {
                if prev != kid {
                    return Err("multiple content key IDs are not supported".to_string());
                }
            } else {
                self.kid = Some(kid);
            }
            let _ = ver;
            Ok((orig_fmt, p[7] as usize))
        }

        fn map_track_samples(
            &self,
            stsz: BoxSpan,
            stsc: BoxSpan,
            chunks: BoxSpan,
        ) -> Result<Vec<(u64, u32)>, String> {
            let _ = self.full_box(stsz, 0, 0)?;
            if stsz.end - stsz.payload < 12 {
                return Err("truncated stsz".to_string());
            }
            let fixed_size = u32_be(self.data, stsz.payload + 4);
            let sample_count = u32_be(self.data, stsz.payload + 8) as usize;
            let sizes_off = stsz.payload + 12;
            if sample_count > MAX_SAMPLES - self.samples_seen {
                return Err("sample limit exceeded".to_string());
            }
            if fixed_size != 0 {
                if sizes_off != stsz.end {
                    return Err("fixed stsz has extra data".to_string());
                }
            } else if sample_count != (stsz.end - sizes_off) / 4
                || !(stsz.end - sizes_off).is_multiple_of(4)
            {
                return Err("stsz count mismatch".to_string());
            }

            let _ = self.full_box(chunks, 0, 0)?;
            if chunks.end - chunks.payload < 8 {
                return Err("truncated chunk offsets".to_string());
            }
            let chunk_count = u32_be(self.data, chunks.payload + 4) as usize;
            let chunks_off = chunks.payload + 8;
            let chunk_w = if chunks.typ == *b"co64" { 8 } else { 4 };
            if chunk_count > MAX_SAMPLES
                || chunk_count != (chunks.end - chunks_off) / chunk_w
                || !(chunks.end - chunks_off).is_multiple_of(chunk_w)
            {
                return Err("chunk offset count mismatch".to_string());
            }

            let _ = self.full_box(stsc, 0, 0)?;
            if stsc.end - stsc.payload < 8 {
                return Err("truncated stsc".to_string());
            }
            let stsc_count = u32_be(self.data, stsc.payload + 4) as usize;
            let stsc_off = stsc.payload + 8;
            if stsc_count != (stsc.end - stsc_off) / 12 || !(stsc.end - stsc_off).is_multiple_of(12)
            {
                return Err("stsc count mismatch".to_string());
            }
            if sample_count == 0 {
                if chunk_count != 0 || stsc_count != 0 {
                    return Err("empty track has chunk mappings".to_string());
                }
                return Ok(Vec::new());
            }
            if chunk_count == 0 || stsc_count == 0 || stsc_count > chunk_count {
                return Err("invalid chunk mapping count".to_string());
            }
            let (mut prev, mut mapped) = (0u32, 0u64);
            for i in 0..stsc_count {
                let p = stsc_off + i * 12;
                let first = u32_be(self.data, p);
                let per_chunk = u32_be(self.data, p + 4);
                let next = if i + 1 < stsc_count {
                    u32_be(self.data, p + 12)
                } else {
                    chunk_count as u32 + 1
                };
                if (i == 0 && first != 1)
                    || first <= prev
                    || first as usize > chunk_count
                    || next <= first
                    || next as usize > chunk_count + 1
                    || per_chunk == 0
                {
                    return Err("invalid stsc range".to_string());
                }
                if u32_be(self.data, p + 8) != 1 {
                    return Err("sample description index is not 1".to_string());
                }
                mapped += (next - first) as u64 * per_chunk as u64;
                if mapped > sample_count as u64 {
                    return Err("stsc contains too many samples".to_string());
                }
                prev = first;
            }
            if mapped != sample_count as u64 {
                return Err("stsc omits samples".to_string());
            }

            let mut out = Vec::with_capacity(sample_count);
            let (mut mapping, mut sample_idx) = (0usize, 0usize);
            for chunk in 0..chunk_count {
                let mut offset = if chunk_w == 8 {
                    u64_be(self.data, chunks_off + chunk * 8)
                } else {
                    u32_be(self.data, chunks_off + chunk * 4) as u64
                };
                while mapping + 1 < stsc_count
                    && u32_be(self.data, stsc_off + (mapping + 1) * 12) as usize <= chunk + 1
                {
                    mapping += 1;
                }
                let per_chunk = u32_be(self.data, stsc_off + mapping * 12 + 4);
                for _ in 0..per_chunk {
                    let sz = if fixed_size != 0 {
                        fixed_size
                    } else {
                        u32_be(self.data, sizes_off + sample_idx * 4)
                    };
                    if offset > self.file_size || sz as u64 > self.file_size - offset {
                        return Err("MP4 sample extends beyond file".to_string());
                    }
                    if sz != 0
                        && offset < self.moov_offset + self.data.len() as u64
                        && offset + sz as u64 > self.moov_offset
                    {
                        return Err("MP4 sample overlaps moov".to_string());
                    }
                    out.push((offset, sz));
                    offset += sz as u64;
                    sample_idx += 1;
                }
            }
            Ok(out)
        }

        fn aux_prefix(&self, b: BoxSpan, max_ver: u8) -> Result<(u8, usize), String> {
            let (ver, flags) = self.full_box(b, max_ver, 1)?;
            let mut pos = b.payload + 4;
            if flags != 0 {
                if b.end - pos < 8 {
                    return Err("truncated aux info type".to_string());
                }
                if &self.data[pos..pos + 4] != b"cenc" || u32_be(self.data, pos + 4) != 0 {
                    return Err("unsupported aux info type".to_string());
                }
                pos += 8;
            }
            Ok((ver, pos))
        }

        fn parse_auxiliary(
            &self,
            saiz: Option<BoxSpan>,
            saio: Option<BoxSpan>,
            sample_count: usize,
            first_iv: usize,
        ) -> Result<Option<(u8, usize)>, String> {
            let (saiz, saio) = match (saiz, saio) {
                (None, None) => return Ok(None),
                (Some(z), Some(o)) => (z, o),
                _ => return Err("saiz and saio must appear together".to_string()),
            };
            let (_, mut pos) = self.aux_prefix(saiz, 0)?;
            if saiz.end - pos < 5 {
                return Err("truncated saiz".to_string());
            }
            let fixed = self.data[pos];
            let count = u32_be(self.data, pos + 1) as usize;
            pos += 5;
            if count != sample_count
                || (fixed != 0 && pos != saiz.end)
                || (fixed == 0 && count != saiz.end - pos)
            {
                return Err("saiz count mismatch".to_string());
            }
            let sizes_off = pos;

            let (ver, mut pos) = self.aux_prefix(saio, 1)?;
            if saio.end - pos < 4 {
                return Err("missing saio count".to_string());
            }
            let count = u32_be(self.data, pos) as usize;
            pos += 4;
            let w = if ver == 0 { 4 } else { 8 };
            if count != (saio.end - pos) / w || !(saio.end - pos).is_multiple_of(w) {
                return Err("saio count mismatch".to_string());
            }
            if !(count == 0 && sample_count == 0) {
                if count != 1 {
                    return Err("only one contiguous saio block is supported".to_string());
                }
                let off = if w == 8 {
                    u64_be(self.data, pos)
                } else {
                    u32_be(self.data, pos) as u64
                };
                if off != self.moov_offset + first_iv as u64 {
                    return Err("saio does not reference inline senc".to_string());
                }
            }
            Ok(Some((fixed, sizes_off)))
        }

        fn parse_senc_strict(
            &mut self,
            senc: BoxSpan,
            mut pos: usize,
            flags: u32,
            iv_size: usize,
            samples: &[(u64, u32)],
            aux: Option<(u8, usize)>,
        ) -> Result<(), String> {
            for (i, &(sample_off, sample_size)) in samples.iter().enumerate() {
                let start = pos;
                if senc.end - pos < iv_size {
                    return Err("truncated sample IV".to_string());
                }
                let mut counter0 = [0u8; 16];
                counter0[..iv_size].copy_from_slice(&self.data[pos..pos + iv_size]);
                pos += iv_size;

                if flags & 2 != 0 {
                    if senc.end - pos < 2 {
                        return Err("missing subsample count".to_string());
                    }
                    let sub_count = u16_be(self.data, pos) as usize;
                    pos += 2;
                    if sub_count > MAX_SUBSAMPLES - self.subsamples_seen {
                        return Err("subsample limit exceeded".to_string());
                    }
                    self.subsamples_seen += sub_count;
                    if sub_count > (senc.end - pos) / 6 {
                        return Err("truncated subsample records".to_string());
                    }
                    if sub_count == 0 {
                        if sample_size > 0 {
                            self.enc_ranges.push(CencEncRange {
                                off: sample_off,
                                size: sample_size as u64,
                                counter0,
                                base: 0,
                            });
                        }
                    } else {
                        let (mut covered, mut base, mut cur_off) = (0u64, 0u64, sample_off);
                        for _ in 0..sub_count {
                            let clear = u16_be(self.data, pos) as u64;
                            let enc = u32_be(self.data, pos + 2) as u64;
                            pos += 6;
                            covered += clear + enc;
                            if covered > sample_size as u64 {
                                return Err("subsamples exceed sample size".to_string());
                            }
                            cur_off += clear;
                            if enc > 0 {
                                self.enc_ranges.push(CencEncRange {
                                    off: cur_off,
                                    size: enc,
                                    counter0,
                                    base,
                                });
                                base += enc;
                                cur_off += enc;
                            }
                        }
                        if covered != sample_size as u64 {
                            return Err("subsamples do not cover sample".to_string());
                        }
                    }
                } else if sample_size > 0 {
                    self.enc_ranges.push(CencEncRange {
                        off: sample_off,
                        size: sample_size as u64,
                        counter0,
                        base: 0,
                    });
                }

                if let Some((fixed, sizes_off)) = aux {
                    let expected = if fixed != 0 {
                        fixed as usize
                    } else {
                        self.data[sizes_off + i] as usize
                    };
                    if pos - start != expected {
                        return Err("saiz differs from senc record".to_string());
                    }
                }
            }
            if pos != senc.end {
                return Err("trailing senc data".to_string());
            }
            Ok(())
        }
    }

    impl<S: MediaSource> CencStream<S> {
        pub(crate) fn open(mut source: S, key: [u8; 16]) -> Result<Self, String> {
            let size = source.size();
            if size < 8 {
                return Err("Cannot determine a valid MP4 file length".to_string());
            }
            let mut mdat_ranges: Vec<(u64, u64)> = Vec::new();
            let mut top_patches: Vec<CencPatch> = Vec::new();
            let mut moov: Option<(u64, Vec<u8>)> = None;
            let mut scan = vec![0u8; READ_BYTES];
            let (mut pos, mut scanned, mut box_count) = (0u64, 0u64, 0usize);

            while pos < size {
                box_count += 1;
                if box_count > MAX_TOP_BOXES {
                    return Err("Too many MP4 top-level boxes".to_string());
                }
                let mut hdr = [0u8; 16];
                read_exact(&mut source, size, pos, &mut hdr[..8])?;
                let mut box_len = u32_be(&hdr, 0) as u64;
                let mut hdr_len = 8u64;
                if box_len == 1 {
                    read_exact(&mut source, size, pos + 8, &mut hdr[8..16])?;
                    box_len = u64_be(&hdr, 8);
                    hdr_len = 16;
                } else if box_len == 0 {
                    box_len = size - pos;
                }
                if box_len < hdr_len || box_len > size - pos {
                    return Err("Invalid MP4 top-level box length".to_string());
                }
                let typ = &hdr[4..8];
                let mut payload_read = false;
                if typ == b"moof" {
                    return Err("Fragmented MP4 is not supported".to_string());
                } else if typ == b"moov" {
                    if moov.is_some() {
                        return Err("Multiple MP4 moov boxes".to_string());
                    }
                    if box_len > MAX_MOOV_BYTES as u64 {
                        return Err("MP4 metadata exceeds memory limit".to_string());
                    }
                    let mut buf = vec![0u8; box_len as usize];
                    buf[..hdr_len as usize].copy_from_slice(&hdr[..hdr_len as usize]);
                    read_exact(
                        &mut source,
                        size,
                        pos + hdr_len,
                        &mut buf[hdr_len as usize..],
                    )?;
                    moov = Some((pos, buf));
                    payload_read = true;
                } else if typ == b"mdat" {
                    mdat_ranges.push((pos + hdr_len, pos + box_len));
                } else if typ == b"pssh" {
                    top_patches.push(CencPatch {
                        off: pos + 4,
                        bytes: b"free".to_vec(),
                    });
                }
                let payload_len = box_len - hdr_len;
                if !payload_read
                    && typ != b"mdat"
                    && payload_len <= READ_BYTES as u64
                    && scanned + payload_len <= MAX_SCAN_BYTES
                {
                    read_exact(
                        &mut source,
                        size,
                        pos + hdr_len,
                        &mut scan[..payload_len as usize],
                    )?;
                    scanned += payload_len;
                }
                pos += box_len;
            }

            let Some((moov_offset, mut moov_bytes)) = moov else {
                return Err("MP4 needs moov and mdat boxes".to_string());
            };
            if mdat_ranges.is_empty() {
                return Err("MP4 needs moov and mdat boxes".to_string());
            }

            let (enc_ranges, moov_patches) = {
                let mut parser = StrictParser {
                    data: &moov_bytes,
                    moov_offset,
                    file_size: size,
                    samples_seen: 0,
                    subsamples_seen: 0,
                    kid: None,
                    all_spans: Vec::new(),
                    enc_ranges: Vec::new(),
                    moov_patches: Vec::new(),
                };
                parser.parse_moov()?;
                let mut mi = 0usize;
                for r in &parser.enc_ranges {
                    while mi < mdat_ranges.len() && r.off >= mdat_ranges[mi].1 {
                        mi += 1;
                    }
                    if mi == mdat_ranges.len()
                        || r.off < mdat_ranges[mi].0
                        || r.size > mdat_ranges[mi].1 - r.off
                    {
                        return Err("Encrypted sample is outside MP4 media data".to_string());
                    }
                }
                (parser.enc_ranges, parser.moov_patches)
            };
            for (off, typ) in moov_patches {
                moov_bytes[off..off + 4].copy_from_slice(&typ);
            }
            top_patches.sort_by_key(|p| p.off);
            Ok(Self {
                source,
                size,
                moov_offset,
                moov: moov_bytes,
                index: CencIndex {
                    patches: top_patches,
                    ranges: enc_ranges,
                },
                key: Zeroizing::new(key),
            })
        }

        pub(crate) fn size(&self) -> u64 {
            self.size
        }

        pub(crate) fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, ()> {
            if self.source.is_cancelled() {
                return Err(());
            }
            if buf.is_empty() || offset >= self.size {
                return Ok(0);
            }
            let mut len = buf.len().min(READ_BYTES);
            let rem = self.size - offset;
            if (len as u64) > rem {
                len = rem as usize;
            }
            let moov_end = self.moov_offset + self.moov.len() as u64;
            if offset >= self.moov_offset && offset < moov_end {
                let off = (offset - self.moov_offset) as usize;
                let take = len.min(self.moov.len() - off);
                buf[..take].copy_from_slice(&self.moov[off..off + take]);
                return Ok(take);
            }
            if offset < self.moov_offset && (len as u64) > self.moov_offset - offset {
                len = (self.moov_offset - offset) as usize;
            }
            let n = self.source.read_at(offset, &mut buf[..len])?;
            if self.source.is_cancelled() || n == 0 || n > len {
                return Err(());
            }
            apply_cenc_index(&mut buf[..n], offset, &self.index, &self.key[..]).map_err(|_| ())?;
            Ok(n)
        }
    }
}
