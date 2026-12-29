//! Hub controls and the optional member-side bridge to a local systemd socket.
use super::{error, operations::result, AdminState, Control};
use crate::{app::AppState, store::rollout::Target};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use std::{
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Update {
    Start {
        version: String,
        targets: Vec<Target>,
    },
    Cancel {
        id: String,
    },
}

pub(super) async fn status(State(s): State<Arc<AdminState>>) -> Response {
    result(s.control.store.rollout_status().await)
}

pub(super) async fn manage(State(s): State<Arc<AdminState>>, Json(req): Json<Update>) -> Response {
    let store = &s.control.store;
    let result = match req {
        Update::Start { version, targets } => store.start_rollout(version, targets).await,
        Update::Cancel { id } => store.cancel_rollout(id).await,
    };
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(
            StatusCode::CONFLICT,
            "计划或节点状态已变化，请检查节点权限、任务和预置版本后刷新重试",
        ),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub(super) async fn schedule(control: &Control, shutdown: &CancellationToken) {
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _=shutdown.cancelled()=>break,
            _=interval.tick()=>{}
        }
        if let Err(e) = control.store.rollout_watchdog().await {
            log::warn!("checking fleet rollout: {e}");
        }
    }
}

#[cfg(target_os = "linux")]
const SOCKET: &str = "/run/novel-core-upgrade.sock";

#[cfg(target_os = "linux")]
pub(super) fn staged() -> Option<String> {
    use std::{os::unix::fs::FileTypeExt, path::Path};
    if !crate::config::parse_bool(
        "NOVEL_CORE_NODE_UPGRADE",
        std::env::var("NOVEL_CORE_NODE_UPGRADE").ok(),
        false,
    )
    .unwrap_or(false)
        || !std::fs::symlink_metadata(SOCKET)
            .ok()?
            .file_type()
            .is_socket()
    {
        return None;
    }
    let target = std::fs::read_link("/opt/novel-core/staged").ok()?;
    if target.parent() != Some(Path::new("/opt/novel-core/releases"))
        || !target.join("novel-core-server").is_file()
    {
        return None;
    }
    let version = target.file_name()?.to_str()?.strip_prefix("vps-v")?;
    let parsed = semver::Version::parse(version).ok()?;
    (version.len() <= 64 && parsed.pre.is_empty() && parsed.build.is_empty())
        .then(|| version.to_owned())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn staged() -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
async fn request(version: &str) -> std::io::Result<()> {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::UnixStream,
    };
    let mut socket = UnixStream::connect(SOCKET).await?;
    socket.write_all(format!("{version}\n").as_bytes()).await?;
    let mut response = [0; 3];
    socket.read_exact(&mut response).await?;
    if response != *b"OK\n" {
        return Err(std::io::Error::other("rejected"));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn request(_: &str) -> std::io::Result<()> {
    Err(std::io::Error::other("unsupported"))
}

/// Invoked with the same settings/drain guard as ordinary fleet commands.
pub(super) async fn apply(app: &AppState, c: &Control, version: &str) -> Result<(), String> {
    if staged().as_deref() != Some(version)
        || !crate::store::rollout::newer(version, super::updates::current_version())
        || !c.admission.draining()
        || c.admission.overloaded()
        || app.config.is_disabled()
        || c.concurrent.load(Ordering::Relaxed) != 0
        || app.shutdown.is_cancelled()
    {
        return Err("节点未就绪或未预置目标版本".into());
    }
    let sample = c.admission.snapshot();
    if sample["active"] != 0 || sample["queued"] != 0 {
        return Err("请等待节点排空".into());
    }
    c.store
        .audit("滚动升级", &format!("请求本机切换到 {version}"))
        .await?;
    tokio::time::timeout(Duration::from_secs(5), request(version))
        .await
        .map_err(|_| "等待本机升级服务超时")?
        .map_err(|_| "本机升级服务拒绝或不可用".to_owned())
}
