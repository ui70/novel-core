//! Persistent device pool plus the registration flow (`register` submodule).
//!
//! Differences from the Go original (recorded in the migration contract):
//! registration is never performed while the pool lock is held, and saves are
//! serialized from snapshot through publication under the retirement gate.

pub mod crypto;
pub mod pool_crypto;
pub mod register;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use register::{Registrar, RegistrationError};

pub const MIN_POOL_SIZE: usize = 5;
pub const MAX_POOL_SIZE: usize = 20;

/// How often usage counters (`last_used`, `use_count`) are written back.
///
/// Only the write-back of usage hints is debounced; device additions,
/// replacements and removals still commit immediately.
const USAGE_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Distinguishes concurrent pool instances in temp file names.
static POOL_INSTANCES: AtomicU64 = AtomicU64::new(0);

/// Owns the final file commit and the retirement decision.
///
/// A retired pool must not be able to replace the device file after the next
/// instance has taken over. The guarantee comes from *one* mechanism: the gate
/// lock is held for the whole write + rename, and `retire()` takes the same
/// lock. Therefore, once `retire()` returns, every commit that had started has
/// finished its rename, and every commit that has not started yet will observe
/// `retired` and refuse. Re-reading `retired` next to the rename would not be
/// enough on its own - the flag and the rename have to be mutually exclusive.
///
/// The commit itself runs in its own task (see `DevicePool::save`): dropping
/// the caller's future detaches it instead of releasing the lock while a
/// blocking file operation is still queued.
struct CommitGate {
    lock: Mutex<()>,
    retired: AtomicBool,
    /// Per-instance counter for temp file names. Two pools in the same process
    /// share a runtime directory, so a fixed `<file>.tmp` would let one
    /// instance's temp file be renamed by the other.
    instance: u64,
    tmp_seq: AtomicU64,
}

impl CommitGate {
    fn new() -> Self {
        CommitGate {
            lock: Mutex::new(()),
            retired: AtomicBool::new(false),
            instance: POOL_INSTANCES.fetch_add(1, Ordering::SeqCst),
            tmp_seq: AtomicU64::new(0),
        }
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    // Caller owns the retirement gate for the snapshot, write and publication.
    async fn write_locked(
        &self,
        file: &Path,
        data: &[u8],
        plaintext_without_key: bool,
    ) -> Result<(), String> {
        // pool_crypto's contract is that an encrypted pool file is never
        // silently overwritten with plaintext - that would destroy the device
        // identities with no way back. The pool is deliberately *left in place*
        // on the no-key load path (so a later session that does get the key can
        // still decrypt it), which makes this write the destructive step. The
        // move-aside is self-limiting: once the path is gone the check stops
        // matching and the documented plaintext fallback proceeds.
        if plaintext_without_key {
            back_up_encrypted_pool_file(file).await?;
        }
        if let Some(parent) = file.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let tmp = PathBuf::from(format!(
            "{}.{}.{}.tmp",
            file.display(),
            self.instance,
            self.tmp_seq.fetch_add(1, Ordering::SeqCst)
        ));
        if let Err(e) = tokio::fs::write(&tmp, data).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e.to_string());
        }
        // The lock is still held, so a concurrent `retire()` is blocked here
        // rather than setting the flag between the check and the rename.
        match tokio::fs::rename(&tmp, file).await {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = tokio::fs::remove_file(&tmp).await;
                Err(e.to_string())
            }
        }
    }
}

/// Moves an encrypted pool file aside just before a plaintext save would
/// clobber it; a no-op when the file is missing or already plaintext.
async fn back_up_encrypted_pool_file(file: &Path) -> Result<(), String> {
    match tokio::fs::read(file).await {
        Ok(data) if pool_crypto::pool_file_is_encrypted(&data) => {
            DevicePool::backup_corrupt_file(file, "encrypted without a key").await
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("pool_storage: read failed ({:?})", e.kind())),
    }
}

