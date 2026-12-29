use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use super::alerts::{Alerts, ErrorWindow, Thresholds};
use super::backup::Backups;
use super::cache::{Cache, CachePolicy};
use crate::app::AppState;
use crate::auth::unix_now_secs;
use crate::config::ServerConfig;
use crate::monitor::Monitor;
use crate::store::Store;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub max_instances: usize,
    pub rate_limit_rps: u32,
    pub rate_limit_burst: u32,
    pub global_rate_limit_rps: u32,
    pub global_rate_limit_burst: u32,
    pub request_timeout_secs: u64,
    pub log_level: String,
    pub cache: CachePolicy,
    #[serde(default)]
    pub alerts: Thresholds,
    #[serde(default)]
    pub stability: super::stability::Limits,
}

impl From<&ServerConfig> for Settings {
    fn from(cfg: &ServerConfig) -> Self {
        Self {
            max_instances: cfg.max_instances,
            rate_limit_rps: cfg.rate_limit_rps,
            rate_limit_burst: cfg.rate_limit_burst,
            global_rate_limit_rps: cfg.global_rate_limit_rps,
            global_rate_limit_burst: cfg.global_rate_limit_burst,
            request_timeout_secs: cfg.request_timeout_secs,
            log_level: cfg.log_level.clone(),
            alerts: Thresholds::default(),
            stability: Default::default(),
            cache: CachePolicy {
                global_mib: 0,
                instance_mib: 512,
                idle_days: 0,
                min_free_mib: 1024,
                pressure_cleanup: false,
            },
        }
    }
}

impl Settings {
    pub(super) fn valid(&self) -> bool {
        (1..=4096).contains(&self.max_instances)
            && [
                self.rate_limit_rps,
                self.rate_limit_burst,
                self.global_rate_limit_rps,
                self.global_rate_limit_burst,
            ]
            .into_iter()
            .all(|v| (1..=1_000_000).contains(&v))
            && (1..=600).contains(&self.request_timeout_secs)
            && matches!(
                self.log_level.as_str(),
                "error" | "warn" | "info" | "debug" | "trace"
            )
            && (1..=16_777_216).contains(&self.cache.instance_mib)
            && self.cache.global_mib <= 16_777_216
            && self.cache.min_free_mib <= 16_777_216
            && self.cache.idle_days <= 3650
            && self.alerts.valid()
            && self.stability.valid()
    }
}

fn empty_sample() -> Value {
    json!({"cpu_percent":null,"memory_total":null,"memory_used":null,"disk_total":null,"disk_free":null,"rx_bytes":null,"tx_bytes":null,"rx_bps":null,"tx_bps":null})
}

pub struct Control {
    pub store: Arc<Store>,
    pub(crate) cache: Cache,
    // Publish the version and its settings together. A dashboard request must
    // never associate a pre-update form with a post-update revision.
    current: RwLock<(Arc<Settings>, i64)>,
    pub(super) system: RwLock<Value>,
    pub(super) concurrent: Arc<AtomicUsize>,
    pub(super) storage_error: AtomicBool,
    pub(crate) analytics: super::analytics::Analytics,
    pub(crate) admission: crate::admission::Admission,
    pub(super) pressure: std::sync::Mutex<super::stability::Pressure>,
    pub(super) observation: tokio::sync::Mutex<()>,
    pub(crate) upstream: super::upstream::Monitor,
    pub(super) updates: tokio::sync::Mutex<()>,
    pub(super) egress: super::egress::Egress,
    pub(super) alerts: Option<Alerts>,
    pub(super) active_alerts: RwLock<Option<Vec<String>>>,
    pub(super) errors: ErrorWindow,
    pub(super) backups: Backups,
    pub(super) jobs: super::jobs::Jobs,
    pub(super) pools: RwLock<super::pools::Snapshot>,
}

