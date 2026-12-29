use super::{error, operations, AdminState, Control};
use crate::app::AppState;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{atomic::Ordering, Arc};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    max_concurrent: usize,
    queue_capacity: usize,
    queue_timeout_ms: u64,
    circuit_failures: u32,
    circuit_cooldown_secs: u64,
    cpu_percent: u8,
    memory_percent: u8,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_concurrent: 64,
            queue_capacity: 128,
            queue_timeout_ms: 3000,
            circuit_failures: 5,
            circuit_cooldown_secs: 30,
            cpu_percent: 0,
            memory_percent: 0,
        }
    }
}
impl Limits {
    pub(super) fn valid(&self) -> bool {
        self.max_concurrent <= 4096
            && self.queue_capacity <= 4096
            && (1..=60000).contains(&self.queue_timeout_ms)
            && self.circuit_failures <= 100
            && (1..=3600).contains(&self.circuit_cooldown_secs)
            && self.cpu_percent <= 100
            && self.memory_percent <= 100
    }
}

#[derive(Default)]
pub(super) struct Pressure {
    limits: [u8; 2],
    streak: u8,
}
impl Pressure {
    // Require three consecutive samples to change state in either direction.
    // Unknown values must never count as evidence of recovery.
    fn next(&mut self, active: bool, data: &Value) -> bool {
        let cpu = data["cpu_percent"]
            .as_f64()
            .filter(|v| (0.0..=100.0).contains(v));
        let memory = data["memory_used"]
            .as_u64()
            .zip(data["memory_total"].as_u64())
            .filter(|(used, total)| *total > 0 && used <= total)
            .map(|(used, total)| 100.0 * used as f64 / total as f64);
        let mut trigger = false;
        let mut recovered = true;
        for (limit, value) in self.limits.into_iter().zip([cpu, memory]) {
            if limit == 0 {
                continue;
            }
            trigger |= value.is_some_and(|v| v >= f64::from(limit));
            recovered &= value.is_some_and(|v| v <= f64::from(limit.saturating_sub(5)));
        }
        let should_change = if active { recovered } else { trigger };
        if should_change {
            self.streak += 1;
            if self.streak == 3 {
                self.streak = 0;
                return !active;
            }
        } else {
            self.streak = 0;
        }
        active
    }
}

impl Control {
    pub(super) fn configure_stability(&self, s: &Limits) {
        self.upstream
            .configure(s.circuit_failures, s.circuit_cooldown_secs);
        let mut pressure = self.pressure.lock().unwrap_or_else(|e| e.into_inner());
        let limits = [s.cpu_percent, s.memory_percent];
        self.admission
            .configure(s.max_concurrent, s.queue_capacity, s.queue_timeout_ms);
        if pressure.limits != limits {
            *pressure = Pressure { limits, streak: 0 };
            self.admission.set_overloaded(false);
        }
    }
    pub(super) fn sample_pressure(&self, data: &Value) {
        let mut pressure = self.pressure.lock().unwrap_or_else(|e| e.into_inner());
        let active = self.admission.overloaded();
        let next = pressure.next(active, data);
        if next != active {
            self.admission.set_overloaded(next);
        }
    }
    pub(super) async fn observe(&self, app: &AppState, start: bool) {
        let _guard = self.observation.lock().await;
        let state = if self.admission.draining() || app.config.is_disabled() {
            "maintenance"
        } else if self.admission.overloaded() {
            "down"
        } else {
            "up"
        };
        if let Err(e) = self.store.record_availability(state, start).await {
            self.storage_error.store(true, Ordering::Relaxed);
            log::error!("availability persistence failed: {e}");
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Drain {
    draining: bool,
}
pub(super) async fn drain(
    State(state): State<Arc<AdminState>>,
    Json(body): Json<Drain>,
) -> Response {
    let _guard = state.switch.lock().await;
    let c = &state.control;
    let _updates = c.updates.lock().await;
    c.admission.set_draining(body.draining);
    c.observe(&state.app, false).await;
    c.audit(
        "优雅排空",
        if body.draining {
            "开始排空"
        } else {
            "结束排空"
        },
    )
    .await;
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    days: u32,
}
pub(super) async fn availability(
    State(state): State<Arc<AdminState>>,
    Query(w): Query<Window>,
) -> Response {
    if !matches!(w.days, 1 | 7 | 30) {
        return error(StatusCode::BAD_REQUEST, "可用率时间范围无效");
    }
    operations::result(state.control.store.availability(w.days).await)
}
pub(super) async fn rankings(
    State(state): State<Arc<AdminState>>,
    Query(w): Query<Window>,
) -> Response {
    if !matches!(w.days, 1 | 7 | 30) {
        return error(StatusCode::BAD_REQUEST, "排行时间范围无效");
    }
    operations::result(state.control.store.rankings(w.days).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn pressure_requires_sustained_load_and_complete_recovery() {
        let mut pressure = Pressure {
            limits: [80, 90],
            streak: 0,
        };
        let high = json!({"cpu_percent":80});
        let low = json!({"cpu_percent":75,"memory_total":100,"memory_used":85});
        let memory = json!({"memory_total":100,"memory_used":91});
        for value in [&high, &high, &low, &high, &memory] {
            assert!(!pressure.next(false, value));
        }
        assert!(pressure.next(false, &memory));
        for value in [
            &low,
            &low,
            &json!({"cpu_percent":0}),
            &low,
            &low,
            &json!({"cpu_percent":76,"memory_total":100,"memory_used":10}),
            &low,
            &low,
        ] {
            assert!(pressure.next(true, value));
        }
        assert!(!pressure.next(true, &low));
        assert!(!Limits {
            queue_timeout_ms: 0,
            ..Default::default()
        }
        .valid());
        assert!(!Limits {
            memory_percent: 101,
            ..Default::default()
        }
        .valid());
    }
}
