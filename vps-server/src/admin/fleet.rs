//! Member-initiated heartbeats. Only the member's deployment chooses the hub
//! origin. Links in the hub's inventory are never fetched by the server.
use super::{alerts, control::Settings, error, updates, AdminState, Control};
use crate::app::AppState;
use crate::auth::sha256_hex;
use crate::config::parse_bool;
use crate::store::fleet::{Change, Edit, Receipt, Sample, Task};
use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Update {
    action: String,
    #[serde(default)]
    id: i64,
    #[serde(default)]
    revision: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    boot: String,
    #[serde(default)]
    expected: i64,
    #[serde(default)]
    source: i64,
}

fn origin(s: &str) -> Option<reqwest::Url> {
    let u = reqwest::Url::parse(s).ok()?;
    if !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || !u.has_host()
        || u.path() != "/"
    {
        return None;
    }
    match (u.scheme(), u.host_str()?) {
        ("https", _) | ("http", "127.0.0.1" | "[::1]") => Some(u),
        _ => None,
    }
}

pub(super) async fn list(State(s): State<Arc<AdminState>>) -> Response {
    super::operations::result(s.control.store.nodes().await)
}

pub(super) async fn manage(State(s): State<Arc<AdminState>>, Json(req): Json<Update>) -> Response {
    let invalid = || {
        error(
            StatusCode::BAD_REQUEST,
            "请检查节点名称和管理地址，地址应为 HTTPS 站点根地址",
        )
    };
    let conflict = || {
        error(
            StatusCode::CONFLICT,
            "名称重复、节点已满或状态已变化，请刷新后重试",
        )
    };
    let mut token = None;
    let mut issue = || {
        let plain = hex::encode(rand::random::<[u8; 32]>());
        let hash = sha256_hex(plain.as_bytes());
        token = Some(plain);
        hash
    };
    let c = &s.control;
    let edit = match req.action.as_str() {
        "add" | "rename" => {
            let name = req.name.trim().to_owned();
            if name.is_empty() || name.chars().count() > 48 || name.chars().any(char::is_control) {
                return invalid();
            }
            let mut url = req.url.trim().to_owned();
            if !url.is_empty() {
                let Some(parsed) = origin(&url) else {
                    return invalid();
                };
                if parsed.scheme() != "https" || parsed.as_str().len() > 256 {
                    return invalid();
                }
                url = parsed.to_string();
            }
            if req.action == "add" {
                Edit::Add(name, url, issue())
            } else {
                Edit::Rename(name, url)
            }
        }
        "remove" => Edit::Remove,
        "rotate" => Edit::Rotate(issue()),
        "drain" | "resume" | "sync" => {
            let change = if req.action == "sync" {
                let (cfg, revision) = c.versioned_settings();
                if req.source != revision {
                    return conflict();
                }
                if !cfg.valid() {
                    return error(StatusCode::BAD_REQUEST, "当前启动参数超出远端面板允许范围");
                }
                Change::Sync(json!(cfg.as_ref()))
            } else {
                Change::Drain(req.action == "drain")
            };
            Edit::Queue(Task {
                id: hex::encode(rand::random::<[u8; 16]>()),
                boot: req.boot,
                expected: req.expected,
                change,
            })
        }
        _ => return invalid(),
    };
    match c.store.edit_node(req.id, req.revision, edit).await {
        Ok(0) => conflict(),
        Ok(id) => Json(json!({"id":id,"token":token})).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pulse {
    sample: Sample,
    ack: Option<Receipt>,
}
fn hex_id(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) async fn heartbeat(
    State(s): State<Arc<AdminState>>,
    h: HeaderMap,
    Json(p): Json<Pulse>,
) -> Response {
    let denied = || error(StatusCode::FORBIDDEN, "节点未配对");
    let Some(bearer) = h
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .filter(|v| hex_id(v, 64))
    else {
        return denied();
    };
    let m = &p.sample;
    if !hex_id(&m.boot, 32)
        || m.revision < 1
        || m.version.len() > 64
        || m.version.chars().any(char::is_control)
        || m.errors > m.requests
        || [m.cpu, m.memory]
            .into_iter()
            .flatten()
            .any(|v| !(0.0..=100.0).contains(&v))
        || p.ack.as_ref().is_some_and(|ack| !hex_id(&ack.id, 32))
    {
        return error(StatusCode::BAD_REQUEST, "无效的节点状态");
    }
    match s
        .control
        .store
        .node_heartbeat(sha256_hex(bearer.as_bytes()), p.sample, p.ack)
        .await
    {
        Ok(Some(reply)) => Json(reply).into_response(),
        Ok(None) => denied(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

struct Member {
    client: reqwest::Client,
    hub: reqwest::Url,
    token: Zeroizing<String>,
    control: bool,
    boot: String,
}

#[derive(Deserialize)]
struct Reply {
    task: Option<Task>,
}

impl Member {
    fn configure(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let url = get("NOVEL_CORE_HUB_URL").unwrap_or_default();
        let token = Zeroizing::new(get("NOVEL_CORE_NODE_TOKEN").unwrap_or_default());
        if url.is_empty() && token.is_empty() {
            return Ok(None);
        }
        let mut hub = origin(&url).ok_or("NOVEL_CORE_HUB_URL 需为 HTTPS 根地址")?;
        hub.set_path("/api/fleet/heartbeat");
        if !hex_id(&token, 64) {
            return Err("NOVEL_CORE_NODE_TOKEN 格式不正确".into());
        }
        let name = "NOVEL_CORE_NODE_CONTROL";
        let control = parse_bool(name, get(name), false)?;
        fqapi_core::upstream::http::ensure_crypto_provider();
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| "无法初始化节点上报")?;
        Ok(Some(Self {
            client,
            hub,
            token,
            control,
            boot: hex::encode(rand::random::<[u8; 16]>()),
        }))
    }

    fn sample(&self, app: &AppState, c: &Control) -> Sample {
        let metrics = app.metrics.snapshot();
        let a = c.admission.snapshot();
        let warnings = alerts::active(c).len() as u32;
        let revision = c.versioned_settings().1;
        let sys = c.system.read().unwrap_or_else(|e| e.into_inner());
        let memory = sys["memory_used"]
            .as_u64()
            .zip(sys["memory_total"].as_u64())
            .filter(|(used, total)| *total > 0 && used <= total)
            .map(|(used, total)| 100.0 * used as f64 / total as f64);
        Sample {
            boot: self.boot.clone(),
            version: updates::current_version().into(),
            revision,
            control: self.control,
            disabled: app.config.is_disabled(),
            draining: c.admission.draining(),
            overloaded: c.admission.overloaded(),
            cpu: sys["cpu_percent"].as_f64(),
            memory,
            disk_free: sys["disk_free"].as_u64(),
            active: a["active"].as_u64().unwrap_or_default() as u32,
            queued: a["queued"].as_u64().unwrap_or_default() as u32,
            requests: metrics["requests"].as_u64().unwrap_or_default(),
            errors: metrics["errors"].as_u64().unwrap_or_default(),
            warnings,
        }
    }

    async fn send(&self, pulse: Pulse) -> Result<Option<Task>, ()> {
        let mut r = self
            .client
            .post(self.hub.clone())
            .bearer_auth(self.token.as_str())
            .header("X-Admin-Request", "1")
            .json(&pulse)
            .send()
            .await
            .map_err(|_| ())?;
        if !r.status().is_success() {
            return Err(());
        }
        let mut data = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|_| ())? {
            if data.len() + chunk.len() > 8192 {
                return Err(());
            }
            data.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice::<Reply>(&data).map_err(|_| ())?.task)
    }

    async fn apply(&self, app: &AppState, c: &Control, task: Task) -> Result<(), String> {
        if !self.control || task.boot != self.boot {
            return Err("节点未启用远程管理或已重启".into());
        }
        let _updates = c.updates.lock().await;
        if task.expected != c.versioned_settings().1 {
            return Err("节点配置版本已变化".into());
        }
        match task.change {
            Change::Drain(value) => {
                c.admission.set_draining(value);
                c.audit(
                    "节点管理",
                    if value {
                        "中心请求开始排空"
                    } else {
                        "中心请求结束排空"
                    },
                )
                .await;
            }
            Change::Sync(raw) => {
                let next: Settings = serde_json::from_value(raw).map_err(|_| "不兼容的配置")?;
                if !next.valid() {
                    return Err("运行配置超出允许范围".into());
                }
                let enabled = next != Settings::from(app.config.as_ref());
                let revision = c
                    .store
                    .write_version(json!(&next), enabled, None, Some(task.expected))
                    .await?
                    .ok_or("配置冲突")?;
                c.apply_version(app, next, revision).await;
                c.audit("节点管理", "同步中心运行配置").await;
            }
        }
        c.observe(app, false).await;
        Ok(())
    }
}

pub(super) async fn report(app: &AppState, c: &Control, shutdown: &CancellationToken) {
    let member = match Member::configure(|k| std::env::var(k).ok()) {
        Ok(Some(m)) => m,
        Ok(None) => return,
        Err(e) => {
            log::error!("节点上报未启动: {e}");
            return;
        }
    };
    let mut ack: Option<Receipt> = None;
    let mut failing = false;
    loop {
        let pulse = Pulse {
            sample: member.sample(app, c),
            ack: ack.clone(),
        };
        let result =
            tokio::select! {biased; _=shutdown.cancelled()=>return, r=member.send(pulse)=>r};
        let mut delay = 15;
        match result {
            Ok(task) => {
                if failing {
                    log::info!("节点上报已恢复");
                    failing = false;
                }
                if let Some(task) = task {
                    if ack.as_ref().is_none_or(|a| a.id != task.id) {
                        let id = task.id.clone();
                        let success = member.apply(app, c, task).await.is_ok();
                        if !success {
                            c.audit("节点管理", "远程操作未应用").await;
                        }
                        ack = Some(Receipt { id, success });
                        delay = 1;
                    }
                } else {
                    ack = None
                }
            }
            Err(()) => {
                if !failing {
                    log::warn!("节点上报失败，请检查中心地址、证书与配对状态");
                }
                failing = true;
            }
        }
        tokio::select! {_=shutdown.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs(delay))=>{}}
    }
}
