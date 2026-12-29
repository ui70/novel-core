mod telegram;

use super::Control;
use crate::auth::unix_now_secs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) struct Alerts {
    queue: tokio::sync::mpsc::Sender<telegram::Job>,
    settings: tokio::sync::watch::Sender<Thresholds>,
    last_test: Mutex<Option<Instant>>,
}

pub(super) async fn test_notification(c: &Control) -> Result<(), String> {
    let alerts = c.alerts.as_ref().ok_or("尚未配置 Telegram 通知")?;
    let mut last = alerts.last_test.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|time| time.elapsed() < Duration::from_secs(60)) {
        return Err("测试通知每 60 秒仅可发送一次".into());
    }
    let notice = Notice {
        kind: "测试通知",
        message: "Novel Core 管理面板 Telegram 测试通知",
        muted: false,
        pending: None,
        delivered: Arc::default(),
    };
    alerts
        .enqueue(c, vec![notice], true)
        .map_err(|_| "Telegram 通知队列繁忙")?;
    *last = Some(Instant::now());
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Thresholds {
    error_count: u32,
    cooldown_minutes: u32,
    cpu_percent: u8,
    memory_percent: u8,
    #[serde(default)]
    quiet_start: u16,
    #[serde(default)]
    quiet_end: u16,
}

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            error_count: 5,
            cooldown_minutes: 30,
            cpu_percent: 0,
            memory_percent: 0,
            quiet_start: 0,
            quiet_end: 0,
        }
    }
}
impl Thresholds {
    pub(super) fn valid(&self) -> bool {
        self.error_count <= 1_000_000
            && (1..=1440).contains(&self.cooldown_minutes)
            && self.cpu_percent <= 100
            && self.memory_percent <= 100
            && self.quiet_start < 1440
            && self.quiet_end < 1440
    }

    fn quiet(&self, now: i64) -> bool {
        let minute = (now.rem_euclid(86_400) / 60) as u16;
        if self.quiet_start <= self.quiet_end {
            (self.quiet_start..self.quiet_end).contains(&minute)
        } else {
            minute >= self.quiet_start || minute < self.quiet_end
        }
    }
}

// Count the entire minute even if the 200-row request log has wrapped.
pub(super) struct ErrorWindow(std::sync::Mutex<[(i64, u64); 60]>);
impl Default for ErrorWindow {
    fn default() -> Self {
        Self(std::sync::Mutex::new([(0, 0); 60]))
    }
}
impl ErrorWindow {
    pub(super) fn add(&self, now: i64) {
        let mut seconds = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let second = &mut seconds[now.rem_euclid(60) as usize];
        if second.0 != now {
            *second = (now, 0);
        }
        second.1 += 1;
    }
    fn count(&self, now: i64) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(time, _)| *time > now - 60 && *time <= now)
            .map(|s| s.1)
            .sum()
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Reading {
    Disabled,
    Unknown,
    Firing,
    Normal,
}

impl Reading {
    fn new(enabled: bool, triggered: Option<bool>) -> Self {
        match (enabled, triggered) {
            (false, _) => Self::Disabled,
            (_, None) => Self::Unknown,
            (_, Some(true)) => Self::Firing,
            (_, Some(false)) => Self::Normal,
        }
    }
}

#[derive(Clone, Copy)]
struct Condition {
    kind: &'static str,
    firing: &'static str,
    resolved: &'static str,
    reading: Reading,
}

