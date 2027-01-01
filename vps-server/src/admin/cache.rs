use std::collections::{BinaryHeap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use fqapi_core::endpoints::video;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{OwnedRwLockReadGuard, RwLock};

use crate::auth::{is_valid_instance_id, unix_now_secs};

const MIB: u64 = 1024 * 1024;
const PREVIEW_TTL: Duration = Duration::from_secs(120);
const RECENT_GRACE: Duration = Duration::from_secs(300);
const PRESSURE_IDLE: Duration = Duration::from_secs(24 * 3600);
const MAX_PLAN_ENTRIES: usize = 100_000;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct CachePolicy {
    pub global_mib: u64,
    pub instance_mib: u64,
    pub idle_days: u32,
    pub min_free_mib: u64,
    #[serde(default)]
    pub pressure_cleanup: bool,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            global_mib: 0,
            instance_mib: 512,
            idle_days: 0,
            min_free_mib: 0,
            pressure_cleanup: false,
        }
    }
}

#[derive(Serialize)]
struct Entry {
    key: String,
    bytes: u64,
    files: u64,
}

#[derive(Default, Serialize)]
pub(crate) struct Snapshot {
    scanned_at: i64,
    partial: bool,
    free_bytes: Option<u64>,
    total_bytes: u64,
    entries: Vec<Entry>,
    pub low_space: bool,
}

impl Snapshot {
    pub(super) fn inspection(&self, instance_mib: u64) -> (i64, bool, u64, bool) {
        let limit = instance_mib.saturating_mul(MIB);
        (
            self.scanned_at,
            self.partial,
            self.total_bytes,
            self.entries.iter().any(|e| e.bytes > limit),
        )
    }
}

#[derive(Default)]
struct State {
    snapshot: Arc<Snapshot>,
    updated: Option<Instant>,
    policy: CachePolicy,
    preview: Option<Preview>,
}

#[derive(Default)]
struct Inner {
    _registration: Option<Arc<PathBuf>>,
    state: Mutex<State>,
    // The registry can retire a handle while its response is still being streamed.
    // Keep these locks independent of the registry and weakly held between requests.
    locks: Mutex<HashMap<String, Weak<RwLock<()>>>>,
    worker: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Default, Clone)]
pub struct Cache(Arc<Inner>);

enum Task {
    Refresh,
    Preview(Option<String>),
    Clean(Option<String>, String),
    Maintain,
}

struct Preview {
    token: String,
    created: Instant,
    root: PathBuf,
    key: Option<String>,
    plan: Plan,
}

