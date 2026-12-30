//! Private local snapshots. Only generated snapshot names are accepted.
pub(super) mod archive;
mod remote;
mod restore;
#[cfg(test)]
mod restore_tests;
mod retention;
pub(super) mod transfer;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Value};

use crate::admin::control::Settings;
use crate::app::AppState;
use crate::auth::unix_now_secs;

const KEEP: usize = 7;
const DAY: i64 = 86_400;
const DATABASE: &str = "admin.sqlite3";
const SETTINGS: &str = "settings.json";
const CONFIG: &str = "config.json";
const MARKER: &str = ".snapshot";
const MAX_CONFIG: u64 = 1024 * 1024;
const IO_ERROR: &str = "备份目录、文件或权限异常，请检查存储空间及服务日志";
const TASK_ERROR: &str = "备份任务未完成";

#[derive(Default, Clone)]
pub(super) struct Backups {
    job: Arc<tokio::sync::Mutex<()>>,
    transfer: Arc<transfer::Transfer>,
    last_error: Arc<Mutex<Option<String>>>,
    policy: Arc<Mutex<retention::Policy>>,
    daily: Arc<Mutex<Option<Verified>>>,
}

#[derive(Serialize)]
struct Item {
    name: String,
    time: i64,
    bytes: u64,
    has_config: bool,
}

async fn disk<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| TASK_ERROR.to_owned())?
        .map_err(|e| {
            log::error!("backup I/O error: {e}");
            IO_ERROR.to_owned()
        })
}

impl Backups {
    fn policy(&self) -> retention::Policy {
        *self.policy.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) async fn status(&self, app: &AppState) -> Result<Value, String> {
        let root = app.config.data_dir.clone();
        let items = disk(move || snapshots(&root)).await?;
        let running = self.job.try_lock().is_err();
        let error = self
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let transfer = self.transfer_status(app).await?;
        Ok(json!({"running":running, "last_error":error, "items":items,"transfer":transfer}))
    }

    pub(super) async fn run(&self, app: &AppState, manual: bool) -> Result<Value, String> {
        let guard = self
            .job
            .clone()
            .try_lock_owned()
            .map_err(|_| "已有备份任务正在执行")?;
        let app = app.clone();
        let state = self.clone();
        // The request may be cancelled while SQLite is still writing. Keep
        // ownership of staging and the exclusive worker until completion.
        tokio::spawn(async move {
            let control = app.control.as_ref().ok_or("管理服务未启用")?;
            let action = if manual {
                "手动备份"
            } else {
                "自动备份"
            };
            let due = if manual {
                Ok(true)
            } else {
                let root = app.config.data_dir.clone();
                let defaults = Settings::from(app.config.as_ref());
                let daily = state.daily.clone();
                disk(move || Ok(today(&root, &defaults, Some(&daily))?.is_none())).await
            };
            // A scheduler poll is not a backup attempt. Do not fill the
            // history with idle ticks or clear an earlier manual failure.
            if matches!(due, Ok(false)) {
                drop(guard);
                return state.status(&app).await;
            }
            let result = control
                .track_job("backup", manual, async {
                    due?;
                    let _update = control.updates.lock().await;
                    create(&app, manual).await
                })
                .await;
            if matches!(&result, Err(e) if e == super::jobs::BUSY) {
                return Err(super::jobs::BUSY.into());
            }
            *state.last_error.lock().unwrap_or_else(|e| e.into_inner()) =
                result.as_ref().err().cloned();
            match result {
                Ok(name) => control.audit(action, &name).await,
                Err(message) => {
                    control.audit(action, &format!("失败 · {message}")).await;
                    return Err(message);
                }
            }
            drop(guard);
            state.status(&app).await
        })
        .await
        .map_err(|_| TASK_ERROR.to_owned())?
    }
}

