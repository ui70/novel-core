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

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fqapi_core::config::Config;
use fqapi_core::device::DevicePool;
use fqapi_core::endpoints::{Ctx, Server};
use fqapi_core::filter::FilterManager;
use fqapi_core::sign::Manager;
use fqapi_core::upstream::UpstreamClient;

use crate::auth::{instance_dir_key, is_valid_instance_id};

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
}

impl InstanceHandle {
    pub fn pool(&self) -> &Arc<DevicePool> {
        &self.pool
    }

    pub async fn retire(&self) {
        self.pool.retire().await;
    }
}

struct RegistryInner {
    entries: HashMap<String, Arc<InstanceHandle>>,
    last_used: HashMap<String, u64>,
    seq: u64,
}

pub struct InstanceRegistry {
    data_dir: PathBuf,
    max_instances: usize,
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
            max_instances: max_instances.max(1),
            core_cfg,
            mock_origin: None,
            use_runtime_pool: true,
            inner: Mutex::new(RegistryInner {
                entries: HashMap::new(),
                last_used: HashMap::new(),
                seq: 0,
            }),
            create_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Test registry: plain pools, optional mock upstream origin.
    pub fn for_test(data_dir: PathBuf, max_instances: usize, mock_origin: Option<String>) -> Self {
        InstanceRegistry {
            data_dir,
            max_instances: max_instances.max(1),
            core_cfg: Arc::new(Config::default()),
            mock_origin,
            use_runtime_pool: false,
            inner: Mutex::new(RegistryInner {
                entries: HashMap::new(),
                last_used: HashMap::new(),
                seq: 0,
            }),
            create_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn paths_for(&self, instance: &str) -> InstancePaths {
        InstancePaths::for_instance(&self.data_dir, instance)
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn contains(&self, instance: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .contains_key(instance)
    }

    fn touch(inner: &mut RegistryInner, instance: &str) {
        inner.seq += 1;
        let seq = inner.seq;
        inner.last_used.insert(instance.to_string(), seq);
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
            if let Some(handle) = inner.entries.get(instance).cloned() {
                Self::touch(&mut inner, instance);
                return Ok(handle);
            }
        }

        let _create_guard = self.create_lock.lock().await;

        // Re-check: another request may have created it while we waited.
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(handle) = inner.entries.get(instance).cloned() {
                Self::touch(&mut inner, instance);
                return Ok(handle);
            }
        }

        let handle = Arc::new(self.create_instance(instance).await?);

        let evicted = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.entries.insert(instance.to_string(), handle.clone());
            Self::touch(&mut inner, instance);
            let mut evicted = Vec::new();
            while inner.entries.len() > self.max_instances {
                // Least-recently-used entry other than the one just created
                // (which is most-recent by construction; the explicit
                // exclusion keeps max_instances == 1 correct too).
                let victim = inner
                    .last_used
                    .iter()
                    .filter(|(id, _)| id.as_str() != instance)
                    .min_by_key(|(_, seq)| *seq)
                    .map(|(id, _)| id.clone());
                let Some(victim) = victim else { break };
                inner.last_used.remove(&victim);
                if let Some(old) = inner.entries.remove(&victim) {
                    evicted.push(old);
                }
            }
            evicted
        };

        for old in evicted {
            log::info!(
                "evicting least-recently-used instance {} (registry cap {})",
                instance_dir_key(&old.instance),
                self.max_instances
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

        let pool = match (&self.mock_origin, self.use_runtime_pool) {
            (Some(origin), _) => {
                DevicePool::with_mock_origin(&paths.pool_path, origin.clone()).await?
            }
            (None, true) => DevicePool::for_runtime(&paths.pool_path).await?,
            (None, false) => DevicePool::new(&paths.pool_path).await?,
        };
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
        })
    }

    /// Retires every live pool (graceful shutdown). Directories and pool
    /// files stay on disk for the next start.
    pub async fn retire_all(&self) {
        let handles: Vec<Arc<InstanceHandle>> = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.last_used.clear();
            inner.entries.drain().map(|(_, h)| h).collect()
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