/// One registered device in the pool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Device {
    pub device_id: String,
    pub install_id: String,
    pub secret_key: String,
    pub platform: String,
    pub status: String,
    pub created_time: String,
    pub last_used: String,
    pub use_count: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cdid: String,
    /// OpenUDID generated when this pool entry registered.
    /// Older pool files may omit it. Generic request expansion uses this
    /// entry's `device_id` when it is empty, without changing the stored value.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub openudid: String,
    /// The upstream `version_code` this device was registered with.
    ///
    /// It is what makes a changed identity observable: the pool retires the
    /// devices that were registered under the previous version instead of
    /// handing them out for a version they never claimed. `serde(default)`
    /// keeps pools written before this field existed loadable; those devices
    /// carry an empty value, which is treated as "unknown" and kept (see
    /// `DevicePool::build`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub registered_version_code: String,
}

/// The on-disk JSON shape (mirrors device_pool.json).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PoolFile {
    #[serde(default)]
    android: Vec<Device>,
    #[serde(default)]
    last_update: String,
}

#[derive(Debug, Default)]
struct PoolState {
    devices: Vec<Device>,
    retired_versions: usize,
    version: u64,
    last_update: String,
    /// Usage counters changed since the last snapshot was taken.
    dirty: bool,
    /// When the last snapshot was taken; bounds how often usage-only updates
    /// are written back.
    last_save: Option<Instant>,
}

// Only automatic registration shares this window. Manual maintenance and
// upstream admission control retain their own semantics. Never persist errors.
#[derive(Debug, Default)]
struct RetryWindow {
    failures: u32,
    generation: u64,
    until: Option<Instant>,
    reason: String,
}

impl RetryWindow {
    fn fail(&mut self, now: Instant, generation: u64, reason: String) {
        if self.generation != generation {
            self.failures = 0;
        }
        let seconds = (1_u64 << self.failures.min(5)).min(30);
        self.failures = self.failures.saturating_add(1);
        self.generation = generation;
        self.until = Some(now + Duration::from_secs(seconds));
        self.reason = reason;
    }

    fn remaining(&self, now: Instant) -> u64 {
        if self.generation != crate::network::policy().generation {
            return 0;
        }
        self.until
            .and_then(|until| until.checked_duration_since(now))
            .filter(|d| !d.is_zero())
            .map_or(0, |d| d.as_secs() + u64::from(d.subsec_nanos() != 0))
    }
}

fn retry_window(lock: &std::sync::Mutex<RetryWindow>) -> std::sync::MutexGuard<'_, RetryWindow> {
    lock.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct RegistrationAttempt<'a> {
    retry: &'a std::sync::Mutex<RetryWindow>,
    generation: u64,
    armed: bool,
}

impl Drop for RegistrationAttempt<'_> {
    fn drop(&mut self) {
        if self.armed {
            retry_window(self.retry).fail(
                Instant::now(),
                self.generation,
                "registration interrupted".into(),
            );
        }
    }
}

impl Device {
    fn usable(&self) -> bool {
        // Old pools may use opaque identifiers. Reject blank and all-zero
        // registration placeholders without reformatting existing pins.
        let has_id = |id: &str| id.trim().bytes().any(|b| b != b'0');
        self.status == "active"
            && self.secret_key.len() == 32
            && self.secret_key.bytes().all(|b| b.is_ascii_hexdigit())
            && has_id(&self.device_id)
            && has_id(&self.install_id)
    }
}

impl PoolState {
    /// Apply the same insertion to a private snapshot and, only after
    /// successful persistence, to the live list. Existing entries may have
    /// accumulated usage or been quarantined during the write.
    fn insert(devices: &mut Vec<Device>, device: Device) -> Result<(), String> {
        if let Some(old) = devices.iter_mut().find(|d| d.device_id == device.device_id) {
            if old.usable() {
                return Err("duplicate registered device".into());
            }
            *old = device;
        } else if let Some(slot) = devices.iter_mut().find(|d| !d.usable()) {
            *slot = device;
        } else if devices.len() < MAX_POOL_SIZE {
            devices.push(device);
        } else {
            return Err("device pool at capacity".into());
        }
        Ok(())
    }

    fn ready(&self) -> usize {
        self.devices.iter().filter(|d| d.usable()).count()
    }
}

