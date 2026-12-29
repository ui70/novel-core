//! Portable transfers are serialized, but a slow remote must never hold the
//! local backup, SQLite, or settings lock while it waits for the network.
use super::{
    archive, disk, prune, remote::Remote, retention::Policy, snapshots, timestamp, today, Backups,
};
use crate::admin::{auth, control::Settings, error, AdminState, Control};
use crate::app::AppState;
use crate::auth::{sha256_hex, unix_now_secs};
use crate::store::Store;
use axum::{
    body::to_bytes,
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::sync::{Mutex, OwnedMutexGuard};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;
const BUSY: &str = "已有备份传输或维护任务在执行，请稍后再试";
const UNAVAILABLE: &str = "异地备份未配置或配置无效，请检查服务器环境变量";
const FAILED: &str = "传输任务未完成，请检查备份列表和审计记录";
type Result<T> = std::result::Result<T, String>;

struct Destination {
    remote: Remote,
    passphrase: Zeroizing<String>,
}

impl Destination {
    fn from_env() -> Result<Option<Self>> {
        let Some(remote) = Remote::from_env()? else {
            return Ok(None);
        };
        let passphrase =
            Zeroizing::new(std::env::var("NOVEL_CORE_BACKUP_PASSPHRASE").map_err(|_| UNAVAILABLE)?);
        if !(12..=256).contains(&passphrase.len()) || passphrase.trim().is_empty() {
            return Err(UNAVAILABLE.into());
        }
        Ok(Some(Self { remote, passphrase }))
    }

    async fn verify(&self, name: &str, body: Vec<u8>, digest: String) -> Result<()> {
        let name = name.to_owned();
        let key = self.passphrase.clone();
        blocking(move || {
            if sha256_hex(&body) != digest {
                return Err("远端内容与本机上传记录不一致，已停止操作".into());
            }
            archive::check(&body, &name, &key)
        })
        .await
    }

    // A scoped receipt plus an authenticated byte-for-byte match is required.
    // Foreign files cannot consume retention slots, even in a shared bucket.
    async fn prune_remote(&self, store: &Store, policy: Policy, current: &str) -> Result<usize> {
        let scope = self.remote.scope();
        let records = store.backup_receipts(scope.clone(), true).await?;
        let mut names = self.remote.list().await?;
        // A freshly downloaded copy of an old snapshot must never evict a
        // native recovery point. Only rotate the class just uploaded.
        let imports = super::imported(current);
        names.retain(|s| records.contains_key(s) && super::imported(s) == imports);
        names.sort_unstable_by(|a, b| b.cmp(a));
        names.dedup();
        if !names.iter().any(|s| s == current) {
            return Err("远端列表尚未显示新备份，未清理".into());
        }
        let refs: Vec<_> = names.iter().map(String::as_str).collect();
        let policy = if imports { Policy::imports() } else { policy };
        let expired = policy.expired(&refs, unix_now_secs());
        if !expired.iter().any(|name| *name != current) {
            return Ok(0);
        }
        // A receipt attests to the original upload, not the current contents.
        // Check the complete survivor set before the first destructive request.
        for name in refs {
            if !expired.contains(&name) {
                self.verify(name, self.remote.get(name).await?, records[name].clone())
                    .await?;
            }
        }
        let mut count = 0;
        for name in expired.into_iter().filter(|n| *n != current).take(8) {
            let (bytes, etag) = self.remote.get_tagged(name).await?;
            self.verify(name, bytes, records[name].clone()).await?;
            self.remote.delete(name, &etag).await?;
            store
                .record_receipt(scope.clone(), name.to_owned(), None)
                .await?;
            count += 1;
        }
        Ok(count)
    }

    async fn upload(&self, app: &AppState, c: &Control, name: String) -> Result<String> {
        let scope = self.remote.scope();
        let records = c.store.backup_receipts(scope.clone(), false).await?;
        let names = self.remote.list().await?;
        if names.iter().any(|s| s == &name) {
            let digest = records
                .get(&name)
                .ok_or("远端存在非本机确认的同名文件，未覆盖，请创建新备份")?;
            self.verify(&name, self.remote.get(&name).await?, digest.clone())
                .await?;
        } else {
            let data = c
                .backups
                .pack(app, name.clone(), self.passphrase.clone())
                .await?;
            let (data, digest) = blocking(move || {
                let d = sha256_hex(&data);
                Ok((data, d))
            })
            .await?;
            self.remote.put(&name, data).await?;
            // A successful conditional PUT identifies this object even if the
            // subsequent read fails. A retry still has to authenticate it.
            c.store
                .record_receipt(scope.clone(), name.clone(), Some(digest.clone()))
                .await?;
            self.verify(&name, self.remote.get(&name).await?, digest)
                .await?;
        }
        // Pending uploads cannot displace a verified backup, even when their
        // first read-back fails and another snapshot succeeds later.
        c.store.confirm_receipt(scope, name.clone()).await?;
        let policy = c.backups.policy();
        if !policy.remote_prune {
            return Ok(format!("已上传并回读校验 · {name}"));
        }
        let removed = self
            .prune_remote(&c.store, policy, &name)
            .await
            .map_err(|e| format!("上传已校验，远端清理未完成 · {e}"))?;
        Ok(format!("已校验 · {name}，清理 {removed} 份远端备份"))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| FAILED)?
}

#[derive(Default)]
pub(super) struct Transfer {
    gate: Arc<Mutex<()>>,
    destination: Option<Destination>,
    configured_error: bool,
}

impl Backups {
    pub(in crate::admin) async fn open(store: &Store) -> Result<Self> {
        let policy = match store.backup_policy().await? {
            Some(value) => serde_json::from_str::<Policy>(&value)
                .ok()
                .filter(|p| p.valid())
                .ok_or("备份保留策略无效，请检查管理数据库")?,
            None => Policy::default(),
        };
        let target = Destination::from_env();
        if target.is_err() {
            log::warn!("remote backup configuration invalid; transfers disabled");
        }
        let transfer = Transfer {
            configured_error: target.is_err(),
            destination: target.ok().flatten(),
            ..Default::default()
        };
        Ok(Self {
            transfer: Arc::new(transfer),
            policy: Arc::new(std::sync::Mutex::new(policy)),
            ..Default::default()
        })
    }

    pub(super) async fn transfer_status(&self, app: &AppState) -> Result<Value> {
        let c = app.control.as_ref().ok_or(FAILED)?;
        Ok(
            json!({"provider":self.transfer.destination.as_ref().map(|d|d.remote.provider()),
            "configured_error":self.transfer.configured_error,
            "running":self.transfer.gate.try_lock().is_err(),
            "policy":self.policy(),"last":c.store.transfer_status().await?}),
        )
    }
    fn permit(&self) -> Result<OwnedMutexGuard<()>> {
        self.transfer
            .gate
            .clone()
            .try_lock_owned()
            .map_err(|_| BUSY.into())
    }
    fn destination(&self) -> Result<&Destination> {
        self.transfer
            .destination
            .as_ref()
            .ok_or_else(|| UNAVAILABLE.into())
    }

    async fn pack(&self, app: &AppState, name: String, key: Zeroizing<String>) -> Result<Vec<u8>> {
        let guard = self.job.clone().try_lock_owned().map_err(|_| BUSY)?;
        let root = app.config.data_dir.clone();
        let defaults = Settings::from(app.config.as_ref());
        blocking(move || {
            let _guard = guard;
            archive::pack(&root, &name, &defaults, &key)
        })
        .await
    }

    async fn unpack(
        &self,
        app: &AppState,
        body: Vec<u8>,
        name: Option<String>,
        key: Zeroizing<String>,
    ) -> Result<String> {
        let guard = self.job.clone().try_lock_owned().map_err(|_| BUSY)?;
        let root = app.config.data_dir.clone();
        let defaults = Settings::from(app.config.as_ref());
        blocking(move || {
            let _guard = guard;
            let new = archive::unpack(&root, &body, name.as_deref(), &defaults, &key)?;
            let mut items = snapshots(&root).map_err(|_| FAILED)?;
            items.sort_by_key(|s| s.name != new);
            prune(&root, &items, Policy::imports(), true, &defaults)
                .map_err(|_| "快照已导入，但旧导入文件清理失败，请检查本地列表")?;
            Ok(new)
        })
        .await
    }

    async fn send(&self, app: &AppState, name: String, manual: bool) -> Result<()> {
        let dest = self.destination()?;
        let c = app.control.as_ref().ok_or(FAILED)?;
        let result = dest.upload(app, c, name).await;
        let action = if manual {
            "手动异地备份"
        } else {
            "自动异地备份"
        };
        c.store
            .save_transfer(
                action,
                result.is_ok(),
                match &result {
                    Ok(message) => message.clone(),
                    Err(e) => format!("上传失败或未完成 · {e}"),
                },
            )
            .await?;
        result.map(|_| ())
    }

    pub(in crate::admin) async fn automatic(&self, app: &AppState) -> Result<bool> {
        if !self.policy().auto_upload || self.transfer.destination.is_none() {
            return Ok(false);
        }
        let Ok(_permit) = self.permit() else {
            return Ok(false);
        };
        if !self.policy().auto_upload {
            return Ok(false);
        }
        let root = app.config.data_dir.clone();
        let defaults = Settings::from(app.config.as_ref());
        let Ok(guard) = self.job.clone().try_lock_owned() else {
            return Ok(false);
        };
        let candidate = disk(move || {
            let _guard = guard;
            today(&root, &defaults, None)
        })
        .await?;
        let Some(name) = candidate else {
            return Ok(false);
        };
        self.send(app, name, false).await?;
        Ok(true)
    }
}

fn fail(e: String) -> Response {
    error(StatusCode::CONFLICT, &e)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::admin) struct Select {
    name: String,
}
#[derive(Deserialize)]
pub(in crate::admin) struct Export {
    name: String,
    passphrase: String,
    #[serde(flatten)]
    credentials: auth::Credentials,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::admin) struct RetentionUpdate {
    expected: Policy,
    policy: Policy,
}

pub(in crate::admin) async fn retention(
    State(state): State<Arc<AdminState>>,
    Json(RetentionUpdate { expected, policy }): Json<RetentionUpdate>,
) -> Response {
    let c = &state.control;
    if !policy.valid() {
        return error(StatusCode::BAD_REQUEST, "保留范围无效");
    }
    if (policy.auto_upload || policy.remote_prune) && c.backups.destination().is_err() {
        return fail(UNAVAILABLE.into());
    }
    let Ok(permit) = c.backups.permit() else {
        return fail(BUSY.into());
    };
    let c = c.clone();
    match tokio::spawn(async move {
        let _permit = permit;
        let _guard = c.backups.job.try_lock().map_err(|_| BUSY)?;
        if c.backups.policy() != expected {
            return Err("保留策略已变化，请重新加载后再编辑".into());
        }
        c.store
            .save_backup_policy(json!(policy).to_string())
            .await?;
        *c.backups.policy.lock().unwrap_or_else(|e| e.into_inner()) = policy;
        Ok::<_, String>(())
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => fail(e),
        Err(_) => fail(FAILED.into()),
    }
}

pub(in crate::admin) async fn list(State(state): State<Arc<AdminState>>) -> Response {
    let b = &state.control.backups;
    let Ok(_permit) = b.permit() else {
        return fail(BUSY.into());
    };
    let Ok(dest) = b.destination() else {
        return fail(UNAVAILABLE.into());
    };
    match dest.remote.list().await {
        Err(e) => fail(e),
        Ok(names) => {
            let items: Vec<_> = names
                .into_iter()
                .filter_map(|name| Some(json!({"time":timestamp(&name)?,"name":name})))
                .collect();
            Json(json!({"items":items})).into_response()
        }
    }
}

pub(in crate::admin) async fn upload(
    State(state): State<Arc<AdminState>>,
    Json(selected): Json<Select>,
) -> Response {
    if timestamp(&selected.name).is_none() {
        return error(StatusCode::BAD_REQUEST, "快照名称无效");
    }
    let Ok(permit) = state.control.backups.permit() else {
        return fail(BUSY.into());
    };
    match tokio::spawn(async move {
        let _permit = permit;
        state
            .control
            .backups
            .send(&state.app, selected.name, true)
            .await
    })
    .await
    {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(e)) => fail(e),
        Err(_) => fail(FAILED.into()),
    }
}
pub(in crate::admin) async fn download(
    State(state): State<Arc<AdminState>>,
    Json(selected): Json<Select>,
) -> Response {
    if timestamp(&selected.name).is_none() {
        return error(StatusCode::BAD_REQUEST, "快照名称无效");
    }
    let Ok(permit) = state.control.backups.permit() else {
        return fail(BUSY.into());
    };
    imported_result(
        tokio::spawn(async move {
            let _permit = permit;
            let c = &state.control;
            let b = &c.backups;
            let dest = b.destination()?;
            let result = async {
                let bytes = dest.remote.get(&selected.name).await?;
                b.unpack(
                    &state.app,
                    bytes,
                    Some(selected.name.clone()),
                    dest.passphrase.clone(),
                )
                .await
            }
            .await;
            let msg = match &result {
                Ok(new) => format!("已下载 {} 至 {new}，未恢复", selected.name),
                Err(e) => format!("下载失败 · {e}"),
            };
            c.store
                .save_transfer("异地下载", result.is_ok(), msg)
                .await?;
            result
        })
        .await,
    )
}

fn imported_result(
    result: std::result::Result<Result<String>, tokio::task::JoinError>,
) -> Response {
    match result {
        Ok(Ok(name)) => Json(json!({"name":name})).into_response(),
        Ok(Err(e)) => fail(e),
        Err(_) => fail(FAILED.into()),
    }
}

pub(in crate::admin) async fn export(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(req): Json<Export>,
) -> Response {
    let passphrase = Zeroizing::new(req.passphrase);
    if req.credentials.reuses_password(&passphrase) {
        return error(StatusCode::BAD_REQUEST, "迁移口令不能与管理员密码相同");
    }
    if timestamp(&req.name).is_none() {
        return error(StatusCode::BAD_REQUEST, "快照名称无效");
    }
    let c = &state.control;
    let Ok(_permit) = c.backups.permit() else {
        return fail(BUSY.into());
    };
    let verified = auth::verify_restore(state.clone(), headers, req.credentials).await;
    if !verified.status().is_success() {
        return verified;
    }
    match c
        .backups
        .pack(&state.app, req.name.clone(), passphrase)
        .await
    {
        Ok(data) => {
            c.audit("导出迁移包", &req.name).await;
            (
                [
                    (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
                    (
                        header::CONTENT_DISPOSITION,
                        format!("attachment; filename={}.ncb", req.name),
                    ),
                ],
                data,
            )
                .into_response()
        }
        Err(e) => {
            c.audit("导出迁移包", "导出失败").await;
            fail(e)
        }
    }
}

// Import is the only binary request. Bound it before buffering, acquire the
// single transfer permit first, and keep the phrase out of URLs and headers.
pub(in crate::admin) async fn import(
    State(state): State<Arc<AdminState>>,
    req: Request,
) -> Response {
    let Ok(permit) = state.control.backups.permit() else {
        return fail(BUSY.into());
    };
    let bytes = match tokio::time::timeout(
        Duration::from_secs(180),
        to_bytes(req.into_body(), archive::MAX_BYTES + 258),
    )
    .await
    {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return error(StatusCode::PAYLOAD_TOO_LARGE, "迁移包读取失败或超过 64 MiB"),
        Err(_) => return error(StatusCode::REQUEST_TIMEOUT, "迁移包上传超时"),
    };
    if bytes.len() < 2 {
        return error(StatusCode::BAD_REQUEST, "迁移包为空");
    }
    let end = 2 + usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
    if !(14..=258).contains(&end) || end >= bytes.len() || bytes.len() - end > archive::MAX_BYTES {
        return error(StatusCode::BAD_REQUEST, "迁移口令或文件大小无效");
    }
    let Ok(key) = std::str::from_utf8(&bytes[2..end]) else {
        return error(StatusCode::BAD_REQUEST, "迁移口令编码无效");
    };
    let key = Zeroizing::new(key.to_owned());
    let body = bytes[end..].to_vec();
    drop(bytes);
    imported_result(
        tokio::spawn(async move {
            let _permit = permit;
            let c = &state.control;
            let result = c.backups.unpack(&state.app, body, None, key).await;
            c.audit(
                "导入迁移包",
                match &result {
                    Ok(name) => name,
                    Err(_) => "导入失败",
                },
            )
            .await;
            result
        })
        .await,
    )
}
