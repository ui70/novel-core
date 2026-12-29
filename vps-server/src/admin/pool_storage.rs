//! On-demand inventory and one-file idle cleanup. No pool is opened or loaded here.
use super::{
    auth, error,
    pool_files::{self, FileRow, Stamp},
    AdminState,
};
use crate::{
    auth::{is_valid_instance_id, unix_now_secs},
    store::pool_storage::InstanceInfo,
};
use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(test)]
mod tests;

const TTL: Duration = Duration::from_secs(120);
const PAGE: usize = 30;
const DAY: i64 = 86400;
const EXPIRED: &str = "预览失效或实例已变化，请重新预览";
const BUSY: &str = "实例正在使用或加载，请稍后重新预览";
const READ_ERROR: &str = "无法查询实例活动记录";

#[derive(Default)]
pub(super) struct Storage {
    scan: Arc<tokio::sync::Mutex<()>>,
    previews: Mutex<HashMap<String, Ticket>>,
}

struct Ticket {
    key: String,
    days: i64,
    token: String,
    created: Instant,
    stamp: Stamp,
    info: InstanceInfo,
}

impl Ticket {
    fn matches(&self, key: &str, token: &str) -> bool {
        self.created.elapsed() < TTL && self.key == key && self.token == token
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Options {
    days: Option<i64>,
    filter: Option<String>,
    sort: Option<String>,
    q: String,
    page: Option<usize>,
}

#[derive(Serialize)]
struct Row {
    key: String,
    note: String,
    loaded: bool,
    protected: bool,
    orphan: bool,
    status: &'static str,
    bytes: u64,
    modified: i64,
    last_seen: i64,
    idle_days: Option<i64>,
    eligible: bool,
    reason: &'static str,
}

impl Row {
    fn new(file: &FileRow, info: &InstanceInfo, live: Option<i64>, now: i64, days: i64) -> Self {
        let last_seen = live.unwrap_or_default().max(info.last_seen);
        let idle_days = (last_seen > 0 && now >= last_seen).then(|| (now - last_seen) / DAY);
        let loaded = live.is_some();
        let orphan = !info.known && !loaded;
        let reason = if file.status == "missing" {
            "没有设备池文件"
        } else if file.stamp.is_none() {
            "设备池文件异常"
        } else if info.protected {
            "已保护"
        } else if loaded {
            "实例已加载"
        } else if orphan {
            "孤立目录，缺少实例记录"
        } else if idle_days.is_none() {
            "最近访问时间未知或异常"
        } else if idle_days < Some(days) {
            "闲置时间不足"
        } else if file.modified > now - days * DAY {
            "文件近期有修改"
        } else {
            ""
        };
        Self {
            key: file.key.clone(),
            note: info.note.clone(),
            loaded,
            protected: info.protected,
            orphan,
            status: file.status,
            bytes: file.bytes,
            modified: file.modified,
            last_seen,
            idle_days,
            eligible: reason.is_empty(),
            reason,
        }
    }

    fn idle(&self, days: i64) -> bool {
        self.idle_days.is_some_and(|d| d >= days)
    }
}

#[derive(Default, Serialize)]
struct Summary {
    files: usize,
    loaded: usize,
    unloaded: usize,
    bytes: u64,
    abnormal: usize,
    orphan: usize,
    protected: usize,
    idle7: usize,
    idle30: usize,
    idle90: usize,
    eligible: usize,
    eligible_bytes: u64,
}

impl Summary {
    fn count(&mut self, r: &Row) {
        if r.status == "regular" {
            self.files += 1;
            self.loaded += usize::from(r.loaded);
            self.unloaded += usize::from(!r.loaded);
            self.bytes = self.bytes.saturating_add(r.bytes);
        }
        self.abnormal += usize::from(r.status == "abnormal");
        self.orphan += usize::from(r.orphan);
        self.protected += usize::from(r.protected);
        self.idle7 += usize::from(r.idle(7));
        self.idle30 += usize::from(r.idle(30));
        self.idle90 += usize::from(r.idle(90));
        if r.eligible {
            self.eligible += 1;
            self.eligible_bytes = self.eligible_bytes.saturating_add(r.bytes);
        }
    }
}

pub(super) async fn list(
    State(state): State<Arc<AdminState>>,
    Query(opts): Query<Options>,
) -> Response {
    let days = opts.days.unwrap_or(30);
    let filter = opts.filter.as_deref().unwrap_or("all");
    let sort = opts.sort.as_deref().unwrap_or("idle");
    let page = opts.page.unwrap_or(1);
    if !matches!(days, 7 | 30 | 90)
        || page == 0
        || opts.q.len() > 1024
        || !matches!(
            filter,
            "all"
                | "idle"
                | "eligible"
                | "protected"
                | "loaded"
                | "unloaded"
                | "abnormal"
                | "orphan"
        )
        || !matches!(sort, "idle" | "size" | "modified")
    {
        return error(StatusCode::BAD_REQUEST, "存储查询条件无效");
    }
    let root = state.app.config.data_dir.clone();
    let permit = state.storage.scan.clone().lock_owned().await;
    let (scan, _permit) =
        match tokio::task::spawn_blocking(move || (pool_files::scan(&root), permit)).await {
            Ok((Ok(scan), permit)) => (scan, permit),
            _ => return error(StatusCode::INTERNAL_SERVER_ERROR, "无法扫描设备池目录"),
        };
    let keys = scan.rows.iter().map(|f| f.key.clone()).collect();
    let Ok(mut infos) = state.control.store.pool_instance_info(keys).await else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, READ_ERROR);
    };
    let live = state.app.instances.loaded_activity();
    let q = opts.q.trim().to_lowercase();
    let now = unix_now_secs();
    let mut summary = Summary::default();
    let mut rows = Vec::new();
    for file in scan.rows {
        let info = infos.remove(&file.key).unwrap_or_default();
        let mut row = Row::new(&file, &info, live.get(&file.key).copied(), now, days);
        // An evicted instance may still have a response in flight.
        if row.eligible && state.control.cache.try_exclusive(&file.key).is_none() {
            row.eligible = false;
            row.reason = "实例正在使用";
        }
        summary.count(&row);
        let selected = match filter {
            "idle" => row.idle(days),
            "eligible" => row.eligible,
            "protected" => row.protected,
            "loaded" => row.loaded,
            "unloaded" => !row.loaded,
            "abnormal" => row.status == "abnormal",
            "orphan" => row.orphan,
            _ => true,
        };
        if selected
            && (q.is_empty() || row.key.contains(&q) || row.note.to_lowercase().contains(&q))
        {
            rows.push(row);
        }
    }
    rows.sort_unstable_by(|a, b| {
        match sort {
            "size" => b.bytes.cmp(&a.bytes),
            "modified" => b.modified.cmp(&a.modified),
            _ => (a.idle_days.is_none(), a.last_seen).cmp(&(b.idle_days.is_none(), b.last_seen)),
        }
        .then_with(|| a.key.cmp(&b.key))
    });
    let total = rows.len();
    let items: Vec<_> = rows
        .into_iter()
        .skip((page - 1).saturating_mul(PAGE))
        .take(PAGE)
        .collect();
    Json(json!({
        "time":now, "partial":scan.partial, "invalid":scan.invalid,
        "summary":summary, "total":total, "items":items
    }))
    .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Protect {
    key: String,
    protected: bool,
}

async fn inspect(state: &AdminState, key: &str) -> Result<FileRow, String> {
    let root = state.app.config.data_dir.clone();
    let key = key.to_owned();
    tokio::task::spawn_blocking(move || pool_files::inspect(&root, &key))
        .await
        .map_err(|_| "无法核对实例目录")?
}

pub(super) async fn protect(
    State(state): State<Arc<AdminState>>,
    Json(req): Json<Protect>,
) -> Response {
    if !is_valid_instance_id(&req.key) {
        return error(StatusCode::BAD_REQUEST, "实例标识无效");
    }
    let _update = state.control.updates.lock().await;
    if let Err(e) = inspect(&state, &req.key).await {
        return error(StatusCode::CONFLICT, &e);
    }
    state
        .storage
        .previews
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|_, p| p.key != req.key);
    match state
        .control
        .store
        .protect_pool(req.key, req.protected)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "保存保护状态失败"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Selection {
    key: String,
    days: i64,
}

async fn candidate(
    state: &AdminState,
    key: &str,
    days: i64,
) -> Result<(Row, Stamp, InstanceInfo), String> {
    let file = inspect(state, key).await?;
    let info = state
        .control
        .store
        .pool_instance_info(vec![key.to_owned()])
        .await
        .map_err(|_| READ_ERROR)?
        .remove(key)
        .ok_or(READ_ERROR)?;
    let live = state.app.instances.loaded_activity();
    let row = Row::new(&file, &info, live.get(key).copied(), unix_now_secs(), days);
    if !row.eligible {
        return Err(row.reason.into());
    }
    Ok((row, file.stamp.ok_or(EXPIRED)?, info))
}

pub(super) async fn preview(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(req): Json<Selection>,
) -> Response {
    if !is_valid_instance_id(&req.key) || !matches!(req.days, 7 | 30 | 90) {
        return error(StatusCode::BAD_REQUEST, "实例或闲置天数无效");
    }
    let Some(session) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    };
    let _update = state.control.updates.lock().await;
    let (row, stamp, info) = match candidate(&state, &req.key, req.days).await {
        Ok(c) => c,
        Err(e) => return error(StatusCode::CONFLICT, &e),
    };
    if state.control.cache.try_exclusive(&req.key).is_none() {
        return error(StatusCode::CONFLICT, BUSY);
    }
    let mut pending = state
        .storage
        .previews
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    pending.retain(|id, p| p.created.elapsed() < TTL && state.auth.is_active(id));
    if !state.auth.is_active(&session) {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    }
    let token = hex::encode(rand::random::<[u8; 32]>());
    pending.insert(
        session,
        Ticket {
            key: req.key,
            days: req.days,
            token: token.clone(),
            created: Instant::now(),
            stamp,
            info,
        },
    );
    Json(json!({
        "key":row.key, "note":row.note, "bytes":row.bytes, "modified":row.modified,
        "last_seen":row.last_seen, "idle_days":row.idle_days, "days":req.days,
        "token":token, "expires_at":unix_now_secs()+TTL.as_secs() as i64
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(super) struct Confirm {
    key: String,
    token: String,
    #[serde(flatten)]
    credentials: auth::Credentials,
}

async fn execute(state: &AdminState, session: &str, ticket: Ticket) -> Result<u64, String> {
    // Business requests take this key's read lock before loading their pool
    // and hold it through streaming, even after an LRU eviction.
    let _exclusive = state.control.cache.try_exclusive(&ticket.key).ok_or(BUSY)?;
    let (_, stamp, info) = candidate(state, &ticket.key, ticket.days).await?;
    if ticket.stamp != stamp || ticket.info != info {
        return Err(EXPIRED.into());
    }
    state
        .control
        .store
        .audit("设备池清理确认", &ticket.key)
        .await
        .map_err(|_| "无法记录审计，取消清理")?;
    let _unloaded = state
        .app
        .instances
        .try_hold_unloaded(&ticket.key)
        .ok_or(BUSY)?;
    if ticket.created.elapsed() >= TTL || !state.auth.is_active(session) {
        return Err(EXPIRED.into());
    }
    let root = state.app.config.data_dir.clone();
    tokio::task::spawn_blocking(move || pool_files::remove_matching(&root, &ticket.key, &stamp))
        .await
        .map_err(|_| "设备池清理任务中断")?
}

pub(super) async fn clean(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(req): Json<Confirm>,
) -> Response {
    let Some(session) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    };
    if !state
        .storage
        .previews
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&session)
        .is_some_and(|p| p.matches(&req.key, &req.token))
    {
        return error(StatusCode::CONFLICT, EXPIRED);
    }
    let check = auth::verify_restore(state.clone(), headers, req.credentials).await;
    if !check.status().is_success() {
        return check;
    }
    // Keep locks alive until the blocking unlink completes even if the client disconnects.
    let job = tokio::spawn(async move {
        let _update = state.control.updates.lock().await;
        let ticket = {
            let mut pending = state
                .storage
                .previews
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !pending
                .get(&session)
                .is_some_and(|p| p.matches(&req.key, &req.token))
                || !state.auth.is_active(&session)
            {
                return Err(EXPIRED.to_owned());
            }
            pending.remove(&session).expect("checked preview")
        };
        let result = execute(&state, &session, ticket).await;
        let detail = match &result {
            Ok(bytes) => format!("{} 删除 {} 字节", req.key, bytes),
            Err(reason) => format!("{} 未完成：{}", req.key, reason),
        };
        state.control.audit("设备池清理", &detail).await;
        result
    });
    match job.await {
        Ok(Ok(bytes)) => Json(json!({"bytes":bytes})).into_response(),
        Ok(Err(e)) => error(StatusCode::CONFLICT, &e),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "清理任务中断，请重新扫描并检查审计",
        ),
    }
}
