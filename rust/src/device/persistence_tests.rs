//! White-box regressions for the persistence ownership rules (F3-R).
//!
//! These live next to the implementation because the commit gate is private:
//! observing that the commit task holds the gate is what makes the ordering
//! deterministic instead of timing-dependent.

use super::*;
use std::sync::mpsc;
use std::time::{Duration, Instant};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    path.push(format!(
        "fqapp-pool-{}-{}-{}",
        tag,
        std::process::id(),
        TEMP_SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("temp dir");
    path
}

fn pool_json(n: usize) -> String {
    let android = (0..n)
        .map(|i| {
            let device_id = format!("1{i:015}");
            Device {
                device_id: device_id.clone(),
                install_id: format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
                secret_key: format!("{i:032x}"),
                platform: "android".to_string(),
                status: "active".to_string(),
                created_time: "2026-01-01 00:00:00".to_string(),
                last_used: format!("2026-01-01 00:00:0{i}"),
                use_count: i as i64,
                cdid: format!("cdid-{i}"),
                openudid: device_id,
                registered_version_code: String::new(),
            }
        })
        .collect();
    serde_json::to_string(&PoolFile {
        android,
        last_update: "2026-01-01 00:00:00".to_string(),
    })
    .expect("pool json")
}

fn temp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

/// F3-R: a file commit that has already been handed to the runtime must not
/// be able to replace the next instance's device state.
///
/// Ordering (the review's reproduction, made deterministic):
///  1. occupy the single blocking thread, so every tokio::fs call queues;
///  2. start get() - its commit task takes the commit gate and then blocks
///     on the queued file write (asserted via the gate, not slept on);
///  3. cancel the get() future (the 499 path); this must not release it;
///  4. retire() must wait for that commit instead of returning early;
///  5. release the file work and await retirement;
///  6. the next instance writes its state - and every later old-pool
///     operation must leave that state intact.
#[test]
fn a_commit_already_handed_to_the_runtime_cannot_replace_the_next_instance() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let dir = temp_dir("retire-race");
        let path = dir.join("device_pool.json");
        tokio::fs::write(&path, pool_json(5))
            .await
            .expect("seed pool");
        let pool = DevicePool::new(&path).await.expect("pool");

        // 1. Occupy the only blocking thread.
        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the blocking thread must be occupied");

        // 2. Start the old save and wait until its commit task owns the gate.
        let old_pool = Arc::clone(&pool);
        let old_get = tokio::spawn(async move { old_pool.get().await });
        let deadline = Instant::now() + Duration::from_secs(5);
        while pool.commit.lock.try_lock().is_ok() {
            assert!(
                Instant::now() < deadline,
                "the commit task must take the commit gate"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // 3. Cancel the old request. The detached commit task keeps the gate.
        old_get.abort();
        let _ = old_get.await;

        // 4. Retirement cannot complete while that commit is still pending.
        let retiring = {
            let p = Arc::clone(&pool);
            tokio::spawn(async move { p.retire().await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !retiring.is_finished(),
            "retire() must wait for the already-submitted commit"
        );

        // 5. Release the queued file work and let retirement settle.
        release_tx.send(()).expect("release latch");
        tokio::time::timeout(Duration::from_secs(5), retiring)
            .await
            .expect("retirement must finish")
            .expect("join retire");
        blocker.await.expect("blocker");
        assert!(pool.is_retired());

        // The commit that had already started was allowed to finish *before*
        // retirement returned - that is the ordering the fix promises.
        let committed = std::fs::read_to_string(&path).expect("pool file");
        let landed: PoolFile = serde_json::from_str(&committed).expect("valid pool json");
        assert_eq!(
            landed.android.len(),
            5,
            "the submitted commit must have completed before retire() returned"
        );

        // 7. The next instance takes the file over.
        let marker = "{\"android\":[],\"last_update\":\"NEW_CORE_MARKER\"}";
        tokio::fs::write(&path, marker)
            .await
            .expect("new instance writes");

        // Every old-pool operation that would otherwise persist is a no-op.
        let device = pool.get().await.expect("the retired pool still reads");
        assert!(!device.device_id.is_empty());
        let _ = pool.get_by_id(&device.device_id).await;
        let _ = pool.refill(0).await;
        pool.retire().await;

        assert_eq!(
            std::fs::read_to_string(&path).expect("pool file"),
            marker,
            "the retired pool must not replace the next instance's state"
        );
        assert!(
            temp_files(&dir).is_empty(),
            "no temporary file may be left behind: {:?}",
            temp_files(&dir)
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// Two pools over one file must never rename each other's temp file.
#[test]
fn concurrent_instances_do_not_share_a_temp_file() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let dir = temp_dir("tmp-collision");
        let path = dir.join("device_pool.json");
        tokio::fs::write(&path, pool_json(5))
            .await
            .expect("seed pool");
        let first = DevicePool::new(&path).await.expect("first");
        let second = DevicePool::new(&path).await.expect("second");

        let (a, b) = tokio::join!(first.refill(0), second.refill(0));
        a.expect("first save");
        b.expect("second save");

        assert!(
            temp_files(&dir).is_empty(),
            "temp files must be renamed away: {:?}",
            temp_files(&dir)
        );
        let content = std::fs::read_to_string(&path).expect("pool file");
        assert!(
            content.contains("android"),
            "the file stays valid: {content}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// P2-14: a corrupt pool file is backed up, not silently discarded.
#[test]
fn corrupt_pool_file_is_backed_up_not_silently_discarded() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");

    runtime.block_on(async {
        let dir = temp_dir("pool-corrupt");
        let path = dir.join("device_pool.json");
        tokio::fs::write(&path, b"{not json, truncated")
            .await
            .expect("seed corrupt pool");
        let pool = DevicePool::new(&path).await.expect("pool");
        assert_eq!(pool.count().await, 0, "corrupt pool starts empty");

        // The original bytes survive next to the pool file.
        let mut backups = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("device_pool.json.corrupt-"))
            .collect::<Vec<_>>();
        assert_eq!(backups.len(), 1, "exactly one backup: {backups:?}");
        let backup = dir.join(backups.pop().expect("backup"));
        assert_eq!(
            std::fs::read(&backup).expect("backup bytes"),
            b"{not json, truncated"
        );
        assert!(
            !path.exists(),
            "the corrupt file is renamed away, not left in place"
        );
        let _ = std::fs::remove_dir_all(&dir);
    });
}

#[test]
fn loading_and_manual_refill_never_exceed_pool_capacity() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let dir = temp_dir("pool-capacity");
        let path = dir.join("device_pool.json");
        tokio::fs::write(&path, pool_json(MAX_POOL_SIZE + 3))
            .await
            .expect("seed oversized pool");
        let pool = DevicePool::new(&path).await.expect("pool");
        assert_eq!(pool.count().await, MAX_POOL_SIZE);

        pool.refill(4).await.expect("refill at capacity is a no-op");
        assert_eq!(pool.count().await, MAX_POOL_SIZE);
        let persisted = tokio::fs::read_to_string(&path).await.expect("saved pool");
        let persisted: PoolFile = serde_json::from_str(&persisted).expect("valid pool");
        assert_eq!(persisted.android.len(), MAX_POOL_SIZE);
        let _ = std::fs::remove_dir_all(&dir);
    });
}

/// A pool that still has a device must not queue its picks behind a slow
/// refill or replacement: those hold `maintenance_lock` across their
/// network registrations.
#[tokio::test]
async fn a_full_pool_hands_out_devices_while_maintenance_is_running() {
    let dir = temp_dir("maintenance-no-wait");
    let path = dir.join("device_pool.json");
    tokio::fs::write(&path, pool_json(MIN_POOL_SIZE))
        .await
        .expect("seed pool");
    let pool = DevicePool::new(&path).await.expect("pool");

    let _maintenance = pool.maintenance_lock.lock().await;
    let device = tokio::time::timeout(Duration::from_secs(2), pool.get())
        .await
        .expect("get() must not wait for maintenance while a device is available")
        .expect("pick");
    assert_eq!(device.device_id, "1000000000000000");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A changed upstream identity retires the devices that were registered under
/// the previous version, so the app never hands out a device that claims a
/// version it was not registered with.
#[tokio::test]
async fn devices_registered_under_another_version_are_retired() {
    let dir = temp_dir("version-retire");
    let path = dir.join("device_pool.json");
    // Two devices under the old version, one under the current one.
    let mut android: Vec<Device> = (0..3)
        .map(|i| Device {
            device_id: format!("{i:016}"),
            install_id: format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
            secret_key: format!("{i:032x}"),
            platform: "android".to_string(),
            status: "active".to_string(),
            created_time: "2026-01-01 00:00:00".to_string(),
            last_used: format!("2026-01-01 00:00:0{i}"),
            use_count: i as i64,
            cdid: format!("cdid-{i}"),
            openudid: format!("{i:016}"),
            registered_version_code: "65132".to_string(),
        })
        .collect();
    android[1].registered_version_code = "71332".to_string();
    let body = serde_json::to_string(&PoolFile {
        android,
        last_update: "2026-01-01 00:00:00".to_string(),
    })
    .expect("pool json");
    tokio::fs::write(&path, body).await.expect("seed pool");

    // The identity in force says "71332", so the two "65132" devices must go
    // and the "71332" one must stay.
    let pool = DevicePool::build_with_version(&path, None, "71332".to_string())
        .await
        .expect("pool");
    let kept: Vec<String> = {
        let s = pool.state.lock().await;
        s.devices.iter().map(|d| d.device_id.clone()).collect()
    };
    assert_eq!(
        kept,
        vec!["0000000000000001".to_string()],
        "only the device registered under the current version may survive"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pool written before the version was recorded carries no version. Those
/// devices are kept: an app upgrade must not wipe the pool and trigger a
/// burst of registrations against the upstream.
#[tokio::test]
async fn devices_without_a_recorded_version_are_kept() {
    let dir = temp_dir("version-unknown");
    let path = dir.join("device_pool.json");
    tokio::fs::write(&path, pool_json(MIN_POOL_SIZE))
        .await
        .expect("seed pool");

    let pool = DevicePool::build_with_version(&path, None, "71332".to_string())
        .await
        .expect("pool");
    let count = pool.state.lock().await.devices.len();
    assert_eq!(
        count, MIN_POOL_SIZE,
        "a pool that does not record a version must not be wiped"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// An empty identity (no upstream section configured) retires nothing.
#[tokio::test]
async fn no_configured_version_retires_nothing() {
    let dir = temp_dir("version-empty");
    let path = dir.join("device_pool.json");
    let mut android: Vec<Device> = (0..2)
        .map(|i| Device {
            device_id: format!("{i:016}"),
            install_id: format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
            secret_key: format!("{i:032x}"),
            platform: "android".to_string(),
            status: "active".to_string(),
            created_time: "2026-01-01 00:00:00".to_string(),
            last_used: format!("2026-01-01 00:00:0{i}"),
            use_count: i as i64,
            cdid: format!("cdid-{i}"),
            openudid: format!("{i:016}"),
            registered_version_code: "65132".to_string(),
        })
        .collect();
    android[1].registered_version_code = "71332".to_string();
    let body = serde_json::to_string(&PoolFile {
        android,
        last_update: "2026-01-01 00:00:00".to_string(),
    })
    .expect("pool json");
    tokio::fs::write(&path, body).await.expect("seed pool");

    let pool = DevicePool::build_with_version(&path, None, String::new())
        .await
        .expect("pool");
    let count = pool.state.lock().await.devices.len();
    assert_eq!(count, 2, "an unset version must not retire anything");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A pool whose devices were all registered under another version ends up
/// empty, and an empty pool is refilled - otherwise the app would have no
/// device to serve requests with after the identity changed.
#[tokio::test]
async fn a_pool_emptied_by_retirement_is_refilled() {
    let dir = temp_dir("version-refill");
    let path = dir.join("device_pool.json");
    // Every device was registered under the old version.
    let android: Vec<Device> = (0..MIN_POOL_SIZE)
        .map(|i| Device {
            device_id: format!("{i:016}"),
            install_id: format!("{}", 9_000_000_000_000_000_000u64 + i as u64),
            secret_key: format!("{i:032x}"),
            platform: "android".to_string(),
            status: "active".to_string(),
            created_time: "2026-01-01 00:00:00".to_string(),
            last_used: format!("2026-01-01 00:00:0{i}"),
            use_count: i as i64,
            cdid: format!("cdid-{i}"),
            openudid: format!("{i:016}"),
            registered_version_code: "65132".to_string(),
        })
        .collect();
    let body = serde_json::to_string(&PoolFile {
        android,
        last_update: "2026-01-01 00:00:00".to_string(),
    })
    .expect("pool json");
    tokio::fs::write(&path, body).await.expect("seed pool");

    let pool = DevicePool::build_with_version(&path, None, "71332".to_string())
        .await
        .expect("pool");
    assert_eq!(
        pool.state.lock().await.devices.len(),
        0,
        "every device was registered under the previous version"
    );
    // An empty pool counts as missing devices, so the next maintenance pass
    // knows it has to register new ones.
    assert_eq!(
        pool.missing_devices().await,
        MIN_POOL_SIZE,
        "an emptied pool must ask for new devices"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Usage counters are rotation hints, so they are kept in memory and
/// written back on a timer instead of on every pick; a structural change
/// still commits them immediately.
#[tokio::test]
async fn usage_only_picks_are_debounced_until_a_structural_save() {
    let dir = temp_dir("usage-debounce");
    let path = dir.join("device_pool.json");
    tokio::fs::write(&path, pool_json(MIN_POOL_SIZE))
        .await
        .expect("seed pool");
    let pool = DevicePool::new(&path).await.expect("pool");
    let initial_use_count: i64 = {
        let s = pool.state.lock().await;
        s.devices.iter().map(|d| d.use_count).sum()
    };

    // The first pick has no earlier snapshot to debounce against, so it
    // writes immediately.
    pool.get().await.expect("first pick");
    let version_after_first = pool.state.lock().await.version;

    for _ in 0..4 {
        pool.get().await.expect("pick");
    }
    pool.get_by_id("1000000000000000")
        .await
        .expect("pinned pick");

    {
        let s = pool.state.lock().await;
        assert_eq!(
            s.version, version_after_first,
            "usage-only picks must not write the pool file every time"
        );
        assert!(s.dirty, "the usage updates wait for the debounce window");
        assert_eq!(
            s.devices.iter().map(|d| d.use_count).sum::<i64>(),
            initial_use_count + 6,
            "every pick still updates the in-memory counter"
        );
    }

    // A structural save (a zero-room refill is the cheapest one) commits
    // the pending counters.
    pool.refill(0).await.expect("structural save");
    assert!(
        !pool.state.lock().await.dirty,
        "the save must clear the dirty flag"
    );
    let persisted: PoolFile =
        serde_json::from_str(&tokio::fs::read_to_string(&path).await.expect("pool file"))
            .expect("valid pool json");
    assert_eq!(
        persisted.android.iter().map(|d| d.use_count).sum::<i64>(),
        initial_use_count + 6,
        "the structural save must include the pending usage updates"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A separate process keeps the global FRB pool key isolated from legacy tests.
#[test]
fn linux_runtime_pool_preserves_ciphertext_on_key_failure() {
    if std::env::var_os("FQAPP_STRICT_POOL_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(
                "device::persistence_tests::linux_runtime_pool_preserves_ciphertext_on_key_failure",
            )
            .arg("--exact")
            .env("FQAPP_STRICT_POOL_CHILD", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let dir = temp_dir("strict-key");
        let path = dir.join("device_pool.json");
        assert!(
            DevicePool::build_with_policy(&path, None, String::new(), true)
                .await
                .is_err()
        );
        pool_crypto::provision_pool_key(vec![7; 32]).unwrap();
        let malformed = br#"{"android":"private-pool-value"}"#;
        tokio::fs::write(&path, malformed).await.unwrap();
        let error = DevicePool::build_with_policy(&path, None, String::new(), true)
            .await
            .err()
            .unwrap();
        assert!(error.starts_with("Linux device pool invalid"));
        assert!(!error.contains("private-pool-value"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), malformed);
        let original = pool_crypto::encrypt_pool_file(pool_json(2).as_bytes()).unwrap();
        tokio::fs::write(&path, &original).await.unwrap();
        let pool = DevicePool::build_with_policy(&path, None, String::new(), true)
            .await
            .unwrap();
        pool_crypto::provision_pool_key(vec![8; 32]).unwrap();
        assert!(
            DevicePool::build_with_policy(&path, None, String::new(), true)
                .await
                .is_err()
        );
        assert!(pool.save().await.is_err());
        assert_eq!(tokio::fs::read(&path).await.unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    });
}

#[test]
fn automatic_failures_back_off_and_recover() {
    let now = Instant::now();
    let mut retry = RetryWindow::default();
    for seconds in [1, 2, 4, 8, 16, 30, 30] {
        retry.fail(
            now,
            crate::network::policy().generation,
            "offline".to_string(),
        );
        assert_eq!(retry.remaining(now), seconds);
        assert_eq!(retry.remaining(now + Duration::from_secs(seconds)), 0);
    }
}

#[tokio::test]
async fn invalid_version_is_filtered_before_capacity_and_never_revived() {
    let dir = temp_dir("filter-before-cap");
    let mut data: PoolFile = serde_json::from_str(&pool_json(MAX_POOL_SIZE + 1)).unwrap();
    for d in &mut data.android[..MAX_POOL_SIZE] {
        d.registered_version_code = "old".into();
    }
    let path = dir.join("pool.json");
    tokio::fs::write(&path, serde_json::to_vec(&data).unwrap())
        .await
        .unwrap();
    let pool = DevicePool::build_with_version(&path, None, "new".into())
        .await
        .unwrap();
    let status = pool.status().await;
    assert_eq!(status["retired_versions"], MAX_POOL_SIZE);
    assert_eq!(status["ready"], 1);
    let _maintenance = pool.maintenance_lock.lock().await;
    assert_eq!(
        pool.get().await.unwrap().device_id,
        data.android[MAX_POOL_SIZE].device_id
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn unreadable_storage_does_not_start_an_empty_pool() {
    let dir = temp_dir("read-error");
    let error = DevicePool::new(&dir).await.err().unwrap();
    assert!(error.starts_with("pool_storage: read failed"));
    assert!(!error.contains(&dir.display().to_string()));
    assert!(dir.is_dir());
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn backup_failure_blocks_replacement_and_preserves_originals() {
    let dir = temp_dir("pool-backup");
    let path = dir.join("device_pool.json");
    assert!(DevicePool::backup_corrupt_file(&path, "test")
        .await
        .unwrap_err()
        .contains("pool_storage: backup failed"));
    for original in ["first", "second"] {
        tokio::fs::write(&path, original).await.unwrap();
        DevicePool::backup_corrupt_file(&path, "test")
            .await
            .unwrap();
    }
    let mut saved: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|p| std::fs::read_to_string(p.unwrap().path()).unwrap())
        .collect();
    saved.sort();
    assert_eq!(saved, ["first", "second"]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn malformed_keys_and_inactive_records_are_not_ready() {
    let mut d = serde_json::from_str::<PoolFile>(&pool_json(1))
        .unwrap()
        .android
        .remove(0);
    for key in ["AB".repeat(16), "ef".repeat(16)] {
        d.secret_key = key;
        assert!(d.usable());
    }
    d.status = "inactive".into();
    assert!(!d.usable());
    d.status = "active".into();
    for key in [
        "00".repeat(15),
        "ff".repeat(17),
        "gg".repeat(16),
        format!(" {}", "a".repeat(31)),
    ] {
        d.secret_key = key;
        assert!(!d.usable());
    }
}

#[tokio::test]
async fn failed_or_pending_commit_never_publishes_a_new_identity() {
    let dir = temp_dir("candidate-failure");
    let path = dir.join("pool.json");
    let mut seed = serde_json::from_str::<PoolFile>(&pool_json(1)).unwrap();
    let candidate = seed.android[0].clone();
    seed.android[0].secret_key.clear();
    std::fs::write(&path, serde_json::to_vec(&seed).unwrap()).unwrap();
    let pool = DevicePool::new(&path).await.unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let guard = pool.commit.lock.lock().await;
    let permit = Arc::new(pool.maintenance_lock.clone().lock_owned().await);
    let mut pending = Box::pin(pool.persist(Some((candidate.clone(), permit.clone()))));
    assert!(futures::poll!(&mut pending).is_pending());
    assert_eq!(pool.ready_count().await, 0);
    drop(guard);
    assert!(pending.await.is_err());
    assert!(pool.get_by_id(&candidate.device_id).await.is_err());
    assert_eq!(pool.status().await["pending_repair"], 1);
    std::fs::remove_dir(&path).unwrap();
    pool.persist(Some((candidate.clone(), permit.clone())))
        .await
        .unwrap();
    assert!(pool.persist(Some((candidate, permit))).await.is_err());
    assert_eq!(pool.ready_count().await, 1);
    assert_eq!(DevicePool::new(&path).await.unwrap().ready_count().await, 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn historical_zero_ids_are_repairable_but_never_selected() {
    let dir = temp_dir("zero-id");
    let path = dir.join("pool.json");
    let mut data = serde_json::from_str::<PoolFile>(&pool_json(4)).unwrap();
    data.android[0].device_id = "0".into();
    data.android[1].install_id = " 000 ".into();
    data.android[2].device_id = "0000000000000000".into();
    data.android[3].device_id = "00001".into();
    data.android[3].install_id = "legacy-id".into();
    std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    let pool = DevicePool::new(&path).await.unwrap();
    let _maintenance = pool.maintenance_lock.lock().await;
    assert_eq!(pool.status().await["pending_repair"], 3);
    assert_eq!(pool.ready_count().await, 1);
    for bad in &data.android[..3] {
        assert!(pool.get_by_id(&bad.device_id).await.is_err());
    }
    assert_eq!(pool.pick_ready().await.unwrap().device_id, "00001");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn history_deduplicates_before_capacity_and_pin_counters_saturate() {
    let dir = temp_dir("duplicate-id");
    let path = dir.join("pool.json");
    let mut data = serde_json::from_str::<PoolFile>(&pool_json(2)).unwrap();
    let mut bad = data.android[0].clone();
    bad.secret_key.clear();
    data.android[0].use_count = i64::MAX;
    let mut repeated = vec![bad; MAX_POOL_SIZE];
    repeated.extend(data.android.clone());
    repeated.extend(data.android);
    data.android = repeated;
    std::fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    let pool = DevicePool::new(&path).await.unwrap();
    let _maintenance = pool.maintenance_lock.lock().await;
    assert_eq!(pool.ready_count().await, 2);
    let id = &data.android[0].device_id;
    assert_eq!(pool.get_by_id(id).await.unwrap().use_count, i64::MAX);
    assert!(pool.quarantine(id).await);
    assert!(pool.get_by_id(id).await.is_err());
    assert_eq!(pool.ready_count().await, 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cancelled_registration_records_backoff_even_while_state_is_busy() {
    let dir = temp_dir("busy-cancel");
    let pool = DevicePool::new(dir.join("pool.json")).await.unwrap();
    let state = pool.state.lock().await;
    drop(RegistrationAttempt {
        retry: &pool.retry,
        generation: crate::network::policy().generation,
        armed: true,
    });
    let window = retry_window(&pool.retry);
    assert_eq!(window.failures, 1);
    assert!(window.until.is_some());
    drop(state);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn cancelled_candidate_keeps_maintenance_until_publication() {
    let dir = temp_dir("cancel-publication");
    let pool = DevicePool::new(dir.join("pool.json")).await.unwrap();
    let candidate = serde_json::from_str::<PoolFile>(&pool_json(1))
        .unwrap()
        .android
        .remove(0);
    let gate = pool.commit.lock.lock().await;
    let mut caller = Box::pin(async {
        let permit = Arc::new(pool.maintenance_lock.clone().lock_owned().await);
        pool.persist(Some((candidate, permit.clone()))).await
    });
    assert!(futures::poll!(&mut caller).is_pending());
    drop(caller);
    assert_eq!(pool.ready_count().await, 0);
    assert!(pool.maintenance_lock.try_lock().is_err());
    drop(gate);
    let _waiter = tokio::time::timeout(Duration::from_secs(5), pool.maintenance_lock.lock())
        .await
        .unwrap();
    assert_eq!(pool.ready_count().await, 1);
    let _ = std::fs::remove_dir_all(dir);
}
