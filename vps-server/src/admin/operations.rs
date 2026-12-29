use super::{control::Settings, error, AdminState};
use crate::auth::is_valid_instance_id;
use crate::store::Policy;
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

pub(super) fn result(value: Result<Value, String>) -> Response {
    match value {
        Ok(json) => Json(json).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, &message),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Filter {
    q: String,
    banned: bool,
    unloaded: bool,
    page: usize,
}

pub(super) async fn instances(
    State(state): State<Arc<AdminState>>,
    Query(f): Query<Filter>,
) -> Response {
    if f.q.chars().count() > 128 || f.page > 1_000_000 {
        return error(StatusCode::BAD_REQUEST, "搜索条件超出范围");
    }
    let store = &state.control.store;
    result(if f.unloaded {
        store
            .instances_excluding(
                f.q.trim(),
                f.banned,
                f.page.max(1),
                state.app.instances.loaded_keys(),
            )
            .await
    } else {
        store.instances(f.q.trim(), f.banned, f.page.max(1)).await
    })
}

#[derive(Deserialize)]
pub(super) struct History {
    pub key: Option<String>,
    pub days: u32,
}

pub(super) async fn history(
    State(state): State<Arc<AdminState>>,
    Query(f): Query<History>,
) -> Response {
    if !matches!(f.days, 1 | 7 | 30) || f.key.as_deref().is_some_and(|k| !is_valid_instance_id(k)) {
        return error(StatusCode::BAD_REQUEST, "历史统计参数无效");
    }
    result(state.control.store.history(f.key.as_deref(), f.days).await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyUpdate {
    expected: Policy,
    policy: Policy,
}

pub(super) async fn policy(
    State(state): State<Arc<AdminState>>,
    Json(PolicyUpdate { expected, policy }): Json<PolicyUpdate>,
) -> Response {
    if !matches!(
        (policy.rps, policy.burst),
        (None, None) | (Some(1..=1_000_000), Some(1..=1_000_000))
    ) {
        return error(StatusCode::BAD_REQUEST, "请同时设置有效的限流和突发上限");
    }
    let _guard = state.control.updates.lock().await;
    match state
        .control
        .store
        .write_policy(policy, Some(expected))
        .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(
            StatusCode::CONFLICT,
            "实例策略已变化，请载入最新策略后重新编辑",
        ),
        Err(e) => error(StatusCode::BAD_REQUEST, &e),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SettingsUpdate {
    expected: i64,
    settings: Settings,
}

pub(super) async fn settings(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<SettingsUpdate>,
) -> Response {
    let next = req.settings;
    let reset = next == Settings::from(state.app.config.as_ref());
    if !reset && !next.valid() {
        return error(StatusCode::BAD_REQUEST, "运行配置超出允许范围");
    }
    // Do not leave SQLite and live policy out of sync on a client disconnect.
    let update = tokio::spawn(async move {
        let c = &state.control;
        let _guard = c.updates.lock().await;
        let Some(version) = c
            .store
            .write_version(json!(&next), !reset, None, Some(req.expected))
            .await?
        else {
            return Ok(false);
        };
        c.apply_version(&state.app, next, version).await;
        c.observe(&state.app, false).await;
        Ok::<bool, String>(true)
    });
    match update.await {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => error(StatusCode::CONFLICT, "配置已变化，请载入最新配置后重新编辑"),
        Ok(Err(e)) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        Err(e) => {
            log::error!("settings worker: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "应用设置失败")
        }
    }
}

pub(super) async fn logs(State(state): State<Arc<AdminState>>) -> Response {
    let c = &state.control;
    let audit = match c.store.audits().await {
        Ok(v) => v,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let requests = c.analytics.recent();
    Json(json!({"requests":requests,"audit":audit})).into_response()
}

pub(super) async fn traffic(
    State(state): State<Arc<AdminState>>,
    Query(f): Query<History>,
) -> Response {
    if !matches!(f.days, 1 | 7 | 30) || f.key.as_deref().is_some_and(|k| !is_valid_instance_id(k)) {
        return error(StatusCode::BAD_REQUEST, "流量统计参数无效");
    }
    result(state.control.store.traffic(f.days, f.key.as_deref()).await)
}

pub(super) async fn alerts(State(state): State<Arc<AdminState>>) -> Response {
    result(
        state
            .control
            .store
            .alert_history()
            .await
            .map(super::alerts::grouped),
    )
}

pub(super) async fn restarts(State(state): State<Arc<AdminState>>) -> Response {
    result(state.control.store.restarts().await)
}

pub(super) async fn deliveries(State(state): State<Arc<AdminState>>) -> Response {
    result(state.control.store.delivery_history().await)
}

pub(super) async fn test_alert(State(state): State<Arc<AdminState>>) -> Response {
    match super::alerts::test_notification(&state.control).await {
        Ok(()) => {
            state
                .control
                .audit("测试通知", "已提交 Telegram 测试通知")
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) if state.control.alerts.is_none() => error(StatusCode::CONFLICT, &e),
        Err(e) => error(StatusCode::TOO_MANY_REQUESTS, &e),
    }
}

pub(super) async fn versions(State(state): State<Arc<AdminState>>) -> Response {
    result(state.control.store.versions().await)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Rollback {
    id: i64,
    expected: i64,
}

pub(super) async fn rollback(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<Rollback>,
) -> Response {
    if req.id < 1 || req.id >= req.expected {
        return error(StatusCode::BAD_REQUEST, "请选择较早的配置版本");
    }
    let job = tokio::spawn(async move {
        let c = &state.control;
        let _guard = c.updates.lock().await;
        let (raw, enabled) = match c.store.version(req.id).await {
            Ok(Some(v)) => v,
            Ok(None) => return error(StatusCode::CONFLICT, "版本已不存在，请刷新历史记录"),
            Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        };
        let next = if enabled {
            match serde_json::from_value::<Settings>(raw) {
                Ok(settings) if settings.valid() => settings,
                _ => return error(StatusCode::CONFLICT, "历史配置已不兼容，未执行回滚"),
            }
        } else {
            Settings::from(state.app.config.as_ref())
        };
        match c
            .store
            .write_version(json!(&next), enabled, Some(req.id), Some(req.expected))
            .await
        {
            Ok(Some(version)) => {
                c.apply_version(&state.app, next, version).await;
                c.observe(&state.app, false).await;
                StatusCode::NO_CONTENT.into_response()
            }
            Ok(None) => error(StatusCode::CONFLICT, "配置已变化，请刷新后重新比较"),
            Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
        }
    });
    job.await.unwrap_or_else(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "回滚任务中断，请刷新服务设置",
        )
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Confirm {
    key: Option<String>,
    token: String,
}

pub(super) async fn preview(
    State(state): State<Arc<AdminState>>,
    Json(scope): Json<Scope>,
) -> Response {
    match state
        .control
        .cache
        .preview(&state.app.config.data_dir, scope.key.as_deref())
        .await
    {
        Ok(value) => Json(value).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, &message),
    }
}

pub(super) async fn clean(
    State(state): State<Arc<AdminState>>,
    Json(scope): Json<Confirm>,
) -> Response {
    if scope
        .key
        .as_deref()
        .is_some_and(|k| !is_valid_instance_id(k))
    {
        return error(StatusCode::BAD_REQUEST, "实例标识无效");
    }
    let job = tokio::spawn(async move {
        let c = &state.control;
        let key = scope.key.as_deref();
        let target = key.unwrap_or("全部实例");
        c.store.audit("清理请求", target).await?;
        let result = c
            .cache
            .clean(&state.app.config.data_dir, key, &scope.token)
            .await;
        match &result {
            Ok(v) => {
                c.audit(
                    "手动清理",
                    &format!("{target} · {} 个文件，{} 字节", v["files"], v["bytes"]),
                )
                .await
            }
            Err(_) => c.audit("清理未完成", target).await,
        }
        result
    });
    match job.await {
        Ok(Ok(v)) => Json(v).into_response(),
        Ok(Err(e)) => error(StatusCode::CONFLICT, &e),
        Err(e) => {
            log::error!("cache worker: {e}");
            error(StatusCode::INTERNAL_SERVER_ERROR, "缓存任务异常")
        }
    }
}
