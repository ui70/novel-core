//! Per-pool observations only. No device identities, paths, or error strings.
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Process-local totals for this pool's lifetime. Times are Unix seconds,
/// with zero indicating that the operation has not been observed.
#[derive(Debug, Default, Clone, Copy)]
pub struct PoolTelemetry {
    pub last_used_at: u64,
    pub last_error_at: u64,
    pub last_saved_at: u64,
    pub save_failures: u64,
    pub refill_started: u64,
    pub refill_finished: u64,
    pub refill_failures: u64,
    pub removed: u64,
    pub saving_failed: bool,
    pub refilling: bool,
    pub load_warning: bool,
}

#[derive(Default)]
pub(super) struct Counters {
    used: AtomicU64,
    error: AtomicU64,
    saved: AtomicU64,
    save_failures: AtomicU64,
    saving_failed: AtomicBool,
    refill_phases: AtomicU64,
    refill_failures: AtomicU64,
    removed: AtomicU64,
    load_warning: bool,
}

fn now() -> u64 {
    crate::timeutil::now_secs() as u64
}

impl Counters {
    pub(super) fn new(load_warning: bool) -> Self {
        Self {
            load_warning,
            error: AtomicU64::new(if load_warning { now() } else { 0 }),
            ..Self::default()
        }
    }

    pub(super) fn snapshot(&self) -> PoolTelemetry {
        // Maintenance is serial. Each batch advances the phase on entry and
        // exit, so one atomic read gives consistent totals and running state.
        let phase = self.refill_phases.load(Relaxed);
        PoolTelemetry {
            last_used_at: self.used.load(Relaxed),
            last_error_at: self.error.load(Relaxed),
            last_saved_at: self.saved.load(Relaxed),
            save_failures: self.save_failures.load(Relaxed),
            refill_started: phase.div_ceil(2),
            refill_finished: phase / 2,
            refill_failures: self.refill_failures.load(Relaxed),
            removed: self.removed.load(Relaxed),
            saving_failed: self.saving_failed.load(Relaxed),
            refilling: phase & 1 != 0,
            load_warning: self.load_warning,
        }
    }

    pub(super) fn used(&self) {
        self.used.store(now(), Relaxed);
    }

    pub(super) fn error(&self) {
        self.error.store(now(), Relaxed);
    }

    pub(super) fn removed(&self) {
        self.removed.fetch_add(1, Relaxed);
        self.error();
    }

    pub(super) fn saved(&self) {
        self.saved.store(now(), Relaxed);
        self.saving_failed.store(false, Relaxed);
    }

    pub(super) fn save_failed(&self) {
        self.save_failures.fetch_add(1, Relaxed);
        self.saving_failed.store(true, Relaxed);
        self.error();
    }

    pub(super) fn start_refill(&self) -> Refill<'_> {
        self.refill_phases.fetch_add(1, Relaxed);
        Refill {
            counters: self,
            success: false,
        }
    }
}

/// A cancelled or partially successful batch is still a finished attempt.
pub(super) struct Refill<'a> {
    counters: &'a Counters,
    pub(super) success: bool,
}

impl Drop for Refill<'_> {
    fn drop(&mut self) {
        if !self.success {
            self.counters.refill_failures.fetch_add(1, Relaxed);
            self.counters.error();
        }
        self.counters.refill_phases.fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use crate::device::DevicePool;
    use std::fs;

    #[tokio::test]
    async fn telemetry_tracks_failed_and_recovered_writes_without_changing_status() {
        let dir = std::env::temp_dir().join(format!("pool-telemetry-{}", rand::random::<u64>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("pool.json");
        let pool = DevicePool::new(&path).await.unwrap();
        let status = pool.status().await;
        assert!(!pool.requires_encrypted_storage());
        assert!(!pool.telemetry().load_warning);
        fs::create_dir(&path).unwrap();
        assert!(pool.save().await.is_err());
        let failed = pool.telemetry();
        assert!(failed.saving_failed && failed.last_error_at > 0);
        assert_eq!(failed.last_saved_at, 0);
        assert_eq!(failed.save_failures, 1);

        fs::remove_dir(&path).unwrap();
        pool.save().await.unwrap();
        let saved = pool.telemetry();
        assert!(!saved.saving_failed && saved.last_saved_at > 0);
        assert_eq!(saved.save_failures, 1);
        assert_eq!(pool.status().await, status);
        pool.retire().await;

        fs::write(&path, b"truncated").unwrap();
        let recovered = DevicePool::new(&path).await.unwrap();
        assert!(recovered.telemetry().load_warning);
        assert_eq!(recovered.telemetry().save_failures, 0);
        recovered.retire().await;
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn telemetry_closes_cancelled_batches_and_ignores_no_op_refills() {
        let path = std::env::temp_dir().join(format!("pool-refill-{}", rand::random::<u64>()));
        let pool = DevicePool::new(path).await.unwrap();
        pool.refill(0).await.unwrap();
        assert_eq!(pool.telemetry().refill_started, 0);
        // Stall before any outbound operation and drop the pending batch.
        let _guard = pool.register_lock.lock().await;
        tokio::select! {
            biased;
            _ = pool.refill(1) => panic!("registration must wait for the lock"),
            _ = std::future::ready(()) => {}
        }
        let t = pool.telemetry();
        assert!(!t.refilling);
        assert_eq!(
            (t.refill_started, t.refill_finished, t.refill_failures),
            (1, 1, 1)
        );
        assert!(t.last_error_at > 0);
    }
}
