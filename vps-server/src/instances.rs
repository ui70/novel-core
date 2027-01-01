//! Per-install-instance isolation registry.
//!
//! Every client install carries a 32-hex instance ID (bound into the HMAC
//! signature / signed-media capability). Each instance gets its own
//! `fqapi_core` `Server` with an independent `DevicePool` (upstream device
//! identity/session is never shared between installs), its own `src/`
//! media cache, and its own `config/` directory:
//!
//! ```text
//! $NOVEL_CORE_DATA_DIR/instances/<sha256(instance)[..32]>/
//!     config/device_pool.json
//!     config/filter.json
//!     src/
//! ```
//!
//! Personal-data routes (shelf import, history, comment config, …) are
//! device-bound, so they inherit this isolation from the pool. Account
//! routes and device writes stay behind their existing fail-closed gates
//! in `app.rs`.
//!
//! Process-wide shared state is limited to the pool-encryption key
//! (`pool_crypto`, provisioned once in `main`) and the upstream App
//! identity (`set_upstream_identity` from the shared `config.json`): a
//! crypto key and an App-version profile, neither of which mixes one
//! install's data into another's. Each `device_pool.json` is still a
//! separate file per instance.
//!
//! Instances are created lazily on first authenticated request and kept in
//! an LRU registry capped by `NOVEL_CORE_MAX_INSTANCES` (default 128).
//! Evicting the least-recently-used instance retires its pool (no further
//! commits to its pool file); its directory stays on disk, so a returning
//! install reloads its own pool/cache. Rate-limit buckets live in
//! `rate_limit.rs` and outlive eviction briefly (idle TTL), so eviction
//! cannot be used to reset a bucket.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fqapi_core::config::Config;
use fqapi_core::device::DevicePool;
use fqapi_core::endpoints::{Ctx, Server};
use fqapi_core::filter::FilterManager;
use fqapi_core::sign::Manager;
use fqapi_core::upstream::UpstreamClient;
use serde_json::{json, Value};

use crate::auth::{instance_dir_key, is_valid_instance_id, unix_now_secs};
use crate::pool_observation::{Activity, PoolTelemetry};

/// On-disk layout for one instance. Derived only from the hashed instance
/// ID, never from client-controlled path segments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstancePaths {
    pub root: PathBuf,
    pub config_dir: PathBuf,
    pub pool_path: PathBuf,
    pub filter_path: PathBuf,
    pub src_dir: PathBuf,
}

impl InstancePaths {
    pub fn for_instance(data_dir: &std::path::Path, instance: &str) -> Self {
        let root = data_dir.join("instances").join(instance_dir_key(instance));
        let config_dir = root.join("config");
        InstancePaths {
            pool_path: config_dir.join("device_pool.json"),
            filter_path: config_dir.join("filter.json"),
            src_dir: root.join("src"),
            config_dir,
            root,
        }
    }
}

/// One live instance: its own core server + pool, plus where its state
/// lives. Cloning the `Arc` keeps an in-flight request alive across LRU
/// eviction; the retired pool refuses further file commits, so a
/// re-created instance for the same install cannot be overwritten by the
/// evicted one.
pub struct InstanceHandle {
    pub instance: String,
    pub paths: InstancePaths,
    pub server: Arc<Server>,
    pool: Arc<DevicePool>,
    pub(crate) activity: Arc<Activity>,
}

impl InstanceHandle {
    pub fn pool(&self) -> &Arc<DevicePool> {
        &self.pool
    }

    pub async fn retire(&self) {
        self.pool.retire().await;
    }
}

#[derive(Clone)]
struct RegistryEntry {
    handle: Arc<InstanceHandle>,
    seq: u64,
    last_seen: i64,
    requests: u64,
}

struct RegistryInner {
    entries: HashMap<String, RegistryEntry>,
    changes: VecDeque<PoolChange>,
    max_instances: usize,
    seq: u64,
}

pub(crate) struct PoolChange {
    pub key: String,
    pub kind: &'static str,
    pub time: i64,
}

pub(crate) struct PoolReading {
    pub key: String,
    pub last_seen: i64,
    pub count: usize,
    pub encrypted: bool,
    pub telemetry: PoolTelemetry,
}

impl RegistryInner {
    // Preserve short-lived pools between samples without retaining handles.
    fn changed(&mut self, instance: &str, kind: &'static str) {
        if self.changes.len() == 1024 {
            self.changes.pop_front();
        }
        self.changes.push_back(PoolChange {
            key: instance_dir_key(instance),
            kind,
            time: unix_now_secs(),
        });
    }