pub(crate) struct InFlight(Arc<AtomicUsize>);
impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Control {
    pub async fn open(app: &AppState) -> Result<Arc<Self>, String> {
        let dir = app.config.data_dir.clone();
        let store = Arc::new(
            tokio::task::spawn_blocking(move || Store::open(&dir))
                .await
                .map_err(|e| e.to_string())??,
        );
        let defaults = Settings::from(app.config.as_ref());
        let stored = store.settings().await?;
        let enabled = stored.is_some();
        let settings = match stored {
            Some(value) => {
                let stored: Settings = serde_json::from_value(value)
                    .map_err(|e| format!("invalid admin settings: {e}"))?;
                if !stored.valid() && stored != defaults {
                    return Err("invalid saved admin settings".into());
                }
                stored
            }
            None => defaults.clone(),
        };
        let version = store.ensure_baseline(json!(&settings), enabled).await?;
        let backups = Backups::open(&store).await?;
        let control = Arc::new(Self {
            store,
            cache: Cache::for_runtime(&app.config.data_dir),
            current: RwLock::new((Arc::new(defaults), version)),
            concurrent: Arc::default(),
            storage_error: AtomicBool::new(false),
            system: RwLock::new(empty_sample()),
            analytics: Default::default(),
            admission: Default::default(),
            pressure: Default::default(),
            observation: Default::default(),
            upstream: Default::default(),
            updates: tokio::sync::Mutex::new(()),
            egress: super::egress::Egress::open(&app.config.data_dir)?,
            alerts: Alerts::from_env()?,
            active_alerts: RwLock::default(),
            errors: ErrorWindow::default(),
            backups,
            jobs: Default::default(),
            pools: Default::default(),
        });
        control.apply_version(app, settings, version).await;
        Ok(control)
    }

    #[cfg(test)]
    pub(super) async fn apply(&self, app: &AppState, settings: Settings) {
        self.apply_version(app, settings, self.versioned_settings().1)
            .await;
    }

    pub(super) async fn apply_version(&self, app: &AppState, settings: Settings, version: i64) {
        app.instances.resize(settings.max_instances).await;
        app.replay_cache.resize(
            settings.global_rate_limit_rps,
            app.config.timestamp_skew_secs,
        );
        self.configure_stability(&settings.stability);
        self.cache.configure(settings.cache.clone());
        if let Some(alerts) = &self.alerts {
            alerts.configure(&settings.alerts);
        }
        if let Ok(level) = settings.log_level.parse() {
            log::set_max_level(level);
        }
        *self.current.write().unwrap_or_else(|e| e.into_inner()) = (Arc::new(settings), version);
    }

    pub(super) fn settings(&self) -> Arc<Settings> {
        self.versioned_settings().0
    }

    pub(super) fn versioned_settings(&self) -> (Arc<Settings>, i64) {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn global_limit(&self) -> (u32, u32) {
        let s = self.settings();
        (s.global_rate_limit_rps, s.global_rate_limit_burst)
    }

    pub(crate) fn instance_limit(&self, key: &str) -> Option<(u32, u32)> {
        if let Some(policy) = self.store.policy(key) {
            if policy.banned {
                return None;
            }
            if let (Some(rps), Some(burst)) = (policy.rps, policy.burst) {
                return Some((rps, burst));
            }
        }
        let s = self.settings();
        Some((s.rate_limit_rps, s.rate_limit_burst))
    }

    pub(crate) fn timeout(&self) -> u64 {
        self.settings().request_timeout_secs
    }
    pub(crate) fn enter(&self) -> InFlight {
        self.concurrent.fetch_add(1, Ordering::Relaxed);
        InFlight(self.concurrent.clone())
    }

    pub(crate) fn record(
        &self,
        key: Option<&str>,
        status: u16,
        elapsed_ms: u64,
        local_rejection: bool,
    ) {
        if (500..600).contains(&status) && !local_rejection {
            self.errors.add(unix_now_secs());
        }
        self.store
            .record(key, !(200..400).contains(&status), elapsed_ms);
    }

    pub(super) async fn audit(&self, action: &str, detail: &str) {
        if let Err(e) = self.store.audit(action, detail).await {
            self.storage_error.store(true, Ordering::Relaxed);
            log::error!("admin audit failed ({action}): {e}");
        }
    }

    pub async fn start(
        self: &Arc<Self>,
        app: AppState,
        shutdown: CancellationToken,
    ) -> Result<(i64, tokio::task::JoinHandle<Result<(), &'static str>>), String> {
        let run_id = self
            .store
            .begin_run(super::updates::current_version())
            .await?;
        self.observe(&app, true).await;
        let control = self.clone();
        let worker = supervised_worker(shutdown.clone(), async move {
            let dir = app.config.data_dir.clone();
            let heartbeat = async {
                loop {
                    tokio::select! {
                        biased;
                        _=shutdown.cancelled()=>break,
                        _=tokio::time::sleep(Duration::from_secs(30))=>{}
                    }
                    if let Err(e) = control.store.heartbeat(run_id).await {
                        log::warn!("failed to persist service heartbeat: {e}");
                    }
                }
            };
            let samples = async {
                let mut monitor = Monitor::default();
                let mut ticks = tokio::time::interval(Duration::from_secs(5));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut warnings = super::alerts::Warnings::default();
                let mut pools = super::pools::Sampler::default();
                loop {
                    tokio::select! { biased; _=shutdown.cancelled()=>break,_=ticks.tick()=>{} }
                    let flush = control.store.flush().await;
                    control
                        .storage_error
                        .store(flush.is_err(), Ordering::Relaxed);
                    if let Err(e) = flush {
                        log::error!("admin persistence failed: {e}");
                    }
                    let root = dir.clone();
                    let sample = tokio::task::spawn_blocking(move || {
                        let data = monitor.sample(&root);
                        (monitor, data)
                    })
                    .await;
                    match sample {
                        Ok((next, data)) => {
                            monitor = next;
                            control.sample_pressure(&data);
                            if let Err(e) = control.store.record_host(&data).await {
                                control.storage_error.store(true, Ordering::Relaxed);
                                log::warn!("host history persistence failed: {e}");
                            }
                            *control.system.write().unwrap_or_else(|e| e.into_inner()) = data;
                        }
                        Err(e) => {
                            log::error!("host sample failed: {e}");
                            monitor = Monitor::default();
                            control.sample_pressure(&empty_sample());
                            *control.system.write().unwrap_or_else(|e| e.into_inner()) =
                                empty_sample();
                        }
                    }
                    control.observe(&app, false).await;
                    pools.sample(&app, &control).await;
                    warnings.check(&control).await;
                }
            };
            let maintenance = super::jobs::schedule(&app, &shutdown);
            let remote = super::jobs::offsite(&app, &shutdown);
            tokio::join!(
                samples,
                maintenance,
                heartbeat,
                remote,
                super::reports::schedule(&control, &shutdown)
            );
        });
        Ok((run_id, worker))
    }
}

/// If the maintenance worker panics or is cancelled, drain the HTTP servers
/// and let main record a failed run. The process supervisor can then recover
/// the entire service instead of leaving a partially functioning process.
fn supervised_worker(
    shutdown: CancellationToken,
    worker: impl std::future::Future<Output = ()> + Send + 'static,
) -> tokio::task::JoinHandle<Result<(), &'static str>> {
    let guard = shutdown.clone().drop_guard();
    tokio::spawn(async move {
        let _guard = guard;
        worker.await;
        shutdown
            .is_cancelled()
            .then_some(())
            .ok_or("admin worker stopped unexpectedly")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unexpected_worker_exit_initiates_failed_shutdown() {
        let shutdown = CancellationToken::new();
        let handle = supervised_worker(shutdown.clone(), async {});
        assert!(handle.await.unwrap().is_err());
        assert!(shutdown.is_cancelled());

        let shutdown = CancellationToken::new();
        let handle = supervised_worker(shutdown.clone(), std::future::pending());
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        assert!(shutdown.is_cancelled());

        let shutdown = CancellationToken::new();
        let handle = supervised_worker(shutdown.clone(), shutdown.clone().cancelled_owned());
        shutdown.cancel();
        handle.await.unwrap().unwrap();
    }
}
