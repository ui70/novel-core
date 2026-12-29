//! Server-side pool observations. The application core is pinned to its
//! upstream source tree. Only count(), transport signals and file metadata
//! are available here. Do not read a device, session, or file contents.
use crate::auth::unix_now_secs;
use fqapi_core::upstream::http::observer::{Outcome, Sample, Service};
use std::{
    cell::Cell,
    future::Future,
    path::Path,
    sync::{Arc, Mutex},
    time::UNIX_EPOCH,
};

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct PoolTelemetry {
    pub last_upstream_at: u64,
    pub last_error_at: u64,
    pub last_saved_at: u64,
    pub save_failures: u64,
    pub refill_started: u64,
    pub refill_finished: u64,
    pub refill_failures: u64,
    pub saving_failed: bool,
    pub refilling: bool,
    pub load_warning: bool,
}

#[derive(Default)]
pub(crate) struct Activity(Mutex<PoolTelemetry>);

struct Request {
    activity: Arc<Activity>,
    registration: Cell<bool>,
    failed: Cell<bool>,
}

tokio::task_local! {
    static CURRENT: Request;
}

impl Activity {
    pub(crate) fn new(load_warning: bool) -> Self {
        Self(Mutex::new(PoolTelemetry {
            load_warning,
            last_error_at: if load_warning {
                unix_now_secs() as u64
            } else {
                0
            },
            ..Default::default()
        }))
    }

    pub(crate) async fn observe<F: Future>(self: &Arc<Self>, work: F) -> F::Output {
        let request = Request {
            activity: self.clone(),
            registration: Cell::new(false),
            failed: Cell::new(false),
        };
        CURRENT.scope(request, work).await
    }

    // Called in the blocking sampler, never on a request's I/O path.
    pub(crate) fn snapshot(&self, path: &Path, count: usize) -> PoolTelemetry {
        let file = std::fs::symlink_metadata(path);
        let modified = file
            .as_ref()
            .ok()
            .filter(|m| m.is_file())
            .and_then(|m| m.modified().ok())
            .and_then(|v| v.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs());
        let file_ok = match file {
            Ok(m) => m.is_file() && m.len() > 0 && !m.permissions().readonly(),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && count == 0,
        };
        let dir_ok = path
            .parent()
            .and_then(|p| p.metadata().ok())
            .is_some_and(|m| m.is_dir() && !m.permissions().readonly());
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let bad = !file_ok || !dir_ok || (modified == 0 && t.last_saved_at != 0);
        if bad && !t.saving_failed {
            t.save_failures += 1;
            t.last_error_at = unix_now_secs() as u64;
        }
        t.saving_failed = bad;
        if modified > 0 {
            t.last_saved_at = modified;
        }
        *t
    }
}

impl Request {
    fn start(&self) {
        if !self.registration.replace(true) {
            let mut t = self.activity.0.lock().unwrap_or_else(|e| e.into_inner());
            t.refill_started += 1;
            t.refilling = true;
        }
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if self.registration.get() {
            let mut t = self.activity.0.lock().unwrap_or_else(|e| e.into_inner());
            t.refill_finished += 1;
            t.refilling = t.refill_started > t.refill_finished;
            if self.failed.get() {
                t.refill_failures += 1;
                t.last_error_at = unix_now_secs() as u64;
            }
        }
    }
}

// The existing transport observer covers request-scoped exchanges only.
// Background capacity changes are captured separately by sampling count().
pub(crate) fn started(service: Service) {
    if service == Service::Registration {
        let _ = CURRENT.try_with(Request::start);
    }
}

pub(crate) fn finished(sample: Sample) {
    let _ = CURRENT.try_with(|request| {
        if sample.service == Service::Registration {
            request.start();
            if sample.outcome != Outcome::Success {
                request.failed.set(true);
            }
        } else if sample.outcome == Outcome::Success {
            request
                .activity
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last_upstream_at = unix_now_secs() as u64;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn exchanges_are_request_scoped_and_cancellation_clears_activity() {
        let activity = Arc::new(Activity::default());
        let other = Arc::new(Activity::default());
        activity
            .observe(async {
                started(Service::Registration);
                assert!(activity.0.lock().unwrap().refilling);
                assert!(!other.0.lock().unwrap().refilling);
                finished(Sample {
                    service: Service::Registration,
                    outcome: Outcome::Network,
                    status: None,
                    elapsed: Default::default(),
                });
            })
            .await;
        let t = *activity.0.lock().unwrap();
        assert!(!t.refilling);
        assert_eq!(
            (t.refill_started, t.refill_finished, t.refill_failures),
            (1, 1, 1)
        );
        tokio::select! {
            biased;
            _=activity.observe(async {started(Service::Registration); std::future::pending::<()>().await})=>unreachable!(),
            _=std::future::ready(())=>{}
        }
        assert!(!activity.0.lock().unwrap().refilling);
    }

    #[test]
    fn metadata_detects_missing_and_invalid_storage_without_opening_pool() {
        let dir = std::env::temp_dir().join(format!("pool-storage-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("pool.json");
        let activity = Activity::default();
        assert!(!activity.snapshot(&path, 0).saving_failed);
        assert!(activity.snapshot(&path, 1).saving_failed);
        std::fs::write(&path, b"fixture").unwrap();
        let t = activity.snapshot(&path, 1);
        assert!(!t.saving_failed && t.last_saved_at > 0);
        std::fs::remove_file(&path).unwrap();
        assert!(activity.snapshot(&path, 0).saving_failed);
        std::fs::remove_dir(dir).unwrap();
    }
}
