//! Portable management data only, never the full live database or its schema.
//! NCB v1: magic, random 16-byte salt, 12-byte nonce (authenticated header),
//! then AES-256-GCM ciphertext and tag. The plaintext is a big-endian u32
//! manifest size, a UTF-8 JSON manifest and a projected SQLite file.
use super::*;
use crate::admin::control::Settings;
use argon2::{Algorithm, Argon2, Params, Version};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde::Deserialize;
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

pub(in crate::admin) const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAGIC: &[u8; 8] = b"NCB\x01\r\n\x1a\n";
const HEADER: usize = MAGIC.len() + 16 + 12;
const TAG: usize = 16;
const INVALID: &str = "迁移包版本、内容、来源名称或口令不正确";
const TOO_BIG: &str = "迁移包超过 64 MiB 上限";
const STORAGE: &str = "无法读写快照，请检查数据目录权限和可用空间";
const DATA: &str = "快照未通过数据校验，无法迁移";
const RESERVE: u64 = 64 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    settings: Settings,
}

fn check_phrase(phrase: &str) -> Result<(), String> {
    if !(12..=256).contains(&phrase.len()) || phrase.trim().is_empty() {
        return Err("迁移口令须为 12 至 256 个 UTF-8 字节，且不能全为空白".into());
    }
    Ok(())
}

fn require_space(dir: &Path, bytes: u64) -> Result<(), String> {
    if fs2::available_space(dir).map_err(|_| STORAGE)? < bytes.saturating_add(RESERVE) {
        return Err("空间不足，请为迁移临时文件留出空间并额外预留 64 MiB".into());
    }
    Ok(())
}

fn key(phrase: &str, header: &[u8]) -> Result<(LessSafeKey, Nonce), String> {
    check_phrase(phrase)?;
    // KDF parameters are fixed by the file version, never taken from input.
    let params = Params::new(19 * 1024, 2, 1, Some(32)).map_err(|_| INVALID)?;
    let mut derived = Zeroizing::new([0u8; 32]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(phrase.as_bytes(), &header[8..24], derived.as_mut())
        .map_err(|_| INVALID)?;
    let key = UnboundKey::new(&AES_256_GCM, derived.as_ref()).map_err(|_| INVALID)?;
    let nonce = Nonce::try_assume_unique_for_key(&header[24..]).map_err(|_| INVALID)?;
    Ok((LessSafeKey::new(key), nonce))
}

fn seal(plain: &mut [u8], phrase: &str) -> Result<ring::aead::Tag, String> {
    let (header, payload) = plain.split_at_mut(HEADER);
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    use rand::RngCore;
    rand::rngs::OsRng
        .try_fill_bytes(&mut header[MAGIC.len()..])
        .map_err(|_| "无法生成随机数")?;
    let (key, nonce) = key(phrase, header)?;
    key.seal_in_place_separate_tag(nonce, Aad::from(header), payload)
        .map_err(|_| INVALID.to_owned())
}

fn open(
    bytes: &[u8],
    expected: Option<&str>,
    phrase: &str,
) -> Result<(Manifest, Zeroizing<Vec<u8>>), String> {
    if bytes.len() > MAX_BYTES {
        return Err(TOO_BIG.into());
    }
    if bytes.len() < HEADER + TAG + 4 || !bytes.starts_with(MAGIC) {
        return Err(INVALID.into());
    }
    let (header, encrypted) = bytes.split_at(HEADER);
    let (key, nonce) = key(phrase, header)?;
    let mut buffer = Zeroizing::new(encrypted.to_vec());
    let plain = key
        .open_in_place(nonce, Aad::from(header), &mut buffer)
        .map_err(|_| INVALID)?;
    let size = u32::from_be_bytes(plain[..4].try_into().map_err(|_| INVALID)?) as usize;
    if size > MAX_CONFIG as usize || plain.len() <= 4 + size {
        return Err(INVALID.into());
    }
    let manifest: Manifest = serde_json::from_slice(&plain[4..4 + size]).map_err(|_| INVALID)?;
    if timestamp(&manifest.name).is_none()
        || expected.is_some_and(|e| e != manifest.name)
        || !plain[4 + size..].starts_with(b"SQLite format 3\0")
    {
        return Err(INVALID.into());
    }
    let n = plain.len();
    buffer.truncate(n);
    buffer.drain(..4 + size);
    Ok((manifest, buffer))
}

/// Authenticates the exact object name before applying a retention policy.
/// This does not open SQLite or replace a restore preflight.
pub(in crate::admin) fn check(
    bytes: &[u8],
    expected: &str,
    passphrase: &str,
) -> Result<(), String> {
    open(bytes, Some(expected), passphrase).map(|_| ())
}

fn staging(dir: &Path, name: &str) -> io::Result<Staging> {
    check_dir(dir, true)?;
    let path = dir.join(format!(".transfer-{:032x}.tmp", rand::random::<u128>()));
    private_dir(&path)?;
    Ok(Staging {
        path,
        name: name.to_owned(),
    })
}

fn project(snapshot: &restore::Snapshot, stage: &Staging, limit: usize) -> Result<(), String> {
    let path = stage.path.join(DATABASE);
    drop(create_file(&path).map_err(|_| STORAGE)?);
    let settings = serde_json::to_string(&snapshot.settings).map_err(|_| DATA)?;
    snapshot
        .source
        .project(&path, &settings, limit)
        .map_err(|e| {
            if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
                "无法生成迁移快照，请检查磁盘空间和 64 MiB 包大小上限"
            } else {
                DATA
            }
        })?;
    write_private(&stage.path.join(SETTINGS), settings.as_bytes()).map_err(|_| STORAGE)?;
    write_private(&stage.path.join(MARKER), &marker(&stage.name)).map_err(|_| STORAGE)?;
    Ok(())
}

