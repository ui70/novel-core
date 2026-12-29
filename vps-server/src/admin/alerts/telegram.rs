use super::{unix_now_secs, Alerts, Control, Notice, Thresholds};
use crate::store::{reports::DailyReport, Store};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

const ATTEMPTS: u8 = 3;
const QUEUE_SIZE: usize = 32;

pub(super) struct Job {
    store: Arc<Store>,
    notices: Vec<Notice>,
    report: Option<DailyReport>,
    manual: bool,
}

struct Telegram {
    url: Zeroizing<String>,
    chat: i64,
    client: reqwest::Client,
}

impl Alerts {
    pub(in crate::admin) fn from_env() -> Result<Option<Self>, String> {
        let get = |k| std::env::var(k).ok().filter(|s| !s.is_empty());
        let token = get("NOVEL_CORE_TELEGRAM_BOT_TOKEN").map(Zeroizing::new);
        let chat = get("NOVEL_CORE_TELEGRAM_CHAT_ID");
        if token.is_none() && chat.is_none() {
            return Ok(None);
        }
        let chat = chat
            .and_then(|v| v.parse::<i64>().ok())
            .filter(|v| *v != 0)
            .ok_or("invalid NOVEL_CORE_TELEGRAM_CHAT_ID")?;
        let token = token.ok_or("missing NOVEL_CORE_TELEGRAM_BOT_TOKEN")?;
        if !token.split_once(':').is_some_and(|(id, secret)| {
            !id.is_empty()
                && id.bytes().all(|v| v.is_ascii_digit())
                && !secret.is_empty()
                && secret
                    .bytes()
                    .all(|v| v.is_ascii_alphanumeric() || v == b'-' || v == b'_')
        }) {
            return Err("invalid NOVEL_CORE_TELEGRAM_BOT_TOKEN".into());
        }
        fqapi_core::upstream::http::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| "failed to initialize Telegram HTTPS client")?;
        Ok(Some(Self::start(Telegram {
            url: Zeroizing::new(format!(
                "https://api.telegram.org/bot{}/sendMessage",
                token.as_str()
            )),
            chat,
            client,
        })))
    }

    fn start(bot: Telegram) -> Self {
        // A single consumer preserves ordering between firing and recovery
        // and bounds both outstanding HTTP calls and the number of retries.
        let (queue, mut jobs) = mpsc::channel(QUEUE_SIZE);
        let (settings, current) = watch::channel(Thresholds::default());
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                bot.deliver(job, &current).await;
            }
        });
        Self {
            queue,
            settings,
            last_test: Default::default(),
        }
    }

    pub(in crate::admin) fn configure(&self, settings: &Thresholds) {
        self.settings.send_replace(settings.clone());
    }

    pub(super) fn enqueue(
        &self,
        c: &Control,
        notices: Vec<Notice>,
        manual: bool,
    ) -> Result<(), Vec<Notice>> {
        self.queue
            .try_send(Job {
                store: c.store.clone(),
                notices,
                report: None,
                manual,
            })
            .map_err(|err| err.into_inner().notices)
    }

    pub(in crate::admin) async fn daily_report(
        &self,
        c: &Control,
        now: i64,
        manual: bool,
    ) -> Result<bool, String> {
        // A full queue must not consume a daily slot or the manual cooldown.
        let permit = self
            .queue
            .try_reserve()
            .map_err(|_| "Telegram 通知队列繁忙")?;
        let Some(report) = c.store.claim_daily_report(now, manual).await? else {
            return Ok(false);
        };
        permit.send(Job {
            store: c.store.clone(),
            notices: Vec::new(),
            report: Some(report),
            manual: true, // Delivery time is independent of alert quiet hours.
        });
        Ok(true)
    }

    pub(super) async fn notify(&self, c: &Control, notices: Vec<Notice>) {
        // One sample has a single quiet-hours setting. Batch equal severity
        // and direction, preserving each rule's own retry and cooldown state.
        let mut batches: Vec<Vec<Notice>> = Vec::new();
        for notice in notices {
            if notice.muted {
                if notice.ready() {
                    notice.mute(&c.store, 0).await;
                }
            } else if let Some(batch) = batches.iter_mut().find(|b| {
                super::severity(b[0].kind) == super::severity(notice.kind)
                    && b[0].pending.is_some() == notice.pending.is_some()
            }) {
                batch.push(notice);
            } else {
                batches.push(vec![notice]);
            }
        }
        for batch in batches {
            if let Err(rejected) = self.enqueue(c, batch, false) {
                for notice in rejected {
                    if notice.ready() {
                        notice.record(&c.store, "failed", 0, "发送队列繁忙").await;
                    }
                }
            }
        }
    }
}