async fn create(app: &AppState, manual: bool) -> Result<String, String> {
    let control = app.control.as_ref().ok_or("管理服务未启用")?;
    let cfg = app.config.clone();
    let stage = disk(move || Staging::begin(&cfg, manual)).await?;

    let settings = serde_json::to_vec_pretty(control.settings().as_ref())
        .map_err(|_| TASK_ERROR.to_owned())?;
    control.store.backup_to(stage.path.join(DATABASE)).await?;
    let root = app.config.data_dir.clone();
    let policy = control.backups.policy();
    let defaults = Settings::from(app.config.as_ref());
    disk(move || stage.publish(&root, &settings, None, policy, &defaults)).await
}

struct Staging {
    name: String,
    path: PathBuf,
}

impl Staging {
    fn begin(cfg: &crate::config::ServerConfig, manual: bool) -> io::Result<Self> {
        let root = &cfg.data_dir;
        check_dir(root, false)?;
        checked_file(&root.join(DATABASE), false)?;
        let dir = root.join("backups");
        if missing(&dir)? {
            private_dir(&dir)?;
        }
        check_dir(&dir, true)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        let kind = if manual { "manual" } else { "auto" };
        let name = format!("novel-{ts:019}-{kind}-{:016x}", rand::random::<u64>());
        let path = dir.join(format!(".{name}.tmp"));
        private_dir(&path)?;
        let stage = Staging { name, path };
        create_file(&stage.path.join(DATABASE))?;
        let default = root.join("config").join(CONFIG);
        if cfg.config_path == default {
            copy_config(root, &stage.path)?;
        }
        Ok(stage)
    }

    fn publish(
        self,
        root: &Path,
        settings: &[u8],
        protect: Option<&str>,
        policy: retention::Policy,
        defaults: &Settings,
    ) -> io::Result<String> {
        let dir = root.join("backups");
        check_dir(root, false)?;
        check_dir(&dir, true)?;
        check_dir(&self.path, true)?;
        write_private(&self.path.join(SETTINGS), settings)?;
        write_private(&self.path.join(MARKER), &marker(&self.name))?;
        // Never publish an unusable replacement that would trigger another
        // automatic backup on every subsequent scheduler tick.
        let item = inspect(&self.path, &self.name)?;
        require_space(&dir, &item)?;
        restore::load_dir(root, &self.path, &self.name, defaults, defaults)?;
        sync_dir(&self.path)?;
        let destination = dir.join(&self.name);
        if !missing(&destination)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        fs::rename(&self.path, &destination)?;
        sync_dir(&dir)?;
        inspect(&destination, &self.name)?;
        let mut items = snapshots(root)?;
        // Keep the selected restore source as well as the new rollback point,
        // even when restoring the oldest retained snapshot.
        items.sort_by_key(|item| item.name != self.name && Some(item.name.as_str()) != protect);
        prune(root, &items, policy, false, defaults)?;
        Ok(self.name.clone())
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Never recursively delete. Only unpublished files in this job's
        // private staging directory are eligible, including SQLite sidecars.
        if !self
            .path
            .parent()
            .is_some_and(|p| check_dir(p, true).is_ok())
            || check_dir(&self.path, true).is_err()
        {
            return;
        }
        for file in [
            DATABASE,
            "admin.sqlite3-wal",
            "admin.sqlite3-shm",
            "admin.sqlite3-journal",
            SETTINGS,
            CONFIG,
            MARKER,
        ] {
            let path = self.path.join(file);
            if checked_file(&path, true).is_ok() {
                let _ = fs::remove_file(path);
            }
        }
        let _ = fs::remove_dir(&self.path);
    }
}

fn missing(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn check_dir(path: &Path, private: bool) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if link(&meta) || !meta.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if private && meta.mode() & 0o777 != 0o700 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(())
}

pub(super) fn checked_file(path: &Path, private: bool) -> io::Result<u64> {
    let meta = path.symlink_metadata()?;
    if link(&meta) || !meta.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 || (private && meta.mode() & 0o777 != 0o600) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(meta.len())
}

fn private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    fs::create_dir(path)
}

