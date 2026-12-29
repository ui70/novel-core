use super::{error, operations::result, AdminState, Control};
use crate::{auth::unix_now_secs, store::reports::yesterday};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub(super) async fn preview(State(state): State<Arc<AdminState>>) -> Response {
    result(state.control.store.daily_preview(unix_now_secs()).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    enabled: bool,
    minute: u16,
    expected: i64,
}

pub(super) async fn configure(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<Update>,
) -> Response {
    let c = &state.control;
    if req.enabled && c.alerts.is_none() {
        return error(StatusCode::BAD_REQUEST, "尚未配置 Telegram 通知");
    }
    if req.minute >= 1440 {
        return error(StatusCode::BAD_REQUEST, "发送时间超出范围");
    }
    match c
        .store
        .configure_daily_report(req.enabled, req.minute, req.expected, unix_now_secs())
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::CONFLICT, "日报设置已变化，请重新载入"),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Send {
    day: i64,
}

pub(super) async fn send(State(state): State<Arc<AdminState>>, Json(req): Json<Send>) -> Response {
    let c = state.control.clone();
    // Keep reservation and enqueue together if the browser disconnects.
    match tokio::spawn(async move {
        let Some(alerts) = &c.alerts else {
            return error(StatusCode::BAD_REQUEST, "尚未配置 Telegram 通知");
        };
        let now = unix_now_secs();
        if req.day != yesterday(now) {
            return error(StatusCode::CONFLICT, "报告日期已变化，请刷新预览");
        }
        match alerts.daily_report(&c, now, true).await {
            Ok(true) => StatusCode::NO_CONTENT.into_response(),
            Ok(false) => error(
                StatusCode::TOO_MANY_REQUESTS,
                "手动日报每 60 秒仅可发送一次",
            ),
            Err(e) => error(StatusCode::SERVICE_UNAVAILABLE, &e),
        }
    })
    .await
    {
        Ok(response) => response,
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "日报任务异常"),
    }
}

pub(super) async fn schedule(c: &Control, shutdown: &CancellationToken) {
    let Some(alerts) = &c.alerts else { return };
    let mut interval = tokio::time::interval(Duration::from_secs(60));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            _ = interval.tick() => {}
        }
        let now = unix_now_secs();
        match c.store.daily_report_due(now).await {
            Ok(true) => {
                if let Err(e) = alerts.daily_report(c, now, false).await {
                    log::warn!("queueing daily report failed: {e}");
                }
            }
            Ok(false) => (),
            Err(e) => log::warn!("reading daily report schedule failed: {e}"),
        }
    }
}