pub(in crate::admin) fn pack(
    root: &Path,
    name: &str,
    defaults: &Settings,
    passphrase: &str,
) -> Result<Vec<u8>, String> {
    check_phrase(passphrase)?;
    timestamp(name).ok_or(DATA)?;
    check_dir(root, false).map_err(|_| STORAGE)?;
    let dir = root.join("backups");
    check_dir(&dir, true).map_err(|_| STORAGE)?;
    let item = inspect(&dir.join(name), name).map_err(|_| DATA)?;
    require_space(&dir, item.bytes.saturating_add(MAX_BYTES as u64))?;
    let snapshot = restore::load(root, name, defaults, defaults).map_err(|_| DATA)?;
    let manifest = serde_json::to_vec(&Manifest {
        name: name.to_owned(),
        settings: snapshot.settings.clone(),
    })
    .map_err(|_| DATA)?;
    if manifest.len() > MAX_CONFIG as usize {
        return Err(TOO_BIG.into());
    }
    let limit = MAX_BYTES - HEADER - 4 - manifest.len() - TAG;
    let stage = staging(&dir, name).map_err(|_| STORAGE)?;
    project(&snapshot, &stage, limit)?;
    drop(snapshot);
    let path = stage.path.join(DATABASE);
    let n = checked_file(&path, true).map_err(|_| STORAGE)?;
    if n > limit as u64 {
        return Err(TOO_BIG.into());
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_BYTES - limit + n as usize));
    bytes.resize(HEADER, 0);
    bytes.extend_from_slice(&(manifest.len() as u32).to_be_bytes());
    bytes.extend_from_slice(&manifest);
    let start = bytes.len();
    bytes.resize(start + n as usize, 0);
    open_checked(&path)
        .and_then(|mut file| file.read_exact(&mut bytes[start..]))
        .map_err(|_| STORAGE)?;
    let tag = seal(&mut bytes, passphrase)?;
    bytes.extend_from_slice(tag.as_ref());
    Ok(std::mem::take(&mut bytes))
}

pub(in crate::admin) fn unpack(
    root: &Path,
    bytes: &[u8],
    expected: Option<&str>,
    defaults: &Settings,
    passphrase: &str,
) -> Result<String, String> {
    let (manifest, db) = open(bytes, expected, passphrase)?;
    check_dir(root, false).map_err(|_| STORAGE)?;
    let dir = root.join("backups");
    if missing(&dir).map_err(|_| STORAGE)? {
        private_dir(&dir).map_err(|_| STORAGE)?;
    }
    check_dir(&dir, true).map_err(|_| STORAGE)?;
    require_space(&dir, bytes.len() as u64 + MAX_BYTES as u64)?;
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| STORAGE)?
        .as_nanos();
    let name = format!("novel-{time:019}-imported-{:016x}", rand::random::<u64>());
    let raw = staging(&dir, &name).map_err(|_| STORAGE)?;
    let settings = serde_json::to_vec(&manifest.settings).map_err(|_| DATA)?;
    write_private(&raw.path.join(SETTINGS), &settings).map_err(|_| STORAGE)?;
    write_private(&raw.path.join(MARKER), &marker(&name)).map_err(|_| STORAGE)?;
    write_private(&raw.path.join(DATABASE), &db).map_err(|_| STORAGE)?;
    drop(db);
    let snapshot =
        restore::load_dir(root, &raw.path, &name, defaults, defaults).map_err(|_| DATA)?;
    drop(raw);
    // Even somebody who knows the passphrase cannot publish extra tables,
    // triggers, arbitrary file names or raw pages into the snapshot directory.
    let stage = staging(&dir, &name).map_err(|_| STORAGE)?;
    project(&snapshot, &stage, MAX_BYTES)?;
    drop(snapshot);
    inspect(&stage.path, &name).map_err(|_| DATA)?;
    sync_dir(&stage.path).map_err(|_| STORAGE)?;
    let dest = dir.join(&name);
    check_dir(&dir, true).map_err(|_| STORAGE)?;
    if !missing(&dest).map_err(|_| STORAGE)? {
        return Err(STORAGE.into());
    }
    fs::rename(&stage.path, dest).map_err(|_| STORAGE)?;
    sync_dir(&dir).map_err(|_| STORAGE)?;
    Ok(name)
}