    fn trim(&mut self) -> Vec<Arc<InstanceHandle>> {
        let count = self.entries.len().saturating_sub(self.max_instances);
        if count == 0 {
            return Vec::new();
        }
        let mut candidates: Vec<_> = self
            .entries
            .iter()
            .map(|(key, e)| (e.seq, key.clone()))
            .collect();
        candidates.select_nth_unstable(count);
        candidates
            .into_iter()
            .take(count)
            .filter_map(|(_, key)| {
                let entry = self.entries.remove(&key)?;
                self.changed(&key, "unloaded");
                Some(entry.handle)
            })
            .collect()
    }
    fn touch(&mut self, instance: &str) -> Option<Arc<InstanceHandle>> {
        let entry = self.entries.get_mut(instance)?;
        self.seq += 1;
        entry.seq = self.seq;
        entry.last_seen = unix_now_secs();
        entry.requests += 1;
        Some(entry.handle.clone())
    }
}

pub struct InstanceRegistry {
    data_dir: PathBuf,
    core_cfg: Arc<Config>,
    /// Test hook: redirect registration/upstream traffic to a mock origin
    /// and use the non-strict pool constructor (no provisioned pool key).
    mock_origin: Option<String>,
    /// Production: `DevicePool::for_runtime` (Linux fails closed without
    /// the provisioned encryption key). Tests use `DevicePool::new`.
    use_runtime_pool: bool,
    inner: Mutex<RegistryInner>,
    /// Serializes lazy creation so two concurrent first requests for one
    /// instance cannot build two pools over the same file. Hits on
    /// existing instances never wait on this lock.
    create_lock: tokio::sync::Mutex<()>,
}

