//! Device pool storage inventory. Never open or deserialize the pool itself.
use crate::auth::is_valid_instance_id;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

#[cfg(test)]
mod tests;

const FILE_NAME: &str = "device_pool.json";
const ENTRY_LIMIT: usize = 16_384;
const CHANGED: &str = "设备池文件已变化或不可清理，请重新预览";

#[derive(Default)]
pub(super) struct Scan {
    pub rows: Vec<FileRow>,
    pub partial: bool,
    pub invalid: usize,
}

#[derive(Debug)]
pub(super) struct FileRow {
    pub key: String,
    pub status: &'static str,
    pub bytes: u64,
    pub modified: i64,
    pub stamp: Option<Stamp>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Stamp {
    key: String,
    bytes: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Includes junctions and other reparse points.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn directory(meta: &fs::Metadata) -> bool {
    meta.is_dir() && !is_link(meta)
}

fn instances(root: &Path) -> Result<Option<PathBuf>, String> {
    let path = root.join("instances");
    for dir in [root, &path] {
        match metadata(dir) {
            Ok(None) => return Ok(None),
            Ok(Some(meta)) if directory(&meta) => {}
            _ => return Err("实例存储目录异常或不可访问".into()),
        }
    }
    Ok(Some(path))
}

impl FileRow {
    fn new(key: &str, status: &'static str) -> Self {
        Self {
            key: key.into(),
            status,
            bytes: 0,
            modified: 0,
            stamp: None,
        }
    }
}

fn file_row(path: &Path, key: &str) -> io::Result<FileRow> {
    let Some(meta) = metadata(path)? else {
        return Ok(FileRow::new(key, "missing"));
    };
    let mut row = FileRow::new(key, "abnormal");
    if !meta.is_file() || is_link(&meta) {
        return Ok(row);
    }
    row.bytes = meta.len();
    let Ok(modified) = meta.modified() else {
        return Ok(row);
    };
    if let Ok(time) = modified.duration_since(UNIX_EPOCH) {
        row.modified = time.as_secs().try_into().unwrap_or(0);
    }
    if row.bytes == 0 || row.modified == 0 {
        return Ok(row);
    }
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(unix)]
    if meta.nlink() != 1 {
        return Ok(row);
    }
    row.status = "regular";
    row.stamp = Some(Stamp {
        key: key.into(),
        bytes: row.bytes,
        modified,
        created: meta.created().ok(),
        #[cfg(unix)]
        identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
    });
    Ok(row)
}

fn config_row(instance: &Path, key: &str) -> io::Result<FileRow> {
    let config = instance.join("config");
    match metadata(&config)? {
        None => Ok(FileRow::new(key, "missing")),
        Some(meta) if directory(&meta) => file_row(&config.join(FILE_NAME), key),
        Some(_) => Ok(FileRow::new(key, "abnormal")),
    }
}

pub(super) fn scan(root: &Path) -> Result<Scan, String> {
    let mut result = Scan::default();
    let Some(dir) = instances(root)? else {
        return Ok(result);
    };
    let entries = fs::read_dir(dir).map_err(|_| "无法读取实例存储目录")?;
    // Bound work even when a directory contains mostly unrelated entries.
    for (index, entry) in entries.enumerate() {
        if index >= ENTRY_LIMIT {
            result.partial = true;
            break;
        }
        let Ok(entry) = entry else {
            result.partial = true;
            continue;
        };
        let name = entry.file_name();
        let Some(key) = name.to_str().filter(|key| is_valid_instance_id(key)) else {
            result.invalid += 1;
            continue;
        };
        let instance = entry.path();
        match instance.symlink_metadata() {
            Ok(meta) if directory(&meta) => {}
            Ok(_) => {
                result.invalid += 1;
                continue;
            }
            Err(_) => {
                result.partial = true;
                continue;
            }
        }
        result
            .rows
            .push(config_row(&instance, key).unwrap_or_else(|_| {
                result.partial = true;
                FileRow::new(key, "abnormal")
            }));
    }
    Ok(result)
}

pub(super) fn inspect(root: &Path, key: &str) -> Result<FileRow, String> {
    if !is_valid_instance_id(key) {
        return Err("实例标识无效".into());
    }
    let dir = instances(root)?.ok_or("实例存储目录不存在")?;
    let instance = dir.join(key);
    match metadata(&instance) {
        Ok(None) => Err("实例目录不存在".into()),
        Ok(Some(meta)) if directory(&meta) => {
            config_row(&instance, key).map_err(|_| "无法读取设备池文件元数据".into())
        }
        _ => Err("实例目录异常或不可访问".into()),
    }
}

// On Linux, pin each directory before resolving the next component. A
// concurrent rename or replacement of a parent cannot redirect the unlink.
#[cfg(target_os = "linux")]
fn pinned_config(root: &Path, key: &str) -> io::Result<fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let mut options = fs::OpenOptions::new();
    options
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_PATH);
    let mut dir = options.open(root)?;
    for name in ["instances", key, "config"] {
        dir = options.open(format!("/proc/self/fd/{}/{name}", dir.as_raw_fd()))?;
    }
    Ok(dir)
}

/// Caller holds the instance maintenance lock through the final check and unlink.
pub(super) fn remove_matching(root: &Path, key: &str, expected: &Stamp) -> Result<u64, String> {
    if inspect(root, key)?.stamp.as_ref() != Some(expected) {
        return Err(CHANGED.into());
    }
    #[cfg(target_os = "linux")]
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    let config = pinned_config(root, key).map_err(|_| CHANGED)?;
    #[cfg(target_os = "linux")]
    let file = PathBuf::from(format!("/proc/self/fd/{}/{FILE_NAME}", config.as_raw_fd()));
    #[cfg(not(target_os = "linux"))]
    let file = root
        .join("instances")
        .join(key)
        .join("config")
        .join(FILE_NAME);
    if file_row(&file, key).map_err(|_| CHANGED)?.stamp.as_ref() != Some(expected) {
        return Err(CHANGED.into());
    }
    fs::remove_file(file).map_err(|_| "设备池文件清理失败")?;
    Ok(expected.bytes)
}
