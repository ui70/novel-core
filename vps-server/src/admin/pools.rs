//! Read-only, process-local pool observations. Sampling never creates an instance.
use super::{error, maintenance::check, operations::result, AdminState, Control};
use crate::pool_observation::PoolTelemetry;
use crate::{
    app::AppState,
    auth::{is_valid_instance_id, unix_now_secs},
    instances::{PoolChange, PoolReading},
    store::pools::{valid_kind, PoolEvent, PoolSample},
};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use fqapi_core::device::{MAX_POOL_SIZE, MIN_POOL_SIZE};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Snapshot {
    time: i64,
    rows: Vec<Row>,
    encrypted: usize,
    pub(super) alarms: Option<[bool; 5]>,
}

#[derive(Serialize)]
struct Row {
    key: String,
    note: String,
    last_seen: i64,
    devices: Option<usize>,
    low: bool,
    empty: bool,
    min_devices: usize,
    max_devices: usize,
    state: &'static str,
    since: i64,
    last_upstream_at: u64,
    last_error_at: u64,
    last_saved_at: u64,
    refilling: bool,
    saving_failed: bool,
}

#[derive(Default)]
struct Previous {
    count: Option<usize>,
    stats: PoolTelemetry,
    state: &'static str,
    since: i64,
    low_since: Option<i64>,
    empty_since: Option<i64>,
    failed_since: Option<i64>,
}

#[derive(Default)]
pub(super) struct Sampler {
    previous: HashMap<String, Previous>,
    // Creation can fail before there is a pool to sample. Keep a bounded
    // last-seen list until a successful load or expiry.
    failures: HashMap<String, (i64, i64)>,
    pending: VecDeque<PoolEvent>,
}

fn elapsed(start: &mut Option<i64>, active: bool, now: i64) -> i64 {
    if active {
        now.saturating_sub(*start.get_or_insert(now))
    } else {
        *start = None;
        0
    }
}

