use super::*;
use crate::admin::alerts::{test_notification, Warnings};
use crate::{app::AppState, config::ServerConfig, instances::InstanceRegistry};
use axum::{http::StatusCode, routing::post, Json, Router};
use serde_json::Value;
use std::sync::atomic::AtomicUsize;
use tokio_util::sync::CancellationToken;

const CHAT: i64 = -777888999;
const SECRET: &str = "synthetic-bot-secret";

struct Mock {
    url: String,
    calls: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Mock {
    async fn start(sequence: &'static [u16]) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/bot123:{SECRET}/sendMessage",
            listener.local_addr().unwrap()
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let app = Router::new().fallback(post(move |Json(body): Json<Value>| {
            let index = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!(body["chat_id"], CHAT);
                assert!(body["text"].as_str().unwrap().starts_with("Novel Core "));
                let status = StatusCode::from_u16(sequence[index]).unwrap();
                (
                    status,
                    Json(json!({
                        "ok":status.is_success(),
                        "description":SECRET,
                        "result":{"chat":{"id":CHAT}}
                    })),
                )
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, calls, task }
    }

    async fn open(&self, state: &AppState) -> Arc<Control> {
        fqapi_core::upstream::http::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let mut c = Control::open(state).await.unwrap();
        Arc::get_mut(&mut c).unwrap().alerts = Some(Alerts::start(Telegram {
            url: Zeroizing::new(self.url.clone()),
            chat: CHAT,
            client,
        }));
        c
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn app() -> AppState {
    let dir = std::env::temp_dir().join(format!("delivery-{}", rand::random::<u64>()));
    std::fs::create_dir(&dir).unwrap();
    let mut cfg = ServerConfig::for_test("synthetic-credential");
    cfg.data_dir = dir.clone();
    let registry = Arc::new(InstanceRegistry::for_test(dir, 1, None));
    AppState::new(registry, cfg, CancellationToken::new())
}

async fn mute_now(c: &Control, state: &AppState) {
    let minute = (unix_now_secs().rem_euclid(86_400) / 60) as u16;
    let mut settings = (*c.settings()).clone();
    settings.alerts.quiet_start = (minute + 1435) % 1440;
    settings.alerts.quiet_end = (minute + 5) % 1440;
    c.apply(state, settings).await;
}

async fn history(c: &Control, count: usize) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let value = c.store.delivery_history().await.unwrap();
            if value["items"].as_array().unwrap().len() >= count {
                assert!(!value.to_string().contains(SECRET));
                assert!(!value.to_string().contains(&CHAT.to_string()));
                return value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn daily_report_retries_while_muted_and_manual_cooldown_is_independent() {
    let mock = Mock::start(&[503, 200, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    mute_now(&c, &state).await;
    let now = unix_now_secs();
    let bot = c.alerts.as_ref().unwrap();
    assert!(c
        .store
        .configure_daily_report(true, 0, 1, now - 86400)
        .await
        .unwrap());
    assert!(bot.daily_report(&c, now, false).await.unwrap());
    assert!(!bot.daily_report(&c, now, false).await.unwrap());
    assert!(bot.daily_report(&c, now, true).await.unwrap());
    assert!(!bot.daily_report(&c, now + 59, true).await.unwrap());
    let value = history(&c, 3).await;
    let rows = &value["items"];
    assert_eq!(rows[2]["status"], "retrying");
    assert_eq!(rows[1]["status"], "sent");
    assert_eq!(rows[1]["kind"], "定时日报");
    assert_eq!(rows[0]["kind"], "手动日报");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 3);
    drop(c);
    let c = mock.open(&state).await;
    assert_eq!(
        c.store.daily_preview(now).await.unwrap()["schedule"]["last_status"],
        "sent"
    );
    assert!(!c.store.daily_report_due(now).await.unwrap());
    let bot = c.alerts.as_ref().unwrap();
    assert!(!bot.daily_report(&c, now + 1, true).await.unwrap());
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn manual_bypasses_mute_retries_and_persists() {
    let mock = Mock::start(&[503, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    mute_now(&c, &state).await;
    test_notification(&c).await.unwrap();
    assert!(test_notification(&c).await.unwrap_err().contains("60"));
    let value = history(&c, 2).await;
    let rows = &value["items"];
    assert_eq!(rows[1]["status"], "retrying");
    assert_eq!(rows[1]["attempt"], 1);
    assert_eq!(rows[0]["status"], "sent");
    assert_eq!(rows[0]["attempt"], 2);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    drop(c);
    let c = mock.open(&state).await;
    assert_eq!(c.store.delivery_history().await.unwrap(), value);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn retries_stop_at_three_and_permanent_errors_fail_immediately() {
    let mock = Mock::start(&[502, 503, 504, 403]).await;
    let state = app();
    let c = mock.open(&state).await;
    test_notification(&c).await.unwrap();
    *c.system.write().unwrap() = json!({"disk_free":0});
    Warnings::default().check(&c).await;
    let value = history(&c, 4).await;
    let rows = &value["items"];
    assert_eq!(rows[3]["status"], "retrying");
    assert_eq!(rows[2]["status"], "retrying");
    assert_eq!(rows[1]["status"], "failed");
    assert_eq!(rows[1]["attempt"], 3);
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[0]["attempt"], 1);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 4);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn retry_observes_quiet_hours_changed_while_waiting() {
    let mock = Mock::start(&[503, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    let initial = c.settings();
    *c.system.write().unwrap() = json!({"disk_free":0});
    let mut warnings = Warnings::default();
    warnings.check(&c).await;
    assert_eq!(history(&c, 1).await["items"][0]["status"], "retrying");
    mute_now(&c, &state).await;
    assert_eq!(history(&c, 2).await["items"][0]["status"], "muted");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    c.apply(&state, (*initial).clone()).await;
    warnings.check(&c).await;
    assert_eq!(history(&c, 3).await["items"][0]["status"], "sent");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn muted_firing_survives_restart_without_consuming_cooldown() {
    let mock = Mock::start(&[200, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    mute_now(&c, &state).await;
    *c.system.write().unwrap() = json!({"disk_free":0});
    let mut warnings = Warnings::default();
    warnings.check(&c).await;
    warnings.check(&c).await;
    let value = history(&c, 1).await;
    assert_eq!(value["items"].as_array().unwrap().len(), 1);
    assert_eq!(value["items"][0]["status"], "muted");
    assert_eq!(value["items"][0]["attempt"], 0);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        c.store.alert_history().await.unwrap()["items"][0]["state"],
        "firing"
    );
    drop(c);

    // The settings override above was runtime-only. Reopening outside quiet
    // hours should deliver the pending notification without another firing.
    let c = mock.open(&state).await;
    *c.system.write().unwrap() = json!({"disk_free":0});
    let mut warnings = Warnings::default();
    warnings.check(&c).await;
    warnings.check(&c).await;
    assert_eq!(history(&c, 2).await["items"][0]["status"], "sent");
    *c.system.write().unwrap() = json!({"disk_free":10_000_000_000u64});
    warnings.check(&c).await;
    let value = history(&c, 3).await;
    assert!(value["items"][0]["message"]
        .as_str()
        .unwrap()
        .contains("已恢复"));
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    let local = c.store.alert_history().await.unwrap();
    assert_eq!(local["items"].as_array().unwrap().len(), 2);
    assert_eq!(local["items"][0]["state"], "resolved");
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn enabling_telegram_sends_open_incident_once_and_remembers_success() {
    let mock = Mock::start(&[200, 200]).await;
    let state = app();
    let mut c = Control::open(&state).await.unwrap();
    Arc::get_mut(&mut c).unwrap().alerts = None;
    *c.system.write().unwrap() = json!({"disk_free":0});
    Warnings::default().check(&c).await;
    assert_eq!(
        c.store.alert_history().await.unwrap()["items"][0]["state"],
        "firing"
    );
    assert!(c.store.delivery_history().await.unwrap()["items"]
        .as_array()
        .unwrap()
        .is_empty());
    drop(c);

    let c = mock.open(&state).await;
    *c.system.write().unwrap() = json!({"disk_free":0});
    Warnings::default().check(&c).await;
    let records = history(&c, 1).await;
    assert_eq!(records["items"][0]["status"], "sent");
    assert!(records["items"][0]["message"]
        .as_str()
        .unwrap()
        .contains("低于设定值"));
    drop(c);

    let c = mock.open(&state).await;
    let mut warnings = Warnings::default();
    *c.system.write().unwrap() = json!({"disk_free":0});
    warnings.check(&c).await;
    *c.system.write().unwrap() = json!({"disk_free":10_000_000_000u64});
    warnings.check(&c).await;
    let records = history(&c, 2).await;
    assert!(records["items"][0]["message"]
        .as_str()
        .unwrap()
        .contains("已恢复"));
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn failed_alert_is_retried_after_restart_and_never_sends_a_lone_recovery() {
    let mock = Mock::start(&[403, 403, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    *c.system.write().unwrap() = json!({"disk_free":0});
    Warnings::default().check(&c).await;
    assert_eq!(history(&c, 1).await["items"][0]["status"], "failed");
    drop(c);

    let c = mock.open(&state).await;
    let mut warnings = Warnings::default();
    *c.system.write().unwrap() = json!({"disk_free":0});
    warnings.check(&c).await;
    *c.system.write().unwrap() = json!({"disk_free":10_000_000_000u64});
    warnings.check(&c).await;
    // The test notice is a FIFO barrier. The previous attempts must both
    // have finished before we check that no recovery was sent.
    test_notification(&c).await.unwrap();
    let records = history(&c, 3).await;
    assert_eq!(records["items"][0]["kind"], "测试通知");
    assert_eq!(records["items"][1]["status"], "failed");
    assert!(records["items"][1]["message"]
        .as_str()
        .unwrap()
        .contains("低于设定值"));
    assert_eq!(
        c.store.alert_history().await.unwrap()["items"][0]["state"],
        "resolved"
    );
    assert_eq!(mock.calls.load(Ordering::SeqCst), 3);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn recovery_waits_for_the_outcome_of_a_queued_firing() {
    let mock = Mock::start(&[503, 200, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    let mut warnings = Warnings::default();
    *c.system.write().unwrap() = json!({"disk_free":0});
    warnings.check(&c).await;
    *c.system.write().unwrap() = json!({"disk_free":10_000_000_000u64});
    warnings.check(&c).await;
    let records = history(&c, 3).await;
    assert_eq!(records["items"][2]["status"], "retrying");
    assert_eq!(records["items"][1]["status"], "sent");
    assert_eq!(records["items"][0]["status"], "sent");
    assert!(records["items"][0]["message"]
        .as_str()
        .unwrap()
        .contains("已恢复"));
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}

#[tokio::test]
async fn simultaneous_faults_share_transport_but_preserve_per_rule_history() {
    let mock = Mock::start(&[200, 200]).await;
    let state = app();
    let c = mock.open(&state).await;
    *c.system.write().unwrap() = json!({"disk_free":0});
    c.storage_error.store(true, Ordering::Relaxed);
    let mut warnings = Warnings::default();
    warnings.check(&c).await;
    let records = history(&c, 2).await;
    assert_ne!(records["items"][0]["kind"], records["items"][1]["kind"]);
    assert_eq!(mock.calls.load(Ordering::SeqCst), 1);
    *c.system.write().unwrap() = json!({"disk_free":10_000_000_000u64});
    c.storage_error.store(false, Ordering::Relaxed);
    warnings.check(&c).await;
    let records = history(&c, 4).await;
    assert_eq!(records["items"][0]["status"], "sent");
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    drop(c);
    std::fs::remove_dir_all(&state.config.data_dir).unwrap();
}