// A caller and its detached candidate commit share one maintenance permit.
// If the caller is cancelled, a waiter still has to observe publication (or
// failure) before deciding whether another registration is needed.
type MaintenancePermit = Arc<tokio::sync::OwnedMutexGuard<()>>;

pub struct DevicePool {
    file: PathBuf,
    strict_key: Option<zeroize::Zeroizing<[u8; 32]>>,
    /// Shared with detached commits so a cancelled caller cannot strand a write.
    state: Arc<Mutex<PoolState>>,
    // Drop cannot await the pool lock. Hold this lock only for synchronous
    // cooldown bookkeeping, never across an await or while acquiring state.
    retry: Arc<std::sync::Mutex<RetryWindow>>,
    registrar: Registrar,
    /// Serializes network registration without holding the pool lock.
    register_lock: Mutex<()>,
    /// Serializes pool-size maintenance while network registration is in flight.
    /// `Arc` so a background top-up can own the lock while it runs.
    maintenance_lock: Arc<Mutex<()>>,
    /// Serializes the final file commit against retirement.
    commit: Arc<CommitGate>,
}

impl DevicePool {
    pub async fn new(file: impl AsRef<Path>) -> Result<Arc<Self>, String> {
        Self::build(file, None).await
    }

    /// Linux production storage fails closed; legacy/mock constructors retain
    /// their existing contract on every host.
    pub async fn for_runtime(file: impl AsRef<Path>) -> Result<Arc<Self>, String> {
        Self::build_with_policy(
            file,
            None,
            register::current_version_code(),
            cfg!(target_os = "linux"),
        )
        .await
    }

    /// Pool whose registration traffic is redirected to a local mock origin.
    pub async fn with_mock_origin(
        file: impl AsRef<Path>,
        origin: impl Into<String>,
    ) -> Result<Arc<Self>, String> {
        Self::build(file, Some(origin.into())).await
    }