const RULES: usize = 12;
fn conditions(c: &Control, now: i64, cfg: &super::control::Settings) -> [Condition; RULES] {
    let t = &cfg.alerts;
    let sample = c.system.read().unwrap_or_else(|e| e.into_inner());
    let low = sample["disk_free"]
        .as_u64()
        .map(|v| v < cfg.cache.min_free_mib * 1024 * 1024);
    let cpu = sample["cpu_percent"]
        .as_f64()
        .filter(|v| (0.0..=100.0).contains(v))
        .map(|v| v >= f64::from(t.cpu_percent));
    let memory = sample["memory_used"]
        .as_u64()
        .zip(sample["memory_total"].as_u64())
        .filter(|(used, total)| *total > 0 && used <= total)
        .map(|(used, total)| {
            u128::from(used) * 100 >= u128::from(total) * u128::from(t.memory_percent)
        });
    let errors = c.errors.count(now) >= u64::from(t.error_count);
    let pool = c.pools.read().unwrap_or_else(|e| e.into_inner()).alarms;
    let pool_reading = |i: usize| Reading::new(true, pool.map(|flags| flags[i]));
    [
        Condition {
            kind: "磁盘空间",
            firing: "Novel Core 数据分区剩余空间低于设定值",
            resolved: "Novel Core 数据分区剩余空间已恢复",
            reading: Reading::new(cfg.cache.min_free_mib > 0, low),
        },
        Condition {
            kind: "数据库写入",
            firing: "Novel Core 管理数据库写入失败",
            resolved: "Novel Core 管理数据库写入已恢复",
            reading: Reading::new(true, Some(c.storage_error.load(Ordering::Relaxed))),
        },
        Condition {
            kind: "服务错误",
            firing: "Novel Core 最近一分钟服务错误次数达到告警阈值",
            resolved: "Novel Core 最近一分钟服务错误次数已降至阈值以下",
            reading: Reading::new(t.error_count > 0, Some(errors)),
        },
        Condition {
            kind: "CPU 使用率",
            firing: "Novel Core 主机 CPU 使用率达到告警阈值",
            resolved: "Novel Core 主机 CPU 使用率已恢复",
            reading: Reading::new(t.cpu_percent > 0, cpu),
        },
        Condition {
            kind: "内存使用率",
            firing: "Novel Core 主机内存使用率达到告警阈值",
            resolved: "Novel Core 主机内存使用率已恢复",
            reading: Reading::new(t.memory_percent > 0, memory),
        },
        Condition {
            kind: "备份校验",
            firing: "Novel Core 备份完整性校验未通过，请检查维护记录",
            resolved: "Novel Core 备份完整性校验已恢复",
            reading: Reading::new(true, c.jobs.verification_failed()),
        },
        Condition {
            kind: "过载保护",
            firing: "Novel Core 主机持续过载，已暂停接收业务请求",
            resolved: "Novel Core 已解除过载保护",
            reading: Reading::new(true, Some(c.admission.overloaded())),
        },
        Condition {
            kind: "设备池为空",
            firing: "Novel Core 活跃实例的设备池已连续为空至少 1 分钟",
            resolved: "Novel Core 当前无活跃实例持续空池",
            reading: pool_reading(0),
        },
        Condition {
            kind: "设备池容量",
            firing: "Novel Core 活跃实例的设备池容量持续低于下限至少 3 分钟",
            resolved: "Novel Core 当前无活跃实例持续处于设备池容量偏低状态",
            reading: pool_reading(1),
        },
        Condition {
            kind: "设备池存储",
            firing: "Novel Core 设备池存储异常持续 30 秒，请检查磁盘与权限",
            resolved: "Novel Core 已加载设备池中无持续存储异常",
            reading: pool_reading(2),
        },
        Condition {
            kind: "设备池加载",
            firing: "Novel Core 实例初始化或设备池文件加载异常，请查看设备池诊断",
            resolved: "Novel Core 当前无已知设备池加载异常",
            reading: pool_reading(3),
        },
        Condition {
            kind: "多池异常",
            firing: "Novel Core 至少 3 个设备池同时异常，请检查本机运行状态",
            resolved: "Novel Core 异常设备池已降至 3 个以下",
            reading: pool_reading(4),
        },
    ]
}

fn severity(kind: &str) -> &'static str {
    match kind {
        "磁盘空间" | "数据库写入" | "服务错误" | "备份校验" | "过载保护" | "设备池为空"
        | "设备池存储" | "设备池加载" | "多池异常" => "critical",
        _ => "warning",
    }
}

fn label(kind: &str) -> &'static str {
    if severity(kind) == "critical" {
        "严重"
    } else {
        "警告"
    }
}

pub(super) fn grouped(mut history: serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Value};
    let mut groups: Vec<Value> = Vec::new();
    for item in history["items"].as_array_mut().into_iter().flatten() {
        let level = severity(item["kind"].as_str().unwrap_or_default());
        item["severity"] = json!(level);
        // History is newest first. Group only simultaneous transitions,
        // keeping firing, resolution and rule changes separate.
        if let Some(group) = groups
            .iter_mut()
            .rev()
            .take_while(|g| g["time"] == item["time"])
            .find(|g| g["severity"] == level && g["state"] == item["state"])
        {
            group["kinds"]
                .as_array_mut()
                .unwrap()
                .push(item["kind"].clone());
        } else {
            groups.push(json!({"time":item["time"],"severity":level,"state":item["state"],"kinds":[item["kind"]]}));
        }
    }
    history["groups"] = Value::Array(groups);
    history
}