impl InstanceRegistry {
    /// Production registry: strict runtime pools, real upstream.
    pub fn for_runtime(data_dir: PathBuf, max_instances: usize, core_cfg: Arc<Config>) -> Self {
        InstanceRegistry {
            data_dir,
            core_cfg,
            mock_origin: None,
            use_runtime_pool: true,
            inner: Mutex::new(RegistryInner {
                max_instances: max_instances.max(1),
                entries: HashMap::new(),
                changes: VecDeque::new(),
                seq: 0,
            }),
            create_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Test registry: plain pools, optional mock upstream origin.
    pub fn for_test(data_dir: PathBuf, max_instances: usize, mock_origin: Option<String>) -> Self {
        InstanceRegistry {
            data_dir,
            core_cfg: Arc::new(Config::default()),
            mock_origin,
            use_runtime_pool: false,
            inner: Mutex::new(RegistryInner {
                max_instances: max_instances.max(1),
                entries: HashMap::new(),
                changes: VecDeque::new(),
                seq: 0,
            }),
            create_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn paths_for(&self, instance: &str) -> InstancePaths {
        InstancePaths::for_instance(&self.data_dir, instance)
    }

    pub(crate) async fn resize(&self, limit: usize) {
        let _create_guard = self.create_lock.lock().await;
        let evicted = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.max_instances = limit.max(1);
            inner.trim()
        };
        for old in evicted {
            old.retire().await;
        }
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    pub fn limit(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_instances
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn loaded_keys(&self) -> Vec<String> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .keys()
            .map(|instance| instance_dir_key(instance))
            .collect()
    }

    pub(crate) fn loaded_activity(&self) -> HashMap<String, i64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .iter()
            .map(|(instance, entry)| (instance_dir_key(instance), entry.last_seen))
            .collect()
    }

    /// Prevent creation or retirement during the final on-disk check.
    pub(crate) fn try_hold_unloaded(&self, key: &str) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self.create_lock.try_lock().ok()?;
        (!self.loaded_keys().iter().any(|loaded| loaded == key)).then_some(guard)
    }

    pub fn contains(&self, instance: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .contains_key(instance)
    }

    pub(crate) async fn sample_pools(
        &self,
    ) -> Result<(VecDeque<PoolChange>, Vec<PoolReading>), tokio::task::JoinError> {
        let (changes, entries) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entries = inner.entries.values().cloned().collect::<Vec<_>>();
            (std::mem::take(&mut inner.changes), entries)
        };
        let mut samples = Vec::with_capacity(entries.len());
        for entry in entries {
            let handle = entry.handle;
            samples.push((
                instance_dir_key(&handle.instance),
                entry.last_seen,
                handle.pool.ready_count().await,
                handle.activity.clone(),
                handle.paths.pool_path.clone(),
            ));
        }
        let encrypted = self.use_runtime_pool && cfg!(target_os = "linux");
        tokio::task::spawn_blocking(move || {
            let readings = samples
                .into_iter()
                .map(|(key, last_seen, count, activity, path)| PoolReading {
                    key,
                    last_seen,
                    count,
                    encrypted,
                    telemetry: activity.snapshot(&path, count),
                })
                .collect();
            (changes, readings)
        })
        .await
    }

    /// Copy the loaded entries without refreshing LRU order or creating
    /// instances. Never hold the registry lock across a pool operation.
    pub async fn snapshot(&self) -> Vec<Value> {
        let mut entries: Vec<_> = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.entries.values().cloned().collect()
        };
        entries.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.seq));
        let mut rows = Vec::with_capacity(entries.len());
        for entry in entries {
            let status = entry.handle.pool.status().await;
            rows.push(json!({
                "key": instance_dir_key(&entry.handle.instance),
                "last_seen": entry.last_seen,
                "requests": entry.requests,
                "devices": status["ready"],
                "device_pool": status,
                "min_devices": status["min_pool_size"],
                "max_devices": status["max_pool_size"],
            }));
        }
        rows
    }

    /// Returns the live handle for `instance`, lazily creating its
    /// directories, pool, filter manager, and core server on first use.
    /// Creating beyond the cap evicts (and retires) the
    /// least-recently-used other instance.
    pub async fn get_or_create(&self, instance: &str) -> Result<Arc<InstanceHandle>, String> {
        if !is_valid_instance_id(instance) {
            return Err("invalid instance id".to_string());
        }

        // Fast path: existing instance.
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = inner.touch(instance) {
                return Ok(handle);
            }
        }

        let _create_guard = self.create_lock.lock().await;

        // Re-check: another request may have created it while we waited.
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = inner.touch(instance) {
                return Ok(handle);
            }
        }

        let handle = Arc::new(self.create_instance(instance).await.inspect_err(|_| {
            self.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .changed(instance, "load_failed");
        })?);

        let evicted = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.seq += 1;
            let seq = inner.seq;
            inner.changed(instance, "loaded");
            inner.entries.insert(
                instance.to_string(),
                RegistryEntry {
                    handle: handle.clone(),
                    seq,
                    last_seen: unix_now_secs(),
                    requests: 1,
                },
            );
            inner.trim()
        };

        for old in evicted {
            log::info!(
                "evicting least-recently-used instance {}",
                instance_dir_key(&old.instance)
            );
            old.retire().await;
        }

        Ok(handle)
    }

    async fn create_instance(&self, instance: &str) -> Result<InstanceHandle, String> {
        let paths = self.paths_for(instance);
        std::fs::create_dir_all(&paths.config_dir).map_err(|e| {
            format!(
                "create instance config dir {}: {e}",
                paths.config_dir.display()
            )
        })?;
        std::fs::create_dir_all(&paths.src_dir)
            .map_err(|e| format!("create instance src dir {}: {e}", paths.src_dir.display()))?;

        // The non-strict core can move a corrupt file aside during loading.
        let existed = paths.pool_path.try_exists().unwrap_or(false);
        let pool = match (&self.mock_origin, self.use_runtime_pool) {
            (Some(origin), _) => {
                DevicePool::with_mock_origin(&paths.pool_path, origin.clone()).await?
            }
            (None, true) => DevicePool::for_runtime(&paths.pool_path).await?,
            (None, false) => DevicePool::new(&paths.pool_path).await?,
        };
        let activity = Arc::new(Activity::new(existed && !paths.pool_path.exists()));
        let signer = Manager::new();
        let up = match &self.mock_origin {
            Some(origin) => UpstreamClient::with_mock_origin(pool.clone(), signer, origin.clone())?,
            None => UpstreamClient::new(pool.clone(), signer)?,
        };
        // Filter config is per-instance: instances/<hash>/config/filter.json
        // (missing file = no-op, same as the shared layout before).
        let filters = Arc::new(FilterManager::load_with_base(
            &paths.filter_path.to_string_lossy(),
            &paths.root.to_string_lossy(),
        )?);

        let ctx = Arc::new(Ctx {
            up: Arc::new(up),
            pool: pool.clone(),
            cfg: self.core_cfg.clone(),
            src_dir: paths.src_dir.to_string_lossy().into_owned(),
            filters,
        });
        log::info!(
            "created instance {} (pool {}, src {})",
            instance_dir_key(instance),
            paths.pool_path.display(),
            paths.src_dir.display()
        );
        Ok(InstanceHandle {
            instance: instance.to_string(),
            paths,
            server: Arc::new(Server::new(ctx)),
            pool,
            activity,
        })
    }

    /// Retires every live pool (graceful shutdown). Directories and pool
    /// files stay on disk for the next start.
    pub async fn retire_all(&self) {
        let handles: Vec<Arc<InstanceHandle>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner
                .entries
                .drain()
                .map(|(_, entry)| entry.handle)
                .collect()
        };
        for handle in handles {
            handle.retire().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static DIR_SEQ: AtomicU64 = AtomicU64::new(0);
    const INST_A: &str = "0123456789abcdef0123456789abcdef";
    const INST_B: &str = "fedcba9876543210fedcba9876543210";
    const INST_C: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = DIR_SEQ.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "vps-instances-test-{tag}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn paths_follow_hashed_layout() {
        let paths = InstancePaths::for_instance(std::path::Path::new("/data"), INST_A);
        let key = instance_dir_key(INST_A);
        assert_eq!(paths.root, PathBuf::from(format!("/data/instances/{key}")));
        assert_eq!(
            paths.pool_path,
            PathBuf::from(format!("/data/instances/{key}/config/device_pool.json"))
        );
        assert_eq!(
            paths.filter_path,
            PathBuf::from(format!("/data/instances/{key}/config/filter.json"))
        );
        assert_eq!(
            paths.src_dir,
            PathBuf::from(format!("/data/instances/{key}/src"))
        );
        // Raw instance ID never appears in the path.
        assert!(!paths.root.to_string_lossy().contains(INST_A));
    }

    #[tokio::test]
    async fn two_instances_get_isolated_pools_and_dirs() {
        let dir = TempDir::new("isolated");
        let registry = InstanceRegistry::for_test(dir.0.clone(), 128, None);

        let a = registry.get_or_create(INST_A).await.unwrap();
        let b = registry.get_or_create(INST_B).await.unwrap();

        assert_ne!(a.paths.root, b.paths.root);
        assert_ne!(a.paths.pool_path, b.paths.pool_path);
        assert_ne!(a.paths.src_dir, b.paths.src_dir);
        assert_ne!(a.paths.filter_path, b.paths.filter_path);
        assert!(a.paths.config_dir.is_dir());
        assert!(a.paths.src_dir.is_dir());
        assert!(b.paths.config_dir.is_dir());
        assert!(b.paths.src_dir.is_dir());
        // Distinct pool objects (no shared upstream identity/session) and
        // distinct core servers.
        assert!(!Arc::ptr_eq(a.pool(), b.pool()));
        assert!(!Arc::ptr_eq(&a.server, &b.server));
        assert_eq!(a.server.ctx.src_dir, a.paths.src_dir.to_string_lossy());
        assert_eq!(b.server.ctx.src_dir, b.paths.src_dir.to_string_lossy());

        // Same instance returns the same handle (no second pool on the file).
        let a2 = registry.get_or_create(INST_A).await.unwrap();
        assert!(Arc::ptr_eq(&a, &a2));
        assert_eq!(registry.len(), 2);

        registry.retire_all().await;
        assert!(registry.is_empty());
        assert!(a.pool().is_retired());
        assert!(b.pool().is_retired());
    }

    #[tokio::test]
    async fn lru_eviction_retires_least_recently_used() {
        let dir = TempDir::new("lru");
        let registry = InstanceRegistry::for_test(dir.0.clone(), 2, None);

        let a = registry.get_or_create(INST_A).await.unwrap();
        let b = registry.get_or_create(INST_B).await.unwrap();
        // Touch A so B becomes least-recently-used.
        let _ = registry.get_or_create(INST_A).await.unwrap();
        let rows = registry.snapshot().await;
        assert_eq!(rows[0]["key"], instance_dir_key(INST_A));
        assert_eq!(rows[0]["requests"], 2);
        assert_eq!(rows[1]["key"], instance_dir_key(INST_B));
        assert_eq!(rows[1]["requests"], 1);
        let c = registry.get_or_create(INST_C).await.unwrap();

        assert_eq!(registry.len(), 2);
        assert!(registry.contains(INST_A));
        assert!(!registry.contains(INST_B));
        assert!(registry.contains(INST_C));
        assert!(b.pool().is_retired(), "evicted pool must be retired");
        assert!(!a.pool().is_retired());
        assert!(!c.pool().is_retired());
        // Evicted instance's directory stays on disk for its return.
        assert!(b.paths.root.is_dir());

        // Returning instance is re-created fresh (new pool, same paths).
        let b2 = registry.get_or_create(INST_B).await.unwrap();
        assert_eq!(b2.paths, b.paths);
        assert!(!Arc::ptr_eq(b.pool(), b2.pool()));
        assert!(!b2.pool().is_retired());
    }

    #[tokio::test]
    async fn invalid_instance_id_is_rejected() {
        let dir = TempDir::new("invalid");
        let registry = InstanceRegistry::for_test(dir.0.clone(), 128, None);
        assert!(registry.get_or_create("../etc/passwd").await.is_err());
        assert!(registry.get_or_create("").await.is_err());
        assert!(registry.is_empty());
    }
}