    /// Do not permit a subsequent save to overwrite an unprotected original.
    async fn backup_corrupt_file(file: &Path, reason: &str) -> Result<(), String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut backup = file.as_os_str().to_os_string();
        backup.push(format!(".corrupt-{stamp}-{}", rand::random::<u64>()));
        tokio::fs::rename(file, PathBuf::from(backup))
            .await
            .map_err(|e| format!("pool_storage: backup failed ({:?})", e.kind()))?;
        log::warn!("device pool {reason}, original backed up");
        Ok(())
    }

    async fn build(
        file: impl AsRef<Path>,
        mock_origin: Option<String>,
    ) -> Result<Arc<Self>, String> {
        Self::build_with_version(file, mock_origin, register::current_version_code()).await
    }

    /// The version the pool's devices must have been registered with.
    ///
    /// It is a parameter rather than a read of the process-wide identity cell
    /// so that the retirement rule can be exercised without mutating global
    /// state that other tests share.
    async fn build_with_version(
        file: impl AsRef<Path>,
        mock_origin: Option<String>,
        current_version: String,
    ) -> Result<Arc<Self>, String> {
        Self::build_with_policy(file, mock_origin, current_version, false).await
    }

    async fn build_with_policy(
        file: impl AsRef<Path>,
        mock_origin: Option<String>,
        current_version: String,
        strict: bool,
    ) -> Result<Arc<Self>, String> {
        let file = file.as_ref().to_path_buf();
        let strict_key = if strict {
            Some(zeroize::Zeroizing::new(
                pool_crypto::pool_key().ok_or("Linux device pool requires a confirmed key")?,
            ))
        } else {
            None
        };
        let mut devices = Vec::new();
        let on_disk = match tokio::fs::read(&file).await {
            Ok(data) => Some(data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("pool_storage: read failed ({:?})", e.kind())),
        };
        if let Some(data) = on_disk {
            if strict {
                let plain = if pool_crypto::pool_file_is_encrypted(&data) {
                    pool_crypto::decrypt_pool_file_with_key(&data, strict_key.as_ref().unwrap())?
                } else {
                    data
                };
                devices = serde_json::from_slice::<PoolFile>(&plain)
                    // A serde type error may quote values from the pool.
                    .map_err(|_| "Linux device pool invalid: malformed JSON".to_owned())?
                    .android;
            } else if pool_crypto::pool_file_is_encrypted(&data) {
                // P1-2: encrypted pool file. Decrypt with the provisioned
                // key; an undecryptable file (wrong key, tampering) is
                // backed up per P2-14 and the pool starts empty. With no
                // key provisioned yet (Dart provisions at startup), leave
                // the file untouched and start empty — the pool refills by
                // re-registering, and if a plaintext save follows, that save
                // moves this file aside before writing (see `save`), so the
                // identities stay recoverable instead of being clobbered.
                match pool_crypto::decrypt_pool_file(&data) {
                    Ok(plain) => match serde_json::from_slice::<PoolFile>(&plain) {
                        Ok(pf) => {
                            devices = pf.android;
                        }
                        Err(_) => {
                            Self::backup_corrupt_file(&file, "decrypted pool JSON invalid").await?;
                        }
                    },
                    Err(_) => {
                        if pool_crypto::pool_key().is_some() {
                            Self::backup_corrupt_file(&file, "pool file undecryptable").await?;
                        } else {
                            log::warn!(
                                "device pool file is encrypted but no pool key provisioned; starting empty"
                            );
                        }
                    }
                }
            } else {
                // Legacy plaintext JSON (or garbage). A plaintext file
                // loads normally and is encrypted on the next save once a
                // key is provisioned (migration on save).
                match serde_json::from_slice::<PoolFile>(&data) {
                    Ok(pf) => {
                        devices = pf.android;
                    }
                    Err(_) => {
                        Self::backup_corrupt_file(&file, "pool file unparseable").await?;
                    }
                }
            }
        }
        let mut retired_versions = 0;
        // A changed upstream identity retires the devices that were registered
        // under the previous version: handing them out would make the app
        // report a version they never claimed.
        //
        // Only devices that *say* which version they were registered with are
        // retired. A pool written before this field existed carries no
        // version, and those devices are kept: an app upgrade must not wipe
        // the pool and trigger a burst of registrations against the upstream.
        // They are replaced one by one as they are used.
        //
        // An empty `current_version` means "nothing to compare against", which
        // is not the same as the default version: the default is spelled out
        // by the identity itself, so it is never empty.
        if !current_version.is_empty() {
            let before = devices.len();
            devices.retain(|d| {
                d.registered_version_code.is_empty() || d.registered_version_code == current_version
            });
            retired_versions = before - devices.len();
            if retired_versions > 0 {
                log::warn!(
                    "retired {retired_versions} device(s) registered under a different upstream version \
                     (now {current_version})"
                );
            }
        }
        // Prefer a complete record over an older placeholder with the same ID.
        devices.sort_by_key(|d| !d.usable());
        let mut ids = std::collections::HashSet::new();
        devices.retain(|d| ids.len() < MAX_POOL_SIZE && ids.insert(d.device_id.clone()));

        Ok(Arc::new(DevicePool {
            file,
            strict_key,
            retry: Arc::default(),
            state: Arc::new(Mutex::new(PoolState {
                devices,
                retired_versions,
                version: 0,
                last_update: String::new(),
                dirty: false,
                last_save: None,
            })),
            registrar: match mock_origin {
                Some(origin) => Registrar::with_mock_origin(origin)?,
                None => Registrar::new()?,
            },
            register_lock: Mutex::new(()),
            maintenance_lock: Arc::new(Mutex::new(())),
            commit: Arc::new(CommitGate::new()),
        }))
    }

    /// Picks a pooled identity other than [device_id] without registering.
    ///
    /// Playback rotation uses this to spend an already-registered standby
    /// identity before paying for a fresh registration. A pool that only holds
    /// the failing device returns an error so the caller can decide whether a
    /// registration round trip still fits its deadline. Usage counters are
    /// deliberately left alone: a standby handed out here is not evidence the
    /// identity was spent.
    pub async fn get_excluding(&self, device_id: &str) -> Result<Device, String> {
        let picked = {
            let mut s = self.state.lock().await;
            s.devices.sort_by(|a, b| a.last_used.cmp(&b.last_used));
            s.devices
                .iter()
                .find(|device| device.device_id != device_id && device.usable())
                .cloned()
        };
        picked.ok_or_else(|| "no alternate device available".to_owned())
    }

    /// Least-recently-used device, refilling the pool when needed.
    ///
    /// Only an empty pool waits for a registration. A pool that still has a
    /// device hands it out immediately and tops itself up in the background:
    /// one registration is several network round trips plus a deliberate
    /// pacing delay, so a request must not queue behind it while a usable
    /// device exists.
    pub async fn get(self: &Arc<Self>) -> Result<Device, String> {
        if let Some(device) = self.pick_ready().await {
            self.schedule_refill();
            return Ok(device);
        }
        // One demand registration per empty pool. Waiters recheck readiness
        // and the failure window after acquiring the maintenance permit.
        let maintenance = Arc::new(self.maintenance_lock.clone().lock_owned().await);
        if let Some(device) = self.pick_ready().await {
            return Ok(device);
        }
        self.add_one(&maintenance).await?;
        self.pick_ready()
            .await
            .ok_or_else(|| "device pool has no usable device".into())
    }

    async fn pick_ready(&self) -> Option<Device> {
        let (device, flush) = {
            let mut state = self.state.lock().await;
            let index = state
                .devices
                .iter()
                .enumerate()
                .filter(|(_, d)| d.usable())
                .min_by_key(|(_, d)| &d.last_used)?
                .0;
            // Move the winner behind ties even when timestamps are second-resolution.
            let mut device = state.devices.remove(index);
            device.last_used = crate::timeutil::now_string();
            device.use_count = device.use_count.saturating_add(1);
            state.devices.push(device.clone());
            state.dirty = true;
            (device, Self::usage_save_due(&state))
        };
        if flush {
            let _ = self.save().await;
        }
        Some(device)
    }

    pub async fn get_by_id(&self, device_id: &str) -> Result<Device, String> {
        let (found, flush_usage) = {
            let mut s = self.state.lock().await;
            let found = s
                .devices
                .iter_mut()
                .find(|d| d.device_id == device_id && d.usable())
                .map(|d| {
                    d.last_used = crate::timeutil::now_string();
                    d.use_count = d.use_count.saturating_add(1);
                    d.clone()
                });
            let flush_usage = if found.is_some() {
                s.dirty = true;
                Self::usage_save_due(&s)
            } else {
                false
            };
            (found, flush_usage)
        };
        match found {
            Some(d) => {
                if flush_usage {
                    let _ = self.save().await;
                }
                Ok(d)
            }
            None => Err("device not found in pool".to_owned()),
        }
    }

    /// A playback rotation after ambiguous empty content must not evict
    /// a still working identity. A concurrent refill may have provided a spare.
    pub async fn replace_failed(&self, device_id: &str) -> Result<Device, String> {
        let maintenance = Arc::new(self.maintenance_lock.clone().lock_owned().await);
        if let Ok(ready) = self.get_excluding(device_id).await {
            return Ok(ready);
        }
        self.add_one(&maintenance).await?;
        self.get_excluding(device_id).await
    }

    /// Only an explicit upstream rejection should invalidate a pin.
    pub async fn quarantine(self: &Arc<Self>, device_id: &str) -> bool {
        let removed = {
            let mut state = self.state.lock().await;
            match state
                .devices
                .iter()
                .position(|device| device.device_id == device_id)
            {
                Some(index) => {
                    state.devices.remove(index);
                    state.dirty = true;
                    true
                }
                None => false,
            }
        };
        if !removed {
            return false;
        }
        if let Err(error) = self.save().await {
            log::warn!("quarantine device: failed to persist pool: {error}");
        }
        if self.ready_count().await > 0 {
            self.schedule_refill();
        }
        true
    }

    /// Retires the pool: from the moment this returns, no commit belonging to
    /// this instance can replace the device file.
    ///
    /// It waits for a commit that already started (the gate lock is held across
    /// the write and the rename), so `shutdown()` - which awaits this - cannot
    /// return while an old rename is still able to land. Idempotent.
    pub async fn retire(&self) {
        let _guard = self.commit.lock.lock().await;
        self.commit.retired.store(true, Ordering::SeqCst);
    }

    pub fn is_retired(&self) -> bool {
        self.commit.is_retired()
    }

    /// Reports pool counts for the device_pool admin view and /health.
    pub async fn status(&self) -> serde_json::Value {
        let s = self.state.lock().await;
        let count = s.devices.len();
        let ready = s.ready();
        serde_json::json!({
            "android_count": count,
            "ready": ready,
            "pending_repair": count - ready,
            "retired_versions": s.retired_versions,
            "retry_after_seconds": retry_window(&self.retry).remaining(Instant::now()),
            "min_pool_size": MIN_POOL_SIZE,
            "max_pool_size": MAX_POOL_SIZE,
        })
    }

    pub async fn ready_count(&self) -> usize {
        self.state.lock().await.ready()
    }

    pub async fn count(&self) -> usize {
        self.state.lock().await.devices.len()
    }

    /// Manually adds `count` devices to the pool.
    pub async fn refill(&self, count: usize) -> Result<(), String> {
        let maintenance = Arc::new(self.maintenance_lock.clone().lock_owned().await);
        let room = {
            let s = self.state.lock().await;
            MAX_POOL_SIZE.saturating_sub(s.ready()).min(count)
        };
        let last_err = self.register_batch(room, &maintenance).await;
        if room == 0 && !self.state.lock().await.devices.is_empty() {
            self.save().await?;
        }
        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    // Both manual and automatic refills must stop on a local refusal, while
    // preserving any devices already added for the caller to persist.
    async fn register_batch(
        &self,
        count: usize,
        maintenance: &MaintenancePermit,
    ) -> Option<String> {
        let mut last_err = None;
        for _ in 0..count {
            match self.register_one().await {
                Ok(dev) if dev.usable() => {
                    if let Err(e) = self.persist(Some((dev, maintenance.clone()))).await {
                        return Some(e);
                    }
                }
                Ok(_) => last_err = Some("registered device has no secret key".to_string()),
                Err(RegistrationError::CircuitOpen(reason)) => return Some(reason.to_owned()),
                Err(RegistrationError::Failed(e)) => last_err = Some(e),
            }
        }
        last_err
    }

    async fn missing_devices(&self) -> usize {
        MIN_POOL_SIZE.saturating_sub(self.ready_count().await)
    }

    // Top up by at most one on demand. Never hold the maintenance permit
    // across a batch, and do not start a second registration on cold success.
    fn schedule_refill(self: &Arc<Self>) {
        let Ok(state) = self.state.try_lock() else {
            return;
        };
        if state.ready() >= MIN_POOL_SIZE || retry_window(&self.retry).remaining(Instant::now()) > 0
        {
            return;
        }
        drop(state);
        let Ok(maintenance) = Arc::clone(&self.maintenance_lock).try_lock_owned() else {
            return;
        };
        let pool = Arc::clone(self);
        tokio::spawn(crate::upstream::http::observer::background_with_gate(
            async move {
                let maintenance = Arc::new(maintenance);
                if pool.missing_devices().await > 0 && pool.add_one(&maintenance).await.is_err() {
                    log::warn!("device pool background refill deferred");
                }
            },
        ));
    }

    // Caller owns maintenance_lock. Keep the old record in place until a
    // replacement exists, including when the request future is cancelled.
    async fn add_one(&self, maintenance: &MaintenancePermit) -> Result<(), String> {
        if self.is_retired() {
            return Err("device pool retired".into());
        }
        {
            let retry = retry_window(&self.retry);
            let wait = retry.remaining(Instant::now());
            if wait > 0 {
                return Err(format!("{} [retry_after={wait}]", retry.reason));
            }
        }
        let generation = crate::network::policy().generation;
        // A deadline may drop the registering future before it returns an
        // error. Arm a short cooldown in Drop while still owning maintenance.
        let mut attempt = RegistrationAttempt {
            retry: &self.retry,
            generation,
            armed: true,
        };
        let registered = self.register_one().await;
        attempt.armed = false;
        let result = match registered {
            Ok(d) if d.usable() => {
                self.persist(Some((d, maintenance.clone())))
                    .await
                    .map_err(|e| {
                        if e.contains("pool key changed") {
                            "Linux device pool key changed".to_owned()
                        } else if e.contains("encrypted pool file") {
                            "encrypted pool file validation failed".to_owned()
                        } else if e == "duplicate registered device" {
                            e
                        } else {
                            "pool_storage: save failed".to_owned()
                        }
                    })
            }
            Ok(_) => Err("registered device has no secret key".to_owned()),
            Err(RegistrationError::CircuitOpen(reason)) => return Err(reason.to_owned()),
            Err(RegistrationError::Failed(e)) => Err(e),
        };
        if let Err(reason) = &result {
            retry_window(&self.retry).fail(Instant::now(), generation, reason.clone());
        }
        result
    }

    async fn register_one(&self) -> Result<Device, RegistrationError> {
        let _guard = self.register_lock.lock().await;
        self.registrar.try_register().await
    }

    /// Whether usage-only updates are due to be written back.
    fn usage_save_due(s: &PoolState) -> bool {
        s.dirty
            && s.last_save
                .is_none_or(|at| at.elapsed() >= USAGE_SAVE_INTERVAL)
    }

    async fn save(&self) -> Result<(), String> {
        self.persist(None).await
    }

    // One independent task owns the gate from snapshot through rename and
    // publication. Cancelling a caller cannot expose uncommitted records or
    // release the gate while a blocking rename is still queued.
    async fn persist(&self, candidate: Option<(Device, MaintenancePermit)>) -> Result<(), String> {
        let gate = Arc::clone(&self.commit);
        let state = Arc::clone(&self.state);
        let retry = Arc::clone(&self.retry);
        let file = self.file.clone();
        let strict_key = self.strict_key.clone();
        tokio::spawn(async move {
            let _gate = gate.lock.lock().await;
            if gate.is_retired() {
                return if candidate.is_some() {
                    Err("device pool retired".into())
                } else {
                    Ok(())
                };
            }
            if let Some(key) = &strict_key {
                if pool_crypto::pool_key().as_ref() != Some(&**key) {
                    return Err("Linux device pool key changed; refusing save".into());
                }
                match tokio::fs::read(&file).await {
                    Ok(data) if pool_crypto::pool_file_is_encrypted(&data) => {
                        pool_crypto::decrypt_pool_file_with_key(&data, key)?;
                    }
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
                    _ => {}
                }
            }
            // Clone the state under the lock, but serialize and encrypt outside it:
            // every device pick takes this lock, and a full-pool JSON dump plus
            // AES/HMAC is far more expensive than the pick itself.
            let mut snapshot = {
                let s = state.lock().await;
                PoolFile {
                    android: s.devices.clone(),
                    last_update: crate::timeutil::now_string(),
                }
            };
            if let Some((d, _)) = &candidate {
                PoolState::insert(&mut snapshot.android, d.clone())?;
            }
            let json = serde_json::to_vec_pretty(&snapshot).map_err(|e| e.to_string())?;
            // P1-2: encrypt the pool file when a key is provisioned; this
            // is also what migrates a legacy plaintext file to encrypted
            // on the first save after provisioning. With no key, keep
            // the old plaintext behavior and warn once per process.
            let (data, plaintext_without_key) = if let Some(key) = &strict_key {
                (pool_crypto::encrypt_pool_file_with_key(&json, key)?, false)
            } else if pool_crypto::pool_key().is_some() {
                (pool_crypto::encrypt_pool_file(&json)?, false)
            } else {
                static WARNED: std::sync::Once = std::sync::Once::new();
                WARNED.call_once(|| {
                    log::warn!("saving device pool unencrypted: no pool key provisioned");
                });
                (json, true)
            };

            gate.write_locked(&file, &data, plaintext_without_key)
                .await?;
            let mut s = state.lock().await;
            if let Some((device, _permit)) = candidate {
                PoolState::insert(&mut s.devices, device)?;
                *retry_window(&retry) = RetryWindow::default();
            }
            s.dirty = s.devices != snapshot.android;
            s.last_update = snapshot.last_update;
            s.version += 1;
            s.last_save = Some(Instant::now());
            Ok(())
        })
        .await
        .map_err(|join| join.to_string())?
    }
}

#[cfg(test)]
mod persistence_tests;