fn summary(cond: Condition, pending: bool) -> String {
    let suffix = if pending { "（待确认）" } else { "" };
    format!("【{}】{}{suffix}", label(cond.kind), cond.firing)
}

pub(super) fn active(c: &Control) -> Vec<String> {
    if let Some(snapshot) = &*c.active_alerts.read().unwrap_or_else(|e| e.into_inner()) {
        return snapshot.clone();
    }
    // Before the first assessment, keep the last known open incidents visible.
    conditions(c, unix_now_secs(), &c.settings())
        .into_iter()
        .filter(|cond| c.store.firing_at_start(cond.kind).is_some())
        .map(|cond| summary(cond, true))
        .collect()
}

#[derive(Default)]
struct Episode {
    started: Option<i64>,
    last_notice: Option<Instant>,
    // Only the Telegram consumer can confirm an actual delivery. The
    // corresponding recovery may be queued while the alert is still retrying.
    delivered: Arc<AtomicBool>,
    // A queued message (or its retry) can also enter quiet hours. Reset the
    // flag on recovery so a delayed job never affects the next episode.
    pending: Arc<AtomicBool>,
}

struct Notice {
    kind: &'static str,
    message: &'static str,
    muted: bool,
    pending: Option<Arc<AtomicBool>>,
    delivered: Arc<AtomicBool>,
}

impl Episode {
    fn sample(
        &mut self,
        cond: Condition,
        now: i64,
        cooldown: Duration,
        quiet: bool,
        notify: &mut impl FnMut(Notice),
    ) -> Option<crate::store::AlertEvent> {
        let (state, message, duration_secs) = match cond.reading {
            Reading::Unknown => return None,
            Reading::Firing => {
                let due = self
                    .last_notice
                    .is_none_or(|last| last.elapsed() >= cooldown);
                let pending = self.pending.load(Ordering::Relaxed);
                let emit = if quiet {
                    due && !pending
                } else {
                    due || pending
                };
                if emit {
                    self.pending.store(quiet, Ordering::Relaxed);
                    if !quiet {
                        self.last_notice = Some(Instant::now());
                    }
                    notify(Notice {
                        kind: cond.kind,
                        message: cond.firing,
                        muted: quiet,
                        pending: Some(self.pending.clone()),
                        delivered: self.delivered.clone(),
                    });
                }
                // Repeated notifications do not start another episode.
                if self.started.is_some() {
                    return None;
                }
                self.started = Some(now);
                ("firing", cond.firing, None)
            }
            Reading::Normal | Reading::Disabled => {
                let start = self.started.take()?;
                self.pending = Arc::default();
                let duration = Some(now.saturating_sub(start).max(0) as u64);
                let delivered = std::mem::take(&mut self.delivered);
                if cond.reading == Reading::Disabled {
                    self.last_notice = None;
                    ("disabled", "告警阈值已关闭", duration)
                } else {
                    notify(Notice {
                        kind: cond.kind,
                        message: cond.resolved,
                        muted: quiet,
                        pending: None,
                        delivered,
                    });
                    ("resolved", cond.resolved, duration)
                }
            }
        };
        Some(crate::store::AlertEvent {
            time: now,
            kind: cond.kind,
            state,
            message,
            duration_secs,
        })
    }
}

#[derive(Default)]
pub(super) struct Warnings {
    slots: [Episode; RULES],
    initialized: bool,
    warmup: Option<Instant>,
}

impl Warnings {
    pub(super) async fn check(&mut self, c: &Control) {
        let mut notices = Vec::new();
        self.evaluate(c, |notice| notices.push(notice)).await;
        if let Some(alerts) = &c.alerts {
            alerts.notify(c, notices).await;
        }
    }