impl Sampler {
    fn collect(
        &mut self,
        now: i64,
        changes: VecDeque<PoolChange>,
        readings: Vec<PoolReading>,
    ) -> (Snapshot, PoolSample) {
        for change in changes {
            let PoolChange { key, kind, time } = change;
            match kind {
                "load_failed" => {
                    if let Some(failure) = self.failures.get_mut(&key) {
                        failure.1 = time;
                        continue;
                    }
                    self.failures.insert(key.clone(), (time, time));
                }
                "unloaded" => {
                    // A successful retry may have been evicted before the next sample.
                    self.failures.remove(&key);
                    self.previous.remove(&key);
                }
                "loaded" => {
                    self.previous.remove(&key);
                }
                _ => {}
            }
            self.pending.push_back(PoolEvent {
                time,
                key,
                kind,
                count: None,
            });
        }
        let mut snapshot = Snapshot {
            time: now,
            ..Default::default()
        };
        let mut sample = PoolSample {
            time: now,
            loaded: readings.len(),
            ..Default::default()
        };
        let mut alarms = [false; 5];
        let mut active_faults = 0;
        let mut next = HashMap::with_capacity(readings.len());
        for PoolReading {
            key,
            count,
            last_seen,
            telemetry: t,
            encrypted,
        } in readings
        {
            let mut old = self.previous.remove(&key).unwrap_or_default();
            let mut emit = |kind| {
                self.pending.push_back(PoolEvent {
                    time: now,
                    key: key.clone(),
                    kind,
                    count: Some(count),
                })
            };
            let load_error = t.load_warning && t.last_saved_at == 0;
            let observed = count > 0
                || t.refill_started > 0
                || old.low_since.is_some()
                || old.count.is_some_and(|n| n > 0);
            let low = observed && count < MIN_POOL_SIZE;
            let empty = low && count == 0;
            let state = if load_error {
                "load_failed"
            } else if t.saving_failed {
                "save_failed"
            } else if t.refilling {
                "refilling"
            } else if !observed {
                "unknown"
            } else if empty {
                "empty"
            } else if low {
                "low"
            } else {
                "healthy"
            };
            if t.load_warning && !old.stats.load_warning {
                emit("load_failed");
            }
            if t.refill_started > old.stats.refill_started {
                emit("refill_start");
            }
            if old.count.is_some_and(|n| n > count) {
                emit("removed");
            }
            if old.count.is_some_and(|n| n != count) {
                emit("capacity");
            }
            if t.refill_failures > old.stats.refill_failures {
                emit("refill_failed");
            }
            if t.refill_finished > old.stats.refill_finished {
                emit("refill_end");
            }
            if t.save_failures > old.stats.save_failures {
                emit("save_failed");
            }
            if low && old.low_since.is_none() {
                emit("low");
            }
            if empty && old.empty_since.is_none() {
                emit("empty");
            }
            let retry = self.failures.remove(&key).is_some();
            if !load_error
                && !t.saving_failed
                && (retry
                    || old.failed_since.is_some()
                    || old.state == "load_failed"
                    || (old.low_since.is_some() && !low))
            {
                emit("recovered");
            }
            let active = last_seen >= now - 300;
            let low_age = elapsed(&mut old.low_since, low, now);
            let empty_age = elapsed(&mut old.empty_since, empty, now);
            let failed_age = elapsed(&mut old.failed_since, t.saving_failed, now);
            let unavailable = active && empty && empty_age >= 60;
            let failed = t.saving_failed && failed_age >= 30;
            alarms[0] |= unavailable;
            alarms[1] |= active && !empty && low && low_age >= 180;
            alarms[2] |= failed;
            alarms[3] |= load_error;
            active_faults += usize::from(load_error || failed || unavailable);
            sample.devices += count;
            sample.low += usize::from(low);
            // Capacity is independent of the current operation. An empty
            // pool remains unavailable while registration is in progress.
            sample.abnormal += usize::from(empty || load_error || t.saving_failed);
            sample.refilling += usize::from(t.refilling);
            snapshot.encrypted += usize::from(encrypted);
            if state != old.state {
                old.since = now;
            }
            snapshot.rows.push(Row {
                key: key.clone(),
                note: String::new(),
                last_seen,
                devices: Some(count),
                low,
                empty,
                min_devices: MIN_POOL_SIZE,
                max_devices: MAX_POOL_SIZE,
                state,
                since: old.since,
                last_upstream_at: t.last_upstream_at,
                last_error_at: t.last_error_at,
                last_saved_at: t.last_saved_at,
                refilling: t.refilling,
                saving_failed: t.saving_failed,
            });
            old.stats = t;
            old.count = Some(count);
            old.state = state;
            next.insert(key, old);
        }
        self.previous = next;
        self.failures.retain(|_, (_, last)| *last >= now - 86400);
        if self.failures.len() > 256 {
            let mut age: Vec<_> = self
                .failures
                .iter()
                .map(|(k, (_, t))| (*t, k.clone()))
                .collect();
            age.sort_unstable();
            for (_, key) in age.into_iter().take(self.failures.len() - 256) {
                self.failures.remove(&key);
            }
        }
        for (key, &(since, last_seen)) in &self.failures {
            snapshot.rows.push(Row {
                key: key.clone(),
                note: String::new(),
                last_seen,
                devices: None,
                low: false,
                empty: false,
                min_devices: MIN_POOL_SIZE,
                max_devices: MAX_POOL_SIZE,
                state: "load_failed",
                since,
                last_upstream_at: 0,
                last_error_at: last_seen as u64,
                last_saved_at: 0,
                refilling: false,
                saving_failed: false,
            });
        }
        sample.abnormal += self.failures.len();
        alarms[3] |= !self.failures.is_empty();
        alarms[4] = active_faults + self.failures.len() >= 3;
        snapshot.alarms = Some(alarms);
        (snapshot, sample)
    }

    pub(super) async fn sample(&mut self, app: &AppState, c: &Control) {
        let (changes, readings) = match app.instances.sample_pools().await {
            Ok(sample) => sample,
            Err(e) => {
                c.pools.write().unwrap_or_else(|e| e.into_inner()).alarms = None;
                log::warn!("pool observation failed: {e}");
                return;
            }
        };
        let (mut snapshot, sample) = self.collect(unix_now_secs(), changes, readings);
        for row in &mut snapshot.rows {
            if let Some(p) = c.store.policy(&row.key) {
                row.note = p.note;
            }
        }
        *c.pools.write().unwrap_or_else(|e| e.into_inner()) = snapshot;
        if self.pending.len() > 10_000 {
            let excess = self.pending.len() - 10_000;
            self.pending.drain(..excess);
            log::warn!("pool event buffer full, discarded {excess} oldest events");
        }
        match c
            .store
            .record_pools(sample, self.pending.iter().cloned().collect())
            .await
        {
            Ok(()) => self.pending.clear(),
            Err(e) => {
                c.storage_error
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                log::warn!("pool history persistence failed: {e}");
            }
        }
    }
}