pub(super) fn create_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

pub(super) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut file = create_file(path)?;
    file.write_all(data)?;
    file.sync_all()
}

fn open_checked(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || link(&meta) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    Ok(file)
}

pub(super) fn read_limited(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let file = open_checked(path)?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn copy_config(root: &Path, stage: &Path) -> io::Result<()> {
    let dir = root.join("config");
    if missing(&dir)? {
        return Ok(());
    }
    check_dir(&dir, false)?;
    let path = dir.join(CONFIG);
    if missing(&path)? {
        return Ok(());
    }
    checked_file(&path, false)?;
    // config.json can contain admin.token, proxy credentials, URL query
    // strings and arbitrary extra fields. Never copy it verbatim.
    let cfg: fqapi_core::config::Config = serde_json::from_slice(&read_limited(&path, MAX_CONFIG)?)
        .map_err(|_| io::ErrorKind::InvalidData)?;
    let upstream = cfg.upstream;
    let data = json!({
        "port":cfg.port,
        "algorithm_type":cfg.algorithm_type,
        "upstream":{
            "version_name":upstream.version_name,
            "version_code":upstream.version_code,
            "manifest_version_code":upstream.manifest_version_code,
            "update_version_code":upstream.update_version_code,
            "user_agent":upstream.user_agent,
        }
    });
    write_private(&stage.join(CONFIG), &serde_json::to_vec_pretty(&data)?)
}

fn marker(name: &str) -> Vec<u8> {
    format!("novel-core-snapshot-v1\n{name}\n").into_bytes()
}

fn timestamp(name: &str) -> Option<i64> {
    let mut parts = name.split('-');
    if parts.next()? != "novel" {
        return None;
    }
    let nanos = parts.next()?;
    if nanos.len() != 19
        || !nanos.bytes().all(|b| b.is_ascii_digit())
        || !matches!(parts.next()?, "manual" | "auto" | "imported")
    {
        return None;
    }
    let random = parts.next()?;
    if random.len() != 16
        || !random.bytes().all(|b| b.is_ascii_hexdigit())
        || parts.next().is_some()
    {
        return None;
    }
    Some(nanos.parse::<i64>().ok()? / 1_000_000_000)
}

fn inspect(dir: &Path, name: &str) -> io::Result<Item> {
    let time = timestamp(name).ok_or(io::ErrorKind::InvalidData)?;
    check_dir(dir, true)?;
    let mut bytes = 0u64;
    let mut has_config = false;
    for file in fs::read_dir(dir)? {
        let file = file?;
        match file.file_name().to_str() {
            Some(DATABASE | SETTINGS | MARKER) => {}
            Some(CONFIG) => has_config = true,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        bytes = bytes.saturating_add(checked_file(&file.path(), true)?);
    }
    if checked_file(&dir.join(DATABASE), true)? == 0
        || checked_file(&dir.join(SETTINGS), true)? == 0
        || read_limited(&dir.join(MARKER), 128)? != marker(name)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Item {
        name: name.to_owned(),
        time,
        bytes,
        has_config,
    })
}

fn snapshots(root: &Path) -> io::Result<Vec<Item>> {
    check_dir(root, false)?;
    let dir = root.join("backups");
    if missing(&dir)? {
        return Ok(vec![]);
    }
    check_dir(&dir, true)?;
    let mut items = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if timestamp(&name).is_none() {
            continue;
        }
        if let Ok(item) = inspect(&entry.path(), &name) {
            items.push(item);
        }
    }
    items.sort_unstable_by(|a, b| b.name.cmp(&a.name));
    Ok(items)
}

fn imported(name: &str) -> bool {
    name.contains("-imported-")
}

// A successful daily preflight is reusable only for an unchanged snapshot.
// Rotation and explicit verification always read the contents again.
#[derive(PartialEq)]
struct Verified {
    name: String,
    files: Vec<(u64, SystemTime)>,
}