#[derive(Default)]
struct Plan {
    items: Vec<Item>,
    skipped: u64,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Stamp {
    bytes: u64,
    modified: SystemTime,
    accessed: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Stamp {
    fn from_meta(meta: fs::Metadata) -> Option<Self> {
        if !meta.is_file() || is_link(&meta) {
            return None;
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(unix)]
        if meta.nlink() != 1 {
            return None;
        }
        Some(Self {
            bytes: meta.len(),
            modified: meta.modified().ok()?,
            accessed: meta.accessed().ok(),
            created: meta.created().ok(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn last_use(&self) -> SystemTime {
        self.modified.max(self.accessed.unwrap_or(self.modified))
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Item {
    key: String,
    name: String,
    data: Stamp,
    sidecar: Option<Stamp>,
}

impl Item {
    fn files(&self) -> u64 {
        1 + u64::from(self.sidecar.is_some())
    }

    fn bytes(&self) -> u64 {
        self.data
            .bytes
            .saturating_add(self.sidecar.as_ref().map_or(0, |s| s.bytes))
    }

    fn last_use(&self) -> SystemTime {
        let data = self.data.last_use();
        self.sidecar
            .as_ref()
            .map_or(data, |s| data.max(s.last_use()))
    }
}

impl Cache {
    pub fn for_runtime(dir: &Path) -> Self {
        Self(Arc::new(Inner {
            _registration: Some(video::manage_instance_caches(dir.join("instances"))),
            ..Inner::default()
        }))
    }

    fn gate(&self, key: &str) -> Arc<RwLock<()>> {
        let mut locks = self.0.locks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
            return lock;
        }
        if locks.len() >= 4096 {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(RwLock::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub async fn lock(&self, key: &str) -> OwnedRwLockReadGuard<()> {
        self.gate(key).read_owned().await
    }

    pub(super) fn try_exclusive(
        &self,
        key: &str,
    ) -> Option<tokio::sync::OwnedRwLockWriteGuard<()>> {
        self.gate(key).try_write_owned().ok()
    }

    pub fn configure(&self, policy: CachePolicy) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.policy = policy;
        state.updated = None;
    }

    /// A dashboard poll never waits for a scan. All filesystem work, including
    /// preview/confirm, runs on blocking workers under a single job permit.
    pub(crate) fn read(&self, data_dir: &Path) -> Arc<Snapshot> {
        let state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        if state
            .updated
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
        {
            if let Ok(permit) = self.0.worker.clone().try_lock_owned() {
                let root = data_dir.to_owned();
                let cache = self.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    if let Err(e) = cache.run(root, Task::Refresh) {
                        log::warn!("cache snapshot failed: {e}");
                    }
                });
            }
        }
        state.snapshot.clone()
    }

    pub async fn maintain(&self, dir: &Path) -> Result<Value, String> {
        self.job(dir, Task::Maintain).await
    }

    pub async fn preview(&self, dir: &Path, key: Option<&str>) -> Result<Value, String> {
        self.job(dir, Task::Preview(scope(key)?)).await
    }

    pub async fn clean(&self, dir: &Path, key: Option<&str>, token: &str) -> Result<Value, String> {
        self.job(dir, Task::Clean(scope(key)?, token.to_owned()))
            .await
    }

    async fn job(&self, dir: &Path, task: Task) -> Result<Value, String> {
        let cache = self.clone();
        let root = dir.to_owned();
        let permit =
            tokio::time::timeout(Duration::from_secs(5), self.0.worker.clone().lock_owned())
                .await
                .map_err(|_| "缓存扫描进行中，请稍后重试")?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            cache.run(root, task)
        })
        .await
        .map_err(|e| {
            log::error!("cache worker error: {e}");
            "缓存任务异常".to_string()
        })?
    }

    fn run(&self, root: PathBuf, task: Task) -> Result<Value, String> {
        let policy = {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .preview
                .as_ref()
                .is_some_and(|p| p.created.elapsed() > PREVIEW_TTL)
            {
                state.preview = None;
            }
            state.policy.clone()
        };
        let mut pressure = Vec::new();
        let mut plan = match task {
            Task::Refresh => {
                self.scan(&root, None, None)?;
                return Ok(Value::Null);
            }
            Task::Clean(key, token) => {
                let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
                let preview = state
                    .preview
                    .take_if(|p| p.root == root && p.token == token && p.key == key)
                    .ok_or("预览已失效，请重新预览")?;
                preview.plan
            }
            Task::Preview(key) => {
                let mut planner = Planner::new(None);
                self.scan(&root, key.as_deref(), Some(&mut planner))?;
                let (plan, _) = planner.finish();
                let token = hex::encode(rand::random::<[u8; 16]>());
                let result = json!({
                    "token": token,
                    "bytes": plan.items.iter().map(Item::bytes).sum::<u64>(),
                    "files": plan.items.iter().map(Item::files).sum::<u64>(),
                    "skipped": plan.skipped,
                });
                self.0
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .preview = Some(Preview {
                    token,
                    root,
                    key,
                    created: Instant::now(),
                    plan,
                });
                return Ok(result);
            }
            Task::Maintain => {
                let mut planner = Planner::new(Some(&policy));
                self.scan(&root, None, Some(&mut planner))?;
                let (plan, extra) = planner.finish();
                pressure = extra;
                plan
            }
        };

        let mut files = 0;
        let mut bytes = 0;
        for item in plan.items {
            let (removed, size) = self.remove(&root, &item, &policy);
            files += removed;
            bytes += size;
            plan.skipped += item.files() - removed;
        }
        // Pressure cleanup is strictly opt-in, after ordinary quotas. Stop
        // on the first unreadable or recovered counter, and cap a pass at
        // the initial deficit even if free-space accounting lags behind.
        let mut pressure_files = 0;
        let threshold = policy.min_free_mib.saturating_mul(MIB);
        let mut budget = u64::MAX;
        for item in pressure {
            let Ok(free) = fs2::available_space(&root) else {
                break;
            };
            budget = budget.min(threshold.saturating_sub(free));
            if budget == 0 {
                break;
            }
            let (removed, size) = self.remove(&root, &item, &policy);
            files += removed;
            pressure_files += removed;
            bytes += size;
            budget = budget.saturating_sub(size);
            plan.skipped += item.files() - removed;
        }
        if files != 0 {
            self.scan(&root, None, None)?;
        }
        Ok(
            json!({"files": files, "bytes": bytes, "skipped": plan.skipped, "pressure_files":pressure_files}),
        )
    }

    fn scan(
        &self,
        root: &Path,
        scope: Option<&str>,
        mut plan: Option<&mut Planner<'_>>,
    ) -> Result<(), String> {
        let instances = root.join("instances");
        if !directory(root) || !directory(&instances) {
            return Err("缓存目录不可用".into());
        }
        // Instance previews do not read other installations, even for counts.
        if let Some(key) = scope {
            return self
                .scan_dir(&instances, key, plan)
                .map(|_| ())
                .map_err(|_| "实例缓存目录不可用".to_string());
        }

        let mut snapshot = Snapshot {
            free_bytes: fs2::available_space(root).ok(),
            ..Snapshot::default()
        };
        for item in fs::read_dir(&instances).map_err(|_| "无法扫描缓存目录")? {
            let Ok(dir) = item else {
                snapshot.partial = true;
                continue;
            };
            let key = dir.file_name().to_string_lossy().into_owned();
            if !is_valid_instance_id(&key) {
                continue;
            }
            let Ok(entry) = self.scan_dir(&instances, &key, plan.as_deref_mut()) else {
                snapshot.partial = true;
                continue;
            };
            snapshot.total_bytes = snapshot.total_bytes.saturating_add(entry.bytes);
            if snapshot.entries.len() < 4096 {
                snapshot.entries.push(entry);
            } else {
                snapshot.partial = true;
            }
        }
        snapshot.scanned_at = unix_now_secs();
        snapshot
            .entries
            .sort_unstable_by_key(|e| std::cmp::Reverse(e.bytes));
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        let threshold = state.policy.min_free_mib.saturating_mul(MIB);
        snapshot.low_space = snapshot.free_bytes.is_some_and(|n| n < threshold);
        state.snapshot = Arc::new(snapshot);
        state.updated = Some(Instant::now());
        Ok(())
    }

    fn scan_dir(
        &self,
        instances: &Path,
        key: &str,
        plan: Option<&mut Planner<'_>>,
    ) -> std::io::Result<Entry> {
        let dir = instances.join(key);
        let src = dir.join("src");
        if !directory(&dir) || !directory(&src) {
            return Err(std::io::Error::other("invalid cache directory"));
        }
        let mut entry = Entry {
            key: key.to_owned(),
            bytes: 0,
            files: 0,
        };
        // A busy instance still contributes to the global quota.
        let idle = plan.is_some() && self.try_exclusive(key).is_some();
        let mut managed_bytes = 0u64;
        let mut candidates = BinaryHeap::new();
        for file in fs::read_dir(&src)? {
            let file = file?;
            let meta = match file.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !meta.is_file() || is_link(&meta) {
                continue;
            }
            entry.files += 1;
            entry.bytes = entry.bytes.saturating_add(meta.len());
            let Some(plan) = plan.as_deref() else {
                continue;
            };
            let Ok(name) = file.file_name().into_string() else {
                continue;
            };
            if let Some(item) = candidate(&src, key, &name, meta) {
                managed_bytes = managed_bytes.saturating_add(item.bytes());
                if idle {
                    plan.consider(&mut candidates, item);
                }
            }
        }
        if let Some(plan) = plan {
            plan.add_directory(entry.files, managed_bytes, candidates);
        }
        Ok(entry)
    }

    fn remove(&self, root: &Path, item: &Item, policy: &CachePolicy) -> (u64, u64) {
        let Ok(_instance) = self.gate(&item.key).try_write_owned() else {
            return (0, 0);
        };
        let instances = root.join("instances");
        let dir = instances.join(&item.key);
        let src = dir.join("src");
        if !directory(root) || !directory(&instances) || !directory(&dir) || !directory(&src) {
            return (0, 0);
        }
        let path = src.join(&item.name);
        let Some(_entry) = video::try_cache_entry_lock(&path) else {
            return (0, 0);
        };
        let Ok(meta) = path.symlink_metadata() else {
            return (0, 0);
        };
        if candidate(&src, &item.key, &item.name, meta).as_ref() != Some(item)
            || self
                .0
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .policy
                != *policy
        {
            return (0, 0);
        }
        if let Err(e) = fs::remove_file(&path) {
            log::warn!("cache eviction skipped media file: {e}");
            return (0, 0);
        }
        if item.sidecar.is_some() {
            if let Err(e) = fs::remove_file(src.join(format!("{}.key", item.name))) {
                log::warn!("cache eviction could not remove paired sidecar: {e}");
                return (1, item.data.bytes);
            }
        }
        (item.files(), item.bytes())
    }
}

fn scope(key: Option<&str>) -> Result<Option<String>, String> {
    if key.is_some_and(|key| !is_valid_instance_id(key)) {
        return Err("无效的实例标识".into());
    }
    Ok(key.map(str::to_owned))
}

fn is_link(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_REPARSE_POINT includes junctions as well as symlinks.
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

fn missing(path: PathBuf) -> bool {
    matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

// The frontend can choose a hashed instance key, never a file name. Mirror the
// two writers in core. A sidecar is considered only with its matching video.
fn candidate(src: &Path, key: &str, name: &str, meta: fs::Metadata) -> Option<Item> {
    let (stem, ext) = name.rsplit_once('.')?;
    let data = Stamp::from_meta(meta)?;
    let sidecar = match ext {
        "mp4" | "m4s" | "ts" => {
            if stem.is_empty()
                || !stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || !missing(src.join(format!("{name}.part")))
                || !missing(src.join(format!("{name}.key.tmp")))
            {
                return None;
            }
            match src.join(format!("{name}.key")).symlink_metadata() {
                Ok(meta) => {
                    if !matches!(meta.len(), 32 | 48 | 64) {
                        return None;
                    }
                    Some(Stamp::from_meta(meta)?)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => return None,
            }
        }
        "jpg" | "gif" | "png" | "webp" | "heic" => {
            let hash = stem.strip_prefix("img_")?;
            if hash.len() != 64
                || !hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return None;
            }
            None
        }
        _ => return None,
    };
    Some(Item {
        key: key.into(),
        name: name.into(),
        data,
        sidecar,
    })
}

// Lower values are evicted first. Order by last use within each class, with
// stable tie-breakers so results are independent of read_dir traversal order.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Priority {
    ExpiredOrOverQuota,
    Global,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Ranked {
    priority: Priority,
    used: SystemTime,
    item: Item,
}

// Count every managed byte. Bound only the deletion plan: one heap for the
// current directory and one for the entire scan, regardless of directory count.
struct Planner<'a> {
    policy: Option<&'a CachePolicy>, // None for an explicit manual preview.
    now: SystemTime,
    limit: usize,
    total: u64,
    files: u64,
    candidates: BinaryHeap<Ranked>,
}

impl<'a> Planner<'a> {
    fn new(policy: Option<&'a CachePolicy>) -> Self {
        Self {
            policy,
            now: SystemTime::now(),
            limit: MAX_PLAN_ENTRIES,
            total: 0,
            files: 0,
            candidates: BinaryHeap::new(),
        }
    }

    fn consider(&self, local: &mut BinaryHeap<Ranked>, item: Item) {
        let used = item.last_use();
        if let Some(policy) = self.policy {
            let age = self.now.duration_since(used).unwrap_or_default();
            // Empty entries cannot relieve pressure or reduce quota usage.
            // They should only take a slot when idle expiry explicitly applies.
            if age < RECENT_GRACE
                || (item.bytes() == 0
                    && (policy.idle_days == 0
                        || age.as_secs() < u64::from(policy.idle_days) * 86400))
            {
                return;
            }
        }
        keep_best(
            local,
            Ranked {
                priority: Priority::Global,
                used,
                item,
            },
            self.limit,
        );
    }

    fn add_directory(&mut self, files: u64, mut bytes: u64, local: BinaryHeap<Ranked>) {
        self.files = self.files.saturating_add(files);
        self.total = self.total.saturating_add(bytes);
        // The oldest eligible prefix suffices: no single directory can
        // contribute more than the overall plan limit. Even if the global
        // quota is disabled, a later over-budget directory must get a turn.
        for mut row in local.into_sorted_vec() {
            if let Some(policy) = self.policy {
                let age = self.now.duration_since(row.used).unwrap_or_default();
                if (policy.idle_days != 0 && age.as_secs() >= u64::from(policy.idle_days) * 86400)
                    || bytes > policy.instance_mib.saturating_mul(MIB)
                {
                    bytes = bytes.saturating_sub(row.item.bytes());
                    row.priority = Priority::ExpiredOrOverQuota;
                } else if policy.global_mib == 0 && !policy.pressure_cleanup {
                    self.files = self.files.saturating_sub(row.item.files());
                    continue;
                }
            }
            keep_best(&mut self.candidates, row, self.limit);
        }
    }

    fn finish(mut self) -> (Plan, Vec<Item>) {
        let mut plan = Plan {
            items: Vec::new(),
            skipped: self.files,
        };
        let mut pressure = Vec::new();
        for row in self.candidates.into_sorted_vec() {
            let item = row.item;
            plan.skipped = plan.skipped.saturating_sub(item.files());
            let Some(policy) = self.policy else {
                plan.items.push(item);
                continue;
            };
            if row.priority == Priority::ExpiredOrOverQuota
                || (policy.global_mib > 0 && self.total > policy.global_mib.saturating_mul(MIB))
            {
                self.total = self.total.saturating_sub(item.bytes());
                plan.items.push(item);
            } else if policy.pressure_cleanup
                && policy.min_free_mib > 0
                && item.bytes() > 0
                && self.now.duration_since(row.used).unwrap_or_default() >= PRESSURE_IDLE
            {
                pressure.push(item);
            }
        }
        (plan, pressure)
    }
}

fn keep_best(heap: &mut BinaryHeap<Ranked>, row: Ranked, limit: usize) {
    if heap.len() < limit {
        heap.push(row);
    } else if let Some(mut last) = heap.peek_mut() {
        if row < *last {
            *last = row;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "00000000000000000000000000000001";
    const B: &str = "00000000000000000000000000000002";

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("novel-cache-{}", rand::random::<u64>()));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn src(&self, key: &str) -> PathBuf {
            let src = self.0.join("instances").join(key).join("src");
            fs::create_dir_all(&src).unwrap();
            src
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[tokio::test]
    async fn heic_cleanup_only_targets_content_addressed_comic_pages() {
        let root = Fixture::new();
        let dir = root.src(A);
        let image = format!("img_{}.heic", "1".repeat(64));
        fs::write(dir.join(&image), [1u8; 10]).unwrap();
        fs::write(dir.join("img_private.heic"), [2u8; 5]).unwrap();
        let cache = Cache::default();
        let preview = cache.preview(&root.0, Some(A)).await.unwrap();
        assert_eq!(preview["files"], 1);
        assert_eq!(preview["bytes"], 10);
        cache
            .clean(&root.0, Some(A), preview["token"].as_str().unwrap())
            .await
            .unwrap();
        assert!(!dir.join(&image).exists());
        assert!(dir.join("img_private.heic").is_file());
    }

    #[tokio::test]
    async fn preview_is_scoped_single_use_and_preserves_unknown_files() {
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        let image = format!("img_{}.jpg", "a".repeat(64));
        for name in [
            "example.mp4",
            image.as_str(),
            "x.mp4.part",
            "x.mp4",
            "orphan.mp4.key",
            "img_test.jpg",
            "device_pool.json",
            "bad.mp4",
            "bad.mp4.key.tmp",
        ] {
            fs::write(a.join(name), [1u8; 10]).unwrap();
        }
        fs::write(a.join("example.mp4.key"), [1u8; 32]).unwrap();
        fs::write(b.join("example.mp4"), [1u8; 10]).unwrap();
        let cache = Cache::default();
        assert!(cache.preview(&root.0, Some("../")).await.is_err());
        let result = cache.preview(&root.0, Some(A)).await.unwrap();
        let token = result["token"].as_str().unwrap();
        assert_eq!(result["files"], 3);
        assert_eq!(result["bytes"], 52);
        assert_eq!(result["skipped"], 7);
        assert!(cache.clean(&root.0, None, token).await.is_err());
        assert!(cache.clean(&root.0, Some(B), token).await.is_err());
        assert!(a.join("example.mp4").exists());
        let summary = cache.clean(&root.0, Some(A), token).await.unwrap();
        assert_eq!(summary["bytes"], 52);
        assert_eq!(summary["files"], 3);
        assert_eq!(fs::read_dir(&a).unwrap().count(), 7);
        assert!(!a.join("example.mp4.key").exists());
        assert!(!a.join("example.mp4").exists());
        assert!(!a.join(&image).exists());
        assert!(b.join("example.mp4").exists());
        assert!(cache.clean(&root.0, Some(A), token).await.is_err());
    }

    #[tokio::test]
    async fn confirm_rechecks_active_readers_finalizers_and_changed_files() {
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        fs::write(a.join("stream.mp4"), [42u8]).unwrap();
        fs::write(b.join("changed.ts"), [42u8]).unwrap();
        fs::write(b.join("finalizing.mp4"), [42u8]).unwrap();
        let cache = Cache::default();
        let preview = cache.preview(&root.0, None).await.unwrap();
        assert_eq!(preview["files"], 3);
        let _stream = cache.lock(A).await;
        let _download = video::try_cache_entry_lock(&b.join("finalizing.mp4")).unwrap();
        fs::write(b.join("changed.ts"), [42u8; 5]).unwrap();
        fs::write(b.join("new.m4s"), [42u8]).unwrap();
        let result = cache
            .clean(&root.0, None, preview["token"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(result["files"], 0);
        assert_eq!(result["skipped"], 3);
        assert!(a.join("stream.mp4").exists());
        assert_eq!(fs::read_dir(&b).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn low_space_cleanup_is_opt_in_and_respects_fresh_or_active_media() {
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        let cache = Cache::default();
        let legacy =
            json!({"global_mib":0, "instance_mib":512,"min_free_mib":16_777_216,"idle_days":0});
        let mut policy: CachePolicy = serde_json::from_value(legacy).unwrap();
        assert!(!policy.pressure_cleanup);
        cache.configure(policy.clone());
        let old = SystemTime::now() - PRESSURE_IDLE - Duration::from_secs(60);
        for path in [
            a.join("old.mp4"),
            a.join("pending.ts"),
            a.join("private.json"),
            b.join("playing.mp4"),
        ] {
            let f = fs::File::create(path).unwrap();
            f.set_len(512).unwrap();
            f.set_times(fs::FileTimes::new().set_modified(old).set_accessed(old))
                .unwrap();
        }
        fs::write(a.join("pending.ts.part"), b"partial").unwrap();
        fs::write(a.join("fresh.mp4"), b"fresh").unwrap();
        let _stream = cache.lock(B).await;
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 0);
        policy.pressure_cleanup = true;
        policy.min_free_mib = 0;
        cache.configure(policy.clone());
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 0);
        policy.min_free_mib = u64::MAX;
        cache.configure(policy);
        let result = cache.maintain(&root.0).await.unwrap();
        assert_eq!(result["files"], 1);
        assert_eq!(result["pressure_files"], 1);
        assert!(!a.join("old.mp4").exists());
        assert!(a.join("pending.ts").exists());
        assert!(a.join("fresh.mp4").exists());
        assert!(a.join("private.json").exists());
        assert!(b.join("playing.mp4").exists());
    }

    #[tokio::test]
    async fn busy_and_recent_media_consume_the_global_budget_without_being_removed() {
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        let cache = Cache::default();
        let _stream = cache.lock(A).await;
        cache.configure(CachePolicy {
            global_mib: 2,
            ..CachePolicy::default()
        });
        let playing = a.join("playing.mp4");
        let idle = b.join("idle.ts");
        let fresh = b.join("recent.ts");
        let old = SystemTime::now() - Duration::from_secs(600);
        for path in [&playing, &idle] {
            let file = fs::File::create(path).unwrap();
            file.set_len(MIB).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(old).set_accessed(old))
                .unwrap();
        }
        // Unknown files aren't managed. At exactly 2 MiB nothing should be evicted.
        fs::write(b.join("keep.json"), b"keep").unwrap();
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 0);
        fs::write(&fresh, b"new").unwrap();
        let result = cache.maintain(&root.0).await.unwrap();
        assert_eq!(result["files"], 1);
        assert_eq!(result["bytes"], MIB);
        assert!(playing.exists());
        assert!(fresh.exists());
        assert!(!idle.exists());
        assert!(b.join("keep.json").exists());
    }

    #[test]
    fn bounded_plan_counts_the_tail_and_prioritizes_late_over_budget_directories() {
        let root = Fixture::new();
        let cache = Cache::default();
        let instances = root.0.join("instances");
        let now = SystemTime::now();
        for (key, name, minutes, size) in [
            (A, "first.ts", 60, MIB),
            (B, "empty.ts", 90, 0),
            (B, "newer.ts", 10, MIB),
            (B, "older.ts", 30, MIB),
        ] {
            let time = now - Duration::from_secs(minutes * 60);
            let file = fs::File::create(root.src(key).join(name)).unwrap();
            file.set_len(size).unwrap();
            file.set_times(fs::FileTimes::new().set_modified(time).set_accessed(time))
                .unwrap();
        }
        let selected = |instance_mib, global_mib, order: [&str; 2]| {
            let policy = CachePolicy {
                instance_mib,
                global_mib,
                ..CachePolicy::default()
            };
            let mut planner = Planner::new(Some(&policy));
            planner.limit = 1;
            for key in order {
                cache.scan_dir(&instances, key, Some(&mut planner)).unwrap();
                assert!(planner.candidates.len() <= 1);
            }
            assert_eq!(planner.total, 3 * MIB);
            let (mut plan, _) = planner.finish();
            assert_eq!(plan.items.len(), 1);
            plan.items.pop().unwrap().name
        };
        for order in [[A, B], [B, A]] {
            // B exceeds its own quota despite only one item fitting in the plan.
            // Its eviction satisfies the global budget without touching A.
            assert_eq!(selected(1, 2, order), "older.ts");
            assert_eq!(selected(1, 0, order), "older.ts");
            // Without per-instance pressure, choose the globally oldest entry.
            assert_eq!(selected(2, 2, order), "first.ts");
        }
    }

    #[tokio::test]
    async fn quotas_evict_per_instance_before_global_and_respect_idle_times() {
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        let cache = Cache::default();
        let old = |file: PathBuf, minutes: u64| {
            let moment = SystemTime::now() - Duration::from_secs(minutes * 60);
            let f = fs::File::create(&file).unwrap();
            f.set_len(MIB).unwrap();
            f.set_times(
                fs::FileTimes::new()
                    .set_modified(moment)
                    .set_accessed(moment),
            )
            .unwrap();
        };
        old(b.join("oldest.ts"), 72 * 60);
        old(a.join("first.mp4"), 40);
        old(a.join("second.mp4"), 20);
        old(a.join("third.mp4"), 10);
        cache.configure(CachePolicy {
            instance_mib: 2,
            global_mib: 3,
            min_free_mib: u64::MAX,
            idle_days: 0,
            pressure_cleanup: false,
        });
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 1);
        assert!(cache.read(&root.0).low_space);
        assert!(!a.join("first.mp4").exists());
        assert!(b.join("oldest.ts").exists());
        cache.configure(CachePolicy {
            instance_mib: 20,
            global_mib: 2,
            ..CachePolicy::default()
        });
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 1);
        assert!(!b.join("oldest.ts").exists());
        old(a.join("expired.mp4"), 2 * 24 * 60);
        old(a.join("recent.mp4"), 1);
        cache.configure(CachePolicy {
            idle_days: 1,
            ..CachePolicy::default()
        });
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 1);
        assert!(!a.join("expired.mp4").exists());
        cache.configure(CachePolicy {
            instance_mib: 1,
            ..CachePolicy::default()
        });
        assert_eq!(cache.maintain(&root.0).await.unwrap()["files"], 2);
        assert!(a.join("recent.mp4").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn skips_links_and_replaced_ancestors() {
        use std::os::unix::fs::symlink;
        let root = Fixture::new();
        let a = root.src(A);
        let b = root.src(B);
        let file = a.join("keep.mp4");
        fs::write(&file, [42u8]).unwrap();
        symlink(&file, b.join("link.mp4")).unwrap();
        let cache = Cache::default();
        let preview = cache.preview(&root.0, None).await.unwrap();
        assert_eq!(preview["files"], 1);
        let moved = root.0.join("moved");
        fs::rename(&a, &moved).unwrap();
        symlink(&moved, &a).unwrap();
        let result = cache
            .clean(&root.0, None, preview["token"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(result["files"], 0);
        assert!(file.exists());
    }
}
