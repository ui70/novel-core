//! One independent outbound policy per server. Keep secrets out of Settings,
//! diagnostics, audit details and backup projections.
mod storage;
#[cfg(test)]
mod tests;
pub use storage::has_config;

use super::{auth, error, AdminState};
use axum::{
    extract::{rejection::JsonRejection, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use fqapi_core::upstream::http::{ensure_crypto_provider, set_server_proxy};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use reqwest::Proxy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use zeroize::Zeroize;

#[derive(Clone, Deserialize, Serialize)]
struct Login {
    username: String,
    proxy_password: String,
}

impl Drop for Login {
    fn drop(&mut self) {
        self.username.zeroize();
        self.proxy_password.zeroize();
    }
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Endpoint {
    scheme: String,
    host: String,
    port: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u64,
    enabled: bool,
    endpoint: Endpoint,
    login: Option<Login>,
}

fn normalize(host: &str) -> Option<String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().ok().map(|v| v.to_string());
    }
    if host.len() > 253
        || !host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return None;
    }
    // Reject ambiguous numeric hosts that URL parsers rewrite as IPv4.
    let url = reqwest::Url::parse(&format!("http://{host}")).ok()?;
    let name = url.host_str()?;
    name.eq_ignore_ascii_case(host).then(|| name.to_owned())
}

impl Config {
    fn public(&self) -> Value {
        json!({"version":self.version,"enabled":self.enabled,"scheme":self.endpoint.scheme,
            "host":self.endpoint.host,"port":self.endpoint.port,"authenticated":self.login.is_some()})
    }

    fn proxy(&self) -> Result<Option<Proxy>, &'static str> {
        let Endpoint { scheme, host, port } = &self.endpoint;
        if !matches!(scheme.as_str(), "http" | "https" | "socks5" | "socks5h") {
            return Err("不支持的代理协议");
        }
        if !self.enabled && host.is_empty() && *port == 0 && self.login.is_none() {
            return Ok(None);
        }
        if !cfg!(any(target_os = "linux", target_os = "windows")) {
            return Err("出口代理需要 Linux 或 Windows");
        }
        if *port == 0 || normalize(host).as_ref() != Some(host) {
            return Err("请填写有效的代理主机和端口");
        }
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        };
        let mut proxy =
            Proxy::all(format!("{scheme}://{host}:{port}")).map_err(|_| "无效的代理地址")?;
        if let Some(login) = &self.login {
            let valid = |s: &str| (1..=255).contains(&s.len()) && !s.chars().any(char::is_control);
            if !valid(&login.username)
                || !valid(&login.proxy_password)
                || login.username.contains(':')
            {
                return Err("代理账号和密码各需 1 至 255 字节，不能含控制字符，账号不能含冒号");
            }
            // reqwest stores these in URL userinfo. Escape literal % sequences too.
            proxy = proxy.basic_auth(
                &utf8_percent_encode(&login.username, NON_ALPHANUMERIC).to_string(),
                &utf8_percent_encode(&login.proxy_password, NON_ALPHANUMERIC).to_string(),
            );
        }
        Ok(self.enabled.then_some(proxy))
    }
}

pub(super) struct Egress {
    current: Mutex<Arc<Config>>,
    probing: Mutex<()>,
}

impl Egress {
    pub(super) fn open(dir: &Path) -> Result<Self, String> {
        let config = if has_config(dir)? {
            let config = storage::load(dir).map_err(|_| {
                "cannot load egress.bin and egress.key; restore both files before starting"
            })?;
            set_server_proxy(config.proxy()?)?;
            config
        } else {
            Config {
                version: 0,
                enabled: false,
                endpoint: Endpoint {
                    scheme: "http".into(),
                    host: String::new(),
                    port: 0,
                },
                login: None,
            }
        };
        Ok(Self {
            current: Mutex::new(Arc::new(config)),
            probing: Mutex::new(()),
        })
    }
}

pub(super) async fn read(State(state): State<Arc<AdminState>>) -> Json<Value> {
    Json(state.control.egress.current.lock().await.public())
}

#[derive(Deserialize)]
pub(super) struct Update {
    expected: u64,
    enabled: bool,
    #[serde(flatten)]
    endpoint: Endpoint,
    auth_mode: String,
    username: Option<String>,
    proxy_password: Option<String>,
    #[serde(flatten)]
    credentials: auth::Credentials,
}

