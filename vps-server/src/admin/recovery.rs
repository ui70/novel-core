//! A preview authorizes one exact snapshot for one administrator session.
//! File identity is checked separately by the backup worker under its job lock.
use super::{auth, error, AdminState};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(300);

struct Preview {
    name: String,
    token: String,
    fingerprint: String,
    created: Instant,
}

#[derive(Default)]
pub(super) struct Previews(Mutex<HashMap<String, Preview>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    name: String,
}

#[derive(Deserialize)]
pub(super) struct Confirm {
    name: String,
    token: String,
    #[serde(flatten)]
    credentials: auth::Credentials,
}

fn expired() -> Response {
    error(StatusCode::CONFLICT, "预检已失效，请重新检查快照")
}

pub(super) async fn preview(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(snapshot): Json<Snapshot>,
) -> Response {
    let Some(session) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    };
    let mut report = match state
        .control
        .backups
        .preview_restore(&state.app, snapshot.name.clone())
        .await
    {
        Ok(report) => report,
        Err(e) => return error(StatusCode::CONFLICT, &e),
    };
    let Some(fingerprint) = report["token"].as_str().map(str::to_owned) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "无法取得快照校验信息");
    };
    let token = hex::encode(rand::random::<[u8; 32]>());
    report["token"] = json!(&token);
    let mut previews = state.recovery.0.lock().unwrap_or_else(|e| e.into_inner());
    previews.retain(|id, p| p.created.elapsed() < TTL && state.auth.is_active(id));
    if !state.auth.is_active(&session) {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    }
    previews.insert(
        session,
        Preview {
            name: snapshot.name,
            token,
            fingerprint,
            created: Instant::now(),
        },
    );
    Json(report).into_response()
}

pub(super) async fn restore(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(req): Json<Confirm>,
) -> Response {
    let Some(session) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    };
    let matches =
        |p: &Preview| p.created.elapsed() < TTL && p.name == req.name && p.token == req.token;
    if !state
        .recovery
        .0
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .is_some_and(matches)
    {
        return expired();
    }
    let check = auth::verify_restore(state.clone(), headers, req.credentials).await;
    if !check.status().is_success() {
        return check;
    }
    let ticket = {
        let mut pending = state.recovery.0.lock().unwrap_or_else(|e| e.into_inner());
        if !pending.get(&session).is_some_and(matches) || !state.auth.is_active(&session) {
            return expired();
        }
        pending.remove(&session).expect("validated preview")
    };
    let job = tokio::spawn(async move {
        let c = &state.control;
        let result = c
            .backups
            .restore(&state.app, ticket.name, ticket.fingerprint)
            .await;
        if result.is_err() {
            c.audit("备份恢复", "未能完成恢复，请检查备份记录和服务日志")
                .await;
        }
        result
    });
    match job.await {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(e)) => error(StatusCode::CONFLICT, &e),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "恢复任务中断，请检查管理数据库和备份记录",
        ),
    }
}