pub(super) async fn list(State(state): State<Arc<AdminState>>) -> Response {
    let data = state
        .control
        .pools
        .read()
        .unwrap_or_else(|e| e.into_inner());
    Json(json!({"time":data.time,"rows":data.rows})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    hours: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Filter {
    #[serde(default)]
    key: String,
    #[serde(default)]
    kind: String,
    hours: u32,
    page: u32,
}

pub(super) async fn history(
    State(state): State<Arc<AdminState>>,
    Query(q): Query<Window>,
) -> Response {
    if !matches!(q.hours, 1 | 24 | 168) {
        return error(StatusCode::BAD_REQUEST, "请选择 1 小时、24 小时或 7 天");
    }
    result(state.control.store.pool_history(q.hours).await)
}

pub(super) async fn events(
    State(state): State<Arc<AdminState>>,
    Query(q): Query<Filter>,
) -> Response {
    if !matches!(q.hours, 1 | 24 | 168)
        || !(1..=334).contains(&q.page)
        || (!q.key.is_empty() && !is_valid_instance_id(&q.key))
        || (!q.kind.is_empty() && !valid_kind(&q.kind))
    {
        return error(StatusCode::BAD_REQUEST, "设备池事件筛选条件无效");
    }
    result(
        state
            .control
            .store
            .pool_events(q.key, q.kind, q.hours, q.page)
            .await,
    )
}

impl Snapshot {
    fn checks(&self, now: i64) -> Vec<serde_json::Value> {
        if self.time == 0 || !(0..=30).contains(&(now - self.time)) {
            return vec![check("设备池采样", "warn", "尚无近期采样，请稍后重试")];
        }
        let count = |state: &str| self.rows.iter().filter(|r| r.state == state).count();
        let loaded = self.rows.iter().filter(|r| r.devices.is_some()).count();
        let load = count("load_failed");
        let unknown = count("unknown");
        let saved = self.rows.iter().filter(|r| r.last_saved_at != 0).count();
        let failed = self.rows.iter().filter(|r| r.saving_failed).count();
        let low = self.rows.iter().filter(|r| r.low && !r.empty).count();
        let empty = self.rows.iter().filter(|r| r.empty).count();
        let refilling = self.rows.iter().filter(|r| r.refilling).count();
        let level = |error: bool, warn: bool| {
            if error {
                "error"
            } else if warn || loaded == 0 {
                "warn"
            } else {
                "ok"
            }
        };
        vec![
            check("加载与格式",level(load>0,false),&format!("已加载 {loaded} 个，加载或文件解析异常 {load} 个。按最近加载结果判断，不重新读取设备内容")),
            check("加密存储策略",level(false,self.encrypted!=loaded),&format!("已加载的池中有 {} 个要求加密存储，共 {loaded} 个",self.encrypted)),
            check("持久化",level(failed>0,saved==0),&format!("已观测到文件修改时间 {saved} 个，当前存储异常 {failed} 个。按文件和目录状态判断，无法确认每次写入结果")),
            check("容量与使用",level(empty>0,low+unknown+refilling>0),&format!("空池 {empty} 个，偏低 {low} 个，补充中 {refilling} 个，未观测 {unknown} 个")),
        ]
    }
}

pub(super) async fn diagnostics(State(state): State<Arc<AdminState>>) -> Response {
    let Ok(_guard) = state.diagnostic.try_lock() else {
        return error(StatusCode::CONFLICT, "正在执行诊断");
    };
    let root = state.app.config.data_dir.clone();
    let threshold = state.control.settings().cache.min_free_mib;
    let Ok(mut checks) =
        tokio::task::spawn_blocking(move || super::maintenance::storage_checks(&root, threshold))
            .await
    else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "设备池存储检查未完成");
    };
    let now = unix_now_secs();
    checks.extend(
        state
            .control
            .pools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .checks(now),
    );
    state
        .control
        .audit("设备池诊断", "已检查数据目录、可用空间和最近的设备池采样")
        .await;
    Json(json!({"time":now,"checks":checks})).into_response()
}