    async fn evaluate(&mut self, c: &Control, mut notify: impl FnMut(Notice)) {
        let now = unix_now_secs();
        let cfg = c.settings();
        let cooldown = Duration::from_secs(u64::from(cfg.alerts.cooldown_minutes) * 60);
        let quiet = cfg.alerts.quiet(now);
        let mut events = Vec::new();
        let mut active = Vec::new();
        for (slot, cond) in self.slots.iter_mut().zip(conditions(c, now, &cfg)) {
            if !self.initialized {
                if let Some(since) = c.store.firing_at_start(cond.kind) {
                    slot.started = Some(since);
                    if c.alerts.is_some() {
                        match c.store.alert_delivery(cond.kind, cond.firing, since).await {
                            Ok((sent, muted)) => {
                                slot.pending.store(muted, Ordering::Relaxed);
                                if let Some(time) = sent {
                                    slot.delivered.store(true, Ordering::Relaxed);
                                    let age =
                                        Duration::from_secs(now.saturating_sub(time).max(0) as u64);
                                    slot.last_notice = Instant::now().checked_sub(age);
                                }
                            }
                            Err(e) => {
                                c.storage_error.store(true, Ordering::Relaxed);
                                log::error!("reading alert delivery history failed: {e}");
                            }
                        }
                    }
                    if cond.kind == "服务错误" {
                        self.warmup = Some(Instant::now());
                    }
                }
            }
            // On restart the error window has no samples from the previous
            // process. Wait for a complete minute before declaring recovery.
            if cond.kind == "服务错误"
                && cond.reading == Reading::Normal
                && self
                    .warmup
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                if slot.started.is_some() {
                    active.push(summary(cond, true));
                }
                continue;
            }
            if let Some(event) = slot.sample(cond, now, cooldown, quiet, &mut notify) {
                events.push(event);
            }
            if slot.started.is_some() {
                active.push(summary(cond, cond.reading == Reading::Unknown));
            }
        }
        *c.active_alerts.write().unwrap_or_else(|e| e.into_inner()) = Some(active);
        self.initialized = true;
        if !events.is_empty() {
            if let Err(e) = c.store.save_alerts(events).await {
                c.storage_error.store(true, Ordering::Relaxed);
                log::error!("saving alert history failed: {e}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::AppState, config::ServerConfig, instances::InstanceRegistry};
    use serde_json::json;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn quiet_hours_are_utc_half_open_and_backward_compatible() {
        let mut t: Thresholds = serde_json::from_value(json!({
            "error_count":5,"cooldown_minutes":30,"cpu_percent":0,"memory_percent":0
        }))
        .unwrap();
        assert_eq!(t, Thresholds::default());
        assert!(!t.quiet(0));
        t.quiet_start = 23 * 60;
        t.quiet_end = 7 * 60;
        assert!(!t.quiet(23 * 3600 - 1));
        assert!(t.quiet(23 * 3600));
        assert!(t.quiet(86_400));
        assert!(t.quiet(7 * 3600 - 1));
        assert!(!t.quiet(7 * 3600));
        t.quiet_end = t.quiet_start;
        assert!(!t.quiet(23 * 3600));
        t.quiet_start = 8 * 60;
        assert!(t.quiet(8 * 3600));
        assert!(!t.quiet(23 * 3600));
        t.quiet_start = 1440;
        assert!(!t.valid());
        t.quiet_start = 0;
        t.quiet_end = 1440;
        assert!(!t.valid());
    }

    #[tokio::test]
    async fn triggers_use_fixed_payloads_and_independent_cooldowns() {
        let dir = std::env::temp_dir().join(format!("admin-alerts-{}", rand::random::<u64>()));
        std::fs::create_dir(&dir).unwrap();
        let mut cfg = ServerConfig::for_test("synthetic-credential");
        cfg.data_dir = dir.clone();
        let registry = Arc::new(InstanceRegistry::for_test(dir.clone(), 1, None));
        let state = AppState::new(registry, cfg, CancellationToken::new());
        let c = Control::open(&state).await.unwrap();
        let mut warnings = Warnings::default();
        let mut messages = Vec::new();
        for _ in 0..5 {
            c.record(None, 503, 0, true);
        }
        for _ in 0..4 {
            c.record(None, 504, 0, false);
        }
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        assert!(messages.is_empty());
        let key = "123456789abcdef0123456789abcdef0";
        c.record(Some(key), 503, 0, false);
        for _ in 0..220 {
            c.record(None, 200, 0, false);
        }
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        assert_eq!(messages.len(), 1);
        *c.system.write().unwrap() = json!({"disk_free":0});
        c.storage_error.store(true, Ordering::Relaxed);
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        assert_eq!(messages.len(), 3);
        let mut settings = (*c.settings()).clone();
        settings.alerts = Thresholds {
            error_count: 0,
            cpu_percent: 70,
            memory_percent: 80,
            cooldown_minutes: 2,
            ..Thresholds::default()
        };
        c.apply(&state, settings).await;
        *c.system.write().unwrap() = json!({"cpu_percent":70,"memory_used":8,"memory_total":10});
        c.storage_error.store(false, Ordering::Relaxed);
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        let visible = active(&c);
        assert_eq!(visible.iter().filter(|m| !m.contains("待确认")).count(), 2);
        assert_eq!(visible.len(), 3);
        assert!(visible
            .iter()
            .any(|m| m.contains("数据分区") && m.contains("待确认")));
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[3], "Novel Core 管理数据库写入已恢复");
        warnings.slots[3].last_notice = Some(Instant::now() - Duration::from_secs(121));
        warnings.evaluate(&c, |m| messages.push(m.message)).await;
        assert_eq!(messages.len(), 7);
        assert!(messages.iter().all(|msg| !msg.contains(key)));
        let history = c.store.alert_history().await.unwrap();
        let rows = history["items"].as_array().unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[2]["state"], "disabled");
        assert_eq!(rows[2]["kind"], "服务错误");
        assert_eq!(rows[3]["state"], "resolved");
        assert_eq!(rows[3]["kind"], "数据库写入");
        assert!(rows[3]["duration_secs"].is_number());
        assert_eq!(rows.iter().filter(|r| r["kind"] == "磁盘空间").count(), 1);
        assert!(!history.to_string().contains(key));

        // Unknown samples never close episodes. After a server restart, a
        // genuine normal reading closes each persistent episode exactly once.
        *c.system.write().unwrap() = json!({"memory_total":0,"memory_used":0});
        warnings
            .evaluate(&c, |_| panic!("missing sample produced notice"))
            .await;
        assert_eq!(c.store.alert_history().await.unwrap(), history);
        assert_eq!(active(&c).len(), 3);
        assert!(active(&c).iter().all(|m| m.contains("待确认")));
        drop(c);
        let c = Control::open(&state).await.unwrap();
        assert_eq!(active(&c).len(), 3);
        let mut restored = Warnings::default();
        let mut settings = (*c.settings()).clone();
        settings.alerts.cpu_percent = 70;
        settings.alerts.memory_percent = 80;
        c.apply(&state, settings).await;
        restored
            .evaluate(&c, |_| panic!("missing sample produced notice"))
            .await;
        assert_eq!(active(&c).len(), 3);
        assert!(active(&c).iter().all(|m| m.contains("待确认")));
        *c.system.write().unwrap() = json!({"cpu_percent":65,"memory_used":1,"memory_total":10});
        let mut recoveries = Vec::new();
        restored.evaluate(&c, |m| recoveries.push(m.message)).await;
        restored.evaluate(&c, |m| recoveries.push(m.message)).await;
        assert_eq!(recoveries.len(), 2);
        assert_eq!(active(&c).len(), 1);
        assert!(recoveries.iter().all(|m| m.contains("已恢复")));
        assert_eq!(
            c.store.alert_history().await.unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            9
        );
        drop(c);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn groups_preserve_state_and_severity() {
        let result = grouped(json!({"items":[
            {"time":20,"kind":"磁盘空间","state":"firing"},
            {"time":20,"kind":"CPU 使用率","state":"firing"},
            {"time":20,"kind":"数据库写入","state":"resolved"},
            {"time":20,"kind":"服务错误","state":"firing"},
            {"time":19,"kind":"数据库写入","state":"firing"}
        ]}));
        assert_eq!(result["groups"].as_array().unwrap().len(), 4);
        assert_eq!(
            result["groups"][0]["kinds"],
            json!(["磁盘空间", "服务错误"])
        );
        assert_eq!(result["items"][1]["severity"], "warning");
        assert_eq!(result["items"][2]["severity"], "critical");
    }

    #[test]
    fn window_expires_at_sixty_seconds() {
        let window = ErrorWindow::default();
        window.add(99);
        window.add(100);
        assert_eq!(window.count(159), 1);
        assert_eq!(window.count(160), 0);
        window.add(160);
        assert_eq!(window.count(160), 1);
    }
}
