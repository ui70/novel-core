//! Local only. Neither file belongs to settings history or any backup.
use super::Config;
use crate::admin::backup::{checked_file, create_file, read_limited, sync_dir, write_private};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use std::{
    fs,
    io::{self, Write},
    path::Path,
};
use zeroize::Zeroizing;

const KEY: &str = "egress.key";
const CONFIG: &str = "egress.bin";
const AAD: &[u8] = b"novel-core/egress/v1";

fn exists(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub fn has_config(dir: &Path) -> Result<bool, String> {
    // A missing half of a configured pair must never select direct routing.
    for name in [KEY, CONFIG] {
        if exists(&dir.join(name)).map_err(|_| "cannot inspect egress configuration")? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn key(dir: &Path) -> io::Result<LessSafeKey> {
    let path = dir.join(KEY);
    checked_file(&path, true)?;
    let bytes = Zeroizing::new(read_limited(&path, 32)?);
    UnboundKey::new(&AES_256_GCM, &bytes)
        .map(LessSafeKey::new)
        .map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(super) fn load(dir: &Path) -> io::Result<Config> {
    let path = dir.join(CONFIG);
    checked_file(&path, true)?;
    let mut bytes = Zeroizing::new(read_limited(&path, 8192)?);
    let (nonce, body) = bytes
        .split_at_mut_checked(12)
        .ok_or(io::ErrorKind::InvalidData)?;
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| io::ErrorKind::InvalidData)?;
    let plain = key(dir)?
        .open_in_place(nonce, Aad::from(AAD), body)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    serde_json::from_slice(plain).map_err(|_| io::ErrorKind::InvalidData.into())
}

pub(super) fn persist(dir: &Path, config: &Config) -> io::Result<()> {
    let first = config.version == 1;
    let tmp = dir.join(format!(".egress-{:032x}.tmp", rand::random::<u128>()));
    let path = dir.join(CONFIG);
    let new_key = if first {
        if exists(&path)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Some(create_file(&dir.join(KEY))?)
    } else {
        checked_file(&path, true)?;
        None
    };
    let result = (|| {
        // Include short writes and fsync failures in first-save cleanup.
        if let Some(mut file) = new_key {
            let secret = Zeroizing::new(rand::random::<[u8; 32]>());
            file.write_all(secret.as_ref())?;
            file.sync_all()?;
        }
        let mut plain = Zeroizing::new(serde_json::to_vec(config)?);
        let nonce = rand::random::<[u8; 12]>();
        key(dir)?
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(AAD),
                &mut *plain,
            )
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let bytes = [nonce.as_slice(), plain.as_slice()].concat();
        write_private(&tmp, &bytes)?;
        fs::rename(&tmp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
        if first {
            let _ = fs::remove_file(dir.join(KEY));
        }
    } else if sync_dir(dir).is_err() {
        // The rename is already visible. Publish the same policy in memory.
        log::error!("cannot sync egress configuration directory");
    }
    result
}