impl Verified {
    fn stamp(root: &Path, item: &Item) -> io::Result<Self> {
        let path = root.join("backups").join(&item.name);
        let mut files = Vec::new();
        for file in [DATABASE, SETTINGS]
            .into_iter()
            .chain(item.has_config.then_some(CONFIG))
        {
            let meta = path.join(file).symlink_metadata()?;
            files.push((meta.len(), meta.modified()?));
        }
        Ok(Self {
            name: item.name.clone(),
            files,
        })
    }
}

fn require_space(dir: &Path, item: &Item) -> io::Result<()> {
    if fs2::available_space(dir)? < item.bytes.saturating_add(64 * 1024 * 1024) {
        return Err(io::ErrorKind::StorageFull.into());
    }
    Ok(())
}

fn recoverable(root: &Path, item: &Item, defaults: &Settings) -> io::Result<bool> {
    use rusqlite::ErrorCode;
    require_space(&root.join("backups"), item)?;
    match restore::load(root, &item.name, defaults, defaults) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => Ok(false),
        Err(e) => {
            // Malformed rows, schema and SQLite corruption are properties of
            // the snapshot. Transient disk/lock failures must stop rotation.
            if let Some(sql) = e
                .get_ref()
                .and_then(|err| err.downcast_ref::<rusqlite::Error>())
            {
                if matches!(
                    sql.sqlite_error_code(),
                    None | Some(
                        ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase | ErrorCode::Unknown
                    )
                ) {
                    return Ok(false);
                }
            }
            Err(e)
        }
    }
}

fn today(
    root: &Path,
    defaults: &Settings,
    cache: Option<&Mutex<Option<Verified>>>,
) -> io::Result<Option<String>> {
    let day = unix_now_secs() / DAY;
    let items = snapshots(root)?;
    let local = items
        .iter()
        .filter(|item| !imported(&item.name) && item.time / DAY == day);
    if let Some(cache) = cache {
        let verified = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = verified.as_ref() {
            if let Some(item) = local.clone().find(|item| item.name == previous.name) {
                if Verified::stamp(root, item)? == *previous {
                    return Ok(Some(item.name.clone()));
                }
            }
        }
    }
    for item in local {
        let stamp = Verified::stamp(root, item)?;
        if recoverable(root, item, defaults)? {
            if let Some(cache) = cache {
                *cache.lock().unwrap_or_else(|e| e.into_inner()) = Some(stamp);
            }
            return Ok(Some(item.name.clone()));
        }
    }
    Ok(None)
}