impl Job {
    async fn record(&self, status: &'static str, attempt: u8, detail: &'static str) {
        if let Some(report) = &self.report {
            let kind = if let Some(day) = report.automatic_day {
                if let Err(e) = self.store.record_report_status(day, status).await {
                    log::error!("saving automatic report status failed: {e}");
                }
                "定时日报"
            } else {
                "手动日报"
            };
            if let Err(e) = self
                .store
                .record_delivery(kind, "Novel Core 每日运行报告", status, attempt, detail)
                .await
            {
                log::error!("saving Telegram report history failed: {e}");
            }
            return;
        }
        for notice in &self.notices {
            notice.record(&self.store, status, attempt, detail).await;
        }
    }
    fn text(&self) -> String {
        if let Some(report) = &self.report {
            return report.text.clone();
        }
        if self.manual {
            return self.notices[0].message.to_owned();
        }
        let items = self
            .notices
            .iter()
            .map(|n| n.message.trim_start_matches("Novel Core "))
            .collect::<Vec<_>>();
        let state = if self.notices[0].pending.is_some() {
            "告警"
        } else {
            "恢复"
        };
        format!(
            "Novel Core 【{}·{state}】\n{}",
            super::label(self.notices[0].kind),
            items.join("\n")
        )
    }
}

impl Notice {
    fn ready(&self) -> bool {
        self.pending.is_some() || self.delivered.load(Ordering::Relaxed)
    }

    async fn mute(&self, store: &Store, attempts: u8) {
        if let Some(pending) = &self.pending {
            pending.store(true, Ordering::Relaxed);
        }
        self.record(store, "muted", attempts, "处于 UTC 静默时段")
            .await;
    }

    async fn record(&self, store: &Store, status: &'static str, attempt: u8, detail: &'static str) {
        if let Err(e) = store
            .record_delivery(self.kind, self.message, status, attempt, detail)
            .await
        {
            log::error!("saving Telegram delivery history failed: {e}");
        }
    }
}

enum Outcome {
    Sent,
    Retry(&'static str, u64),
    Failed(&'static str),
}

impl Telegram {
    async fn deliver(&self, mut job: Job, current: &watch::Receiver<Thresholds>) {
        // FIFO gives an earlier alert all its attempts before deciding
        // which recoveries in this batch the recipient should see.
        if !job.manual {
            job.notices.retain(Notice::ready);
            if job.notices.is_empty() {
                return;
            }
        }
        let text = job.text();
        for attempt in 1..=ATTEMPTS {
            let quiet = !job.manual && current.borrow().quiet(unix_now_secs());
            if quiet {
                for notice in &job.notices {
                    notice.mute(&job.store, attempt - 1).await;
                }
                return;
            }
            match self.send(&text).await {
                Outcome::Sent => {
                    for notice in &job.notices {
                        if notice.pending.is_some() {
                            notice.delivered.store(true, Ordering::Relaxed);
                        }
                    }
                    job.record("sent", attempt, "Telegram 已接收").await;
                    return;
                }
                Outcome::Retry(reason, after) if attempt < ATTEMPTS && after <= 30 => {
                    job.record("retrying", attempt, reason).await;
                    let delay = after.max(1 << (attempt - 1));
                    tokio::time::sleep(Duration::from_secs(delay)).await;
                }
                Outcome::Retry(reason, _) | Outcome::Failed(reason) => {
                    job.record("failed", attempt, reason).await;
                    log::warn!("Telegram notification failed: {reason}");
                    return;
                }
            }
        }
    }

    // The request URL contains the bot token and replies include chat details.
    // Only return fixed, non-sensitive error categories.
    async fn send(&self, text: &str) -> Outcome {
        let response = self
            .client
            .post(self.url.as_str())
            .json(&json!({"chat_id":self.chat,"text":text}))
            .send()
            .await;
        let mut response = match response {
            Ok(resp) => resp,
            Err(e) if e.is_timeout() => return Outcome::Retry("请求超时", 0),
            Err(_) => return Outcome::Retry("网络连接失败", 0),
        };
        let status = response.status();
        if status.is_server_error() || status.as_u16() == 408 {
            return Outcome::Retry("Telegram 暂时不可用", 0);
        }
        let mut bytes = Zeroizing::new(Vec::new());
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if bytes.len() + chunk.len() <= 64 * 1024 => {
                    bytes.extend_from_slice(&chunk);
                }
                Ok(Some(_)) => return Outcome::Failed("Telegram 响应过大"),
                Ok(None) => break,
                Err(_) => return Outcome::Retry("读取响应失败", 0),
            }
        }
        let reply = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
        if status.as_u16() == 429 || reply["error_code"] == 429 {
            let after = reply["parameters"]["retry_after"].as_u64().unwrap_or(0);
            return Outcome::Retry("Telegram 请求频率受限", after);
        }
        if status.is_success() && reply["ok"] == true {
            Outcome::Sent
        } else {
            Outcome::Failed("Telegram 未确认发送，请检查通知配置")
        }
    }
}
