//! Periodic work never runs in a dashboard request or in the host sampler.
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{error, AdminState, Control};
use crate::{app::AppState, auth::unix_now_secs};

const DAY: i64 = 86_400;
pub(super) const BUSY: &str = "已有维护任务正在执行，请稍后重试";

#[derive(Default)]
pub(super) struct Jobs {
    permit: tokio::sync::Mutex<()>,
    verification: Mutex<Option<bool>>,
}

impl Jobs {
    pub(super) fn verification_failed(&self) -> Option<bool> {
        *self.verification.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Control {
    pub(super) async fn track_job(
        &self,
        kind: &'static str,
        manual: bool,
        work: impl Future<Output = Result<String, String>>,
    ) -> Result<String, String> {
        let _permit = self.jobs.permit.try_lock().map_err(|_| BUSY)?;
        let started = unix_now_secs();
        let id = self.store.begin_job(kind, manual, started).await;
        // Automatic eviction can be the only way to make SQLite writable
        // again. In that case retry the history write after freeing space.
        if let Err(e) = &id {
            if manual || kind != "cache" {
                return Err(e.clone());
            }
            log::warn!("recording cache maintenance deferred: {e}");
        }
        let result = work.await;
        let id = match id {
            Ok(id) => id,
            Err(_) => self.store.begin_job(kind, manual, started).await?,
        };
        if let Err(e) = self.store.finish_job(id, &result).await {
            log::error!("maintenance result persistence failed ({kind}): {e}");
            return Err("维护结果未写入，请检查任务状态和存储空间后再操作".into());
        }
        result
    }
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Cache,
    Verify,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    kind: Kind,
}

async fn execute(app: &AppState, kind: Kind, manual: bool) -> Result<(), String> {
    let control = app.control.as_ref().ok_or("管理服务未启用")?;
    let (key, action) = match (kind, manual) {
        (Kind::Cache, true) => ("cache", "手动缓存维护"),
        (Kind::Cache, false) => ("cache", "自动清理"),
        (Kind::Verify, true) => ("verify", "手动备份校验"),
        (Kind::Verify, false) => ("verify", "自动备份校验"),
    };
    let mut changed = false;
    let result = control
        .track_job(key, manual, async {
            match kind {
                Kind::Cache => {
                    let data = control.cache.maintain(&app.config.data_dir).await?;
                    changed = data["files"].as_u64().unwrap_or_default() > 0;
                    Ok(format!(
                        "清理 {} 个文件，{} 字节，其中低空间清理 {} 个，跳过 {} 个",
                        data["files"], data["bytes"], data["pressure_files"], data["skipped"]
                    ))
                }
                Kind::Verify => {
                    let result = control.backups.verify(app).await;
                    if !matches!(&result, Err(e) if e == BUSY) {
                        *control
                            .jobs
                            .verification
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = Some(result.is_err());
                    }
                    result
                }
            }
        })
        .await;
    if manual || changed || matches!(kind, Kind::Verify) {
        match &result {
            Ok(detail) => control.audit(action, detail).await,
            Err(e) => control.audit(action, &format!("失败 · {e}")).await,
        }
    }
    result.map(|_| ())
}

pub(super) async fn schedule(app: &AppState, shutdown: &CancellationToken) {
    let Some(control) = &app.control else { return };
    let mut ticks = tokio::time::interval(Duration::from_secs(60));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut verified_day = None;
    let mut retry_at = 0;
    loop {
        tokio::select! {biased; _=shutdown.cancelled()=>break, _=ticks.tick()=>{} }
        if let Err(e) = execute(app, Kind::Cache, false).await {
            log::warn!("automatic cache cleanup failed: {e}");
        }
        if shutdown.is_cancelled() {
            break;
        }
        let backup = control.backups.run(app, false).await;
        if let Err(e) = &backup {
            log::warn!("automatic backup failed: {e}");
        }
        let now = unix_now_secs();
        let day = now / DAY;
        if !shutdown.is_cancelled() && verified_day != Some(day) && now >= retry_at {
            match execute(app, Kind::Verify, false).await {
                Ok(()) if backup.is_ok() => verified_day = Some(day),
                Ok(()) => retry_at = now + 3600,
                Err(e) => {
                    log::warn!("automatic snapshot verification failed: {e}");
                    // Don't copy a damaged snapshot every minute.
                    retry_at = now + if e == BUSY { 60 } else { 3600 };
                }
            }
        }
    }
}

pub(super) async fn history(State(state): State<Arc<AdminState>>) -> Response {
    match state.control.store.jobs().await {
        Ok(data) => Json(data).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub(super) async fn run(State(state): State<Arc<AdminState>>, Json(body): Json<Run>) -> Response {
    // Complete the work and its durable history even if the client disconnects.
    match tokio::spawn(async move { execute(&state.app, body.kind, true).await }).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => error(StatusCode::CONFLICT, &e),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "维护任务未完成"),
    }
}

// Independent from the local scheduler: a slow object store cannot block
// cache recovery or local verification. A missing daily snapshot is retried.
pub(super) async fn offsite(app: &AppState, shutdown: &CancellationToken) {
    let Some(c) = &app.control else { return };
    let mut completed = None;
    let mut retry = 0;
    loop {
        tokio::select! {
            biased;
            _=shutdown.cancelled()=>break,
            _=tokio::time::sleep(Duration::from_secs(60))=>{}
        }
        let now = unix_now_secs();
        let day = now / DAY;
        if completed == Some(day) || now < retry {
            continue;
        }
        let result = tokio::select! {
            biased;
            _=shutdown.cancelled()=>break,
            r=c.backups.automatic(app)=>r,
        };
        match result {
            Ok(true) => completed = Some(day),
            Ok(false) => {}
            Err(e) => {
                log::warn!("automatic offsite backup deferred: {e}");
                retry = now + 900;
            }
        }
    }
}