fn prune(
    root: &Path,
    items: &[Item],
    policy: retention::Policy,
    imports: bool,
    defaults: &Settings,
) -> io::Result<()> {
    let candidates = items.iter().filter(|item| imported(&item.name) == imports);
    if candidates.clone().count() <= policy.recent {
        return Ok(());
    }
    // Keep damaged files available for inspection but never let them consume
    // recent or calendar slots. Finish preflight before removing any files.
    let mut names = Vec::new();
    for item in candidates {
        if recoverable(root, item, defaults)? {
            names.push(item.name.as_str());
        }
    }
    for name in policy.expired(&names, unix_now_secs()) {
        let dir = root.join("backups");
        check_dir(root, false)?;
        check_dir(&dir, true)?;
        let path = dir.join(name);
        let current = inspect(&path, name)?;
        fs::remove_file(path.join(MARKER))?;
        for file in [DATABASE, SETTINGS] {
            fs::remove_file(path.join(file))?;
        }
        if current.has_config {
            fs::remove_file(path.join(CONFIG))?;
        }
        fs::remove_dir(path)?;
        sync_dir(&dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::Control;
    use crate::config::ServerConfig;
    use crate::instances::InstanceRegistry;
    use crate::store::Store;
    use tokio_util::sync::CancellationToken;

    pub(super) struct Temp(pub(super) PathBuf);
    impl Temp {
        pub(super) fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("novel-backup-test-{}", rand::random::<u64>()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        pub(super) async fn app(&self) -> AppState {
            let mut config = ServerConfig::for_test("not-a-real-secret");
            config.data_dir = self.0.clone();
            config.config_path = self.0.join("config/config.json");
            let registry = Arc::new(InstanceRegistry::for_test(self.0.clone(), 1, None));
            let mut app = AppState::new(registry, config, CancellationToken::new());
            app.control = Some(Control::open(&app).await.unwrap());
            app
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn busy_verification_does_not_count_as_a_failed_job() {
        let dir = Temp::new();
        let app = dir.app().await;
        let c = app.control.as_ref().unwrap();
        let guard = c.backups.job.lock().await;
        for manual in [false, true] {
            assert_eq!(
                c.backups.verify(&app, manual).await.unwrap_err(),
                crate::admin::jobs::BUSY
            );
        }
        assert_eq!(
            c.store.jobs().await.unwrap()["items"],
            serde_json::json!([])
        );
        drop(guard);
        assert!(c.backups.verify(&app, false).await.is_err());
        assert_eq!(
            c.store.jobs().await.unwrap()["items"][0]["status"],
            "failed"
        );
        c.backups.run(&app, true).await.unwrap();
        c.backups.verify(&app, false).await.unwrap();
        let jobs = c.store.jobs().await.unwrap();
        assert_eq!(jobs["items"][0]["status"], "ok");
        assert_eq!(jobs["items"][0]["kind"], "verify");
    }

    #[tokio::test]
    async fn verification_checks_invalid_markers_and_corrupt_sqlite_without_mutating_sources() {
        let dir = Temp::new();
        let app = dir.app().await;
        let c = app.control.as_ref().unwrap();
        assert!(c.backups.verify(&app, true).await.is_err());
        let first = c.backups.run(&app, true).await.unwrap();
        let name = first["items"][0]["name"].as_str().unwrap();
        c.backups.run(&app, true).await.unwrap();
        assert!(c
            .backups
            .verify(&app, true)
            .await
            .unwrap()
            .starts_with("2 "));
        let path = dir.0.join("backups").join(name);
        fs::write(path.join(MARKER), b"broken marker").unwrap();
        assert!(c
            .backups
            .verify(&app, true)
            .await
            .unwrap_err()
            .contains(name));
        fs::write(path.join(MARKER), marker(name)).unwrap();
        fs::write(path.join(DATABASE), b"broken sqlite").unwrap();
        assert!(c
            .backups
            .verify(&app, true)
            .await
            .unwrap_err()
            .contains(name));
        assert_eq!(fs::read(path.join(DATABASE)).unwrap(), b"broken sqlite");
        assert_eq!(fs::read_dir(dir.0.join("backups")).unwrap().count(), 2);
        c.store.quick_check().await.unwrap();
    }

    #[tokio::test]
    async fn daily_backup_replaces_corrupt_snapshot_once_and_keeps_evidence() {
        let dir = Temp::new();
        let app = dir.app().await;
        let b = &app.control.as_ref().unwrap().backups;
        let original = b.run(&app, false).await.unwrap();
        let name = original["items"][0]["name"].as_str().unwrap();
        // Populate the fast path before damaging the on-disk SQLite file.
        assert_eq!(b.run(&app, false).await.unwrap(), original);
        let path = dir.0.join("backups").join(name).join(DATABASE);
        fs::write(&path, b"broken sqlite").unwrap();
        let repaired = b.run(&app, false).await.unwrap();
        assert_eq!(repaired["items"].as_array().unwrap().len(), 2);
        let new = repaired["items"][0]["name"].as_str().unwrap();
        assert_ne!(new, name);
        b.preview_restore(&app, new.to_owned()).await.unwrap();
        assert!(b.verify(&app, true).await.unwrap_err().contains(name));
        assert_eq!(b.run(&app, false).await.unwrap(), repaired);
        assert_eq!(fs::read(path).unwrap(), b"broken sqlite");
    }

    #[tokio::test]
    async fn corrupt_survivor_does_not_displace_a_healthy_rollback_point() {
        let dir = Temp::new();
        let app = dir.app().await;
        let b = &app.control.as_ref().unwrap().backups;
        b.policy.lock().unwrap().recent = 2;
        let first = b.run(&app, true).await.unwrap();
        let healthy = first["items"][0]["name"].as_str().unwrap();
        let second = b.run(&app, true).await.unwrap();
        let bad = second["items"][0]["name"].as_str().unwrap();
        let path = dir.0.join("backups").join(bad).join(DATABASE);
        fs::write(&path, b"broken sqlite").unwrap();
        let third = b.run(&app, true).await.unwrap();
        assert_eq!(third["items"].as_array().unwrap().len(), 3);
        b.preview_restore(&app, healthy.to_owned()).await.unwrap();
        let fourth = b.run(&app, true).await.unwrap();
        assert_eq!(fourth["items"].as_array().unwrap().len(), 3);
        assert!(!dir.0.join("backups").join(healthy).exists());
        assert_eq!(fs::read(path).unwrap(), b"broken sqlite");
    }

    #[tokio::test]
    async fn scheduler_records_runs_and_preserves_daily_history_across_cache_ticks_and_restart() {
        let dir = Temp::new();
        fs::create_dir_all(dir.0.join("instances")).unwrap();
        let app = dir.app().await;
        let c = app.control.as_ref().unwrap();
        let cancel = CancellationToken::new();
        let worker = tokio::spawn({
            let app = app.clone();
            let cancel = cancel.clone();
            async move { crate::admin::jobs::schedule(&app, &cancel).await }
        });
        let history = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let h = c.store.jobs().await.unwrap();
                if h["items"][0]["kind"] == "verify" && h["running"].is_null() {
                    break h;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        worker.await.unwrap();
        assert_eq!(c.jobs.verification_failed(), Some(false));
        for (n, kind) in ["verify", "backup", "cache"].iter().enumerate() {
            let row = &history["items"][n];
            assert_eq!(row["kind"], *kind);
            assert_eq!(row["status"], "ok");
            assert_eq!(row["manual"], false);
            assert!(row["finished_at"].is_number());
        }
        c.backups.run(&app, false).await.unwrap();
        assert_eq!(history, c.store.jobs().await.unwrap());
        c.backups.run(&app, true).await.unwrap();
        assert_eq!(c.store.jobs().await.unwrap()["items"][0]["manual"], true);
        for _ in 0..45 {
            c.track_job("cache", false, async { Ok("done".into()) })
                .await
                .unwrap();
        }
        c.store
            .begin_job("cache", false, unix_now_secs())
            .await
            .unwrap();
        drop(app);
        let app = dir.app().await;
        let c = app.control.as_ref().unwrap();
        c.track_job("verify", true, async { Err("test failure".into()) })
            .await
            .unwrap_err();
        let history = c.store.jobs().await.unwrap();
        assert_eq!(history["items"].as_array().unwrap().len(), 44);
        assert_eq!(history["items"][0]["status"], "failed");
        assert_eq!(history["items"][1]["status"], "interrupted");
        assert_eq!(history["items"][43]["kind"], "backup");
    }

    #[tokio::test]
    async fn online_backup_is_standalone_and_excludes_credentials() {
        let dir = Temp::new();
        let app = dir.app().await;
        let control = app.control.as_ref().unwrap();
        fs::create_dir(dir.0.join("config")).unwrap();
        fs::write(&app.config.config_path,br#"{"port":9999,"admin":{"token":"private"},"network_proxy":{"url":"private"},"other":"private"}"#).unwrap();
        for file in [
            "server.env",
            "security.sqlite3",
            "device_pool.json",
            "DISABLED",
        ] {
            fs::write(dir.0.join(file), "private").unwrap();
        }
        control
            .store
            .record(Some("123456789abcdef0123456789abcdef0"), false, 50);
        control.store.quick_check().await.unwrap();
        let status = control.backups.run(&app, false).await.unwrap();
        let item = &status["items"][0];
        assert_eq!(item["has_config"], true);
        assert_eq!(status["running"], false);
        assert!(status["last_error"].is_null());
        let path = dir.0.join("backups").join(item["name"].as_str().unwrap());
        assert_eq!(fs::read_dir(&path).unwrap().count(), 4);
        let cfg = fs::read_to_string(path.join(CONFIG)).unwrap();
        assert!(!cfg.contains("private"));
        assert_eq!(serde_json::from_str::<Value>(&cfg).unwrap()["port"], 9999);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(path.join(SETTINGS)).unwrap()).unwrap(),
            json!(control.settings().as_ref())
        );
        let restored = Temp::new();
        fs::copy(path.join(DATABASE), restored.0.join(DATABASE)).unwrap();
        let restored_store = Store::open(&restored.0).unwrap();
        restored_store.quick_check().await.unwrap();
        assert_eq!(
            restored_store.instances("", false, 1).await.unwrap()["items"][0]["requests"],
            1
        );
        assert_eq!(
            control.store.audits().await.unwrap()[0]["action"],
            "自动备份"
        );
    }

    #[tokio::test]
    async fn daily_run_survives_restart_and_only_prunes_owned_backups() {
        let dir = Temp::new();
        let app = dir.app().await;
        let backups = &app.control.as_ref().unwrap().backups;
        backups.run(&app, false).await.unwrap();
        let other = dir
            .0
            .join("backups/novel-1000000000000000000-auto-1234567890abcdef");
        private_dir(&other).unwrap();
        write_private(&other.join("unrelated"), b"retain me").unwrap();
        for _ in 0..KEEP {
            backups.run(&app, true).await.unwrap();
        }
        let before = backups.status(&app).await.unwrap();
        assert_eq!(before["items"].as_array().unwrap().len(), KEEP);
        drop(app);
        let app = dir.app().await;
        let backups = &app.control.as_ref().unwrap().backups;
        let after = backups.run(&app, false).await.unwrap();
        assert_eq!(before, after);
        assert!(other.join("unrelated").exists());
        assert_eq!(
            fs::read_dir(dir.0.join("backups")).unwrap().count(),
            KEEP + 1
        );
    }

    #[tokio::test]
    async fn failures_do_not_publish_and_next_tick_retries() {
        let dir = Temp::new();
        let app = dir.app().await;
        let backups = &app.control.as_ref().unwrap().backups;
        let busy = backups.job.lock().await;
        assert!(backups.run(&app, true).await.is_err());
        assert_eq!(backups.status(&app).await.unwrap()["running"], true);
        drop(busy);
        fs::create_dir(dir.0.join("config")).unwrap();
        fs::write(&app.config.config_path, b"not valid JSON").unwrap();
        assert!(backups.run(&app, false).await.is_err());
        assert_eq!(fs::read_dir(dir.0.join("backups")).unwrap().count(), 0);
        assert!(backups.status(&app).await.unwrap()["last_error"].is_string());
        fs::remove_file(&app.config.config_path).unwrap();
        let status = backups.run(&app, false).await.unwrap();
        assert_eq!(status["items"][0]["has_config"], false);
        assert!(status["last_error"].is_null());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn refuses_symlinks_and_shared_directories() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = Temp::new();
        let target = Temp::new();
        let app = dir.app().await;
        let backups = &app.control.as_ref().unwrap().backups;
        let root = dir.0.join("backups");
        symlink(&target.0, &root).unwrap();
        assert!(backups.run(&app, true).await.is_err());
        assert_eq!(fs::read_dir(&target.0).unwrap().count(), 0);
        fs::remove_file(&root).unwrap();
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(backups.run(&app, true).await.is_err());
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(dir.0.join("config")).unwrap();
        symlink(target.0.join("private"), &app.config.config_path).unwrap();
        assert!(backups.run(&app, true).await.is_err());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
}