fn conflict() -> Response {
    error(StatusCode::CONFLICT, "出口设置已变化，请重新载入")
}

pub(super) async fn save(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    input: Result<Json<Update>, JsonRejection>,
) -> Response {
    let Ok(Json(mut req)) = input else {
        return error(StatusCode::BAD_REQUEST, "请检查代理设置和验证信息");
    };
    let current = state.control.egress.current.lock().await.clone();
    if req.expected != current.version {
        return conflict();
    }
    if !req.endpoint.host.is_empty() {
        let Some(host) = normalize(req.endpoint.host.trim()) else {
            return error(StatusCode::BAD_REQUEST, "代理主机只能填写 IP 或域名");
        };
        req.endpoint.host = host;
    }
    let login = match (req.auth_mode.as_str(), req.username, req.proxy_password) {
        ("none", None, None) => None,
        ("keep", None, None) if current.endpoint == req.endpoint && current.login.is_some() => {
            current.login.clone()
        }
        ("replace", Some(username), Some(proxy_password))
            if !req.credentials.reuses_password(&proxy_password) =>
        {
            Some(Login {
                username,
                proxy_password,
            })
        }
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "请重新填写代理凭据，代理密码不能与管理员密码相同",
            )
        }
    };
    let next = Arc::new(Config {
        version: current.version + 1,
        enabled: req.enabled,
        endpoint: req.endpoint,
        login,
    });
    let proxy = match next.proxy() {
        Ok(p) => p,
        Err(e) => return error(StatusCode::BAD_REQUEST, e),
    };
    let Some(session) = state.auth.current(&headers, false) else {
        return error(StatusCode::UNAUTHORIZED, "请重新登录");
    };
    let check = auth::verify_restore(state.clone(), headers, req.credentials).await;
    if !check.status().is_success() {
        return check;
    }
    // Complete the disk write and policy swap even if the browser disconnects.
    let job = tokio::spawn(async move {
        let mut active = state.control.egress.current.lock().await;
        if active.version != req.expected {
            return conflict();
        }
        if !state.auth.is_active(&session) {
            return error(StatusCode::UNAUTHORIZED, "请重新登录");
        }
        let dir = state.app.config.data_dir.clone();
        let saved = next.clone();
        if !matches!(
            tokio::task::spawn_blocking(move || storage::persist(&dir, &saved)).await,
            Ok(Ok(()))
        ) {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "无法保存出口设置，请检查数据目录",
            );
        }
        if set_server_proxy(proxy).is_err() {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "配置已写入但未生效，请重启服务",
            );
        }
        *active = next.clone();
        drop(active);
        let detail = if next.enabled {
            "已启用代理"
        } else if next.endpoint.host.is_empty() {
            "已清空代理"
        } else {
            "已停用代理"
        };
        state.control.audit("出口代理", detail).await;
        Json(next.public()).into_response()
    });
    job.await
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "出口配置任务中断"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    expected: u64,
}

async fn probe(config: &Config) -> Option<IpAddr> {
    ensure_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8));
    if let Some(proxy) = config.proxy().ok()? {
        builder = builder.no_proxy().proxy(proxy);
    } else if cfg!(target_os = "windows") {
        builder = builder.no_proxy();
    }
    let mut response = builder
        .build()
        .ok()?
        .get("https://api.ipify.org")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if bytes.len() + chunk.len() > 64 {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    std::str::from_utf8(&bytes).ok()?.trim().parse().ok()
}

pub(super) async fn test(State(state): State<Arc<AdminState>>, Json(req): Json<Probe>) -> Response {
    let egress = &state.control.egress;
    let Ok(_guard) = egress.probing.try_lock() else {
        return error(StatusCode::TOO_MANY_REQUESTS, "正在检测出口，请稍后再试");
    };
    let config = egress.current.lock().await.clone();
    if config.version != req.expected {
        return conflict();
    }
    let start = Instant::now();
    let result = probe(&config).await;
    if egress.current.lock().await.version != config.version {
        return conflict();
    }
    match result {
        Some(ip) => {
            Json(json!({"ip":ip,"elapsed_ms":start.elapsed().as_millis(),"version":config.version}))
                .into_response()
        }
        None => error(
            StatusCode::BAD_GATEWAY,
            "出口检测失败，请检查代理地址、认证和检测服务可用性",
        ),
    }
}
