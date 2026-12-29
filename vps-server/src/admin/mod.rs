//! Separate loopback listener. No client authentication, dispatch, or business kill switch
//! is inherited by this router.
mod alerts;
pub(crate) mod analytics;
mod auth;
mod backup;
pub(crate) mod cache;
mod control;
mod egress;
mod host;
mod jobs;
mod maintenance;
mod operations;
mod pool_files;
mod pool_storage;
mod pools;
mod recovery;
mod reports;
mod stability;
mod updates;
pub(crate) mod upstream;
use backup::transfer;
pub use control::Control;
pub use egress::has_config as has_egress_config;

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;
use zeroize::Zeroizing;

use crate::app::AppState;
use crate::auth::unix_now_secs;
use crate::config::parse_bool;

pub use auth::hash_stdin;

pub struct AdminConfig {
    pub bind: SocketAddr,
    hash: Zeroizing<String>,
    secure: bool,
    trust_real_ip: bool,
}

impl AdminConfig {
    pub fn from_env() -> Result<Option<Self>, String> {
        let config = Self::from_lookup(|key| std::env::var(key).ok())?;
        if config.is_some() && !cfg!(admin_web) {
            return Err("admin assets missing; build vps-server/web before cargo build".into());
        }
        Ok(config)
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Option<Self>, String> {
        let Some(addr) = get("NOVEL_CORE_ADMIN_BIND").filter(|s| !s.trim().is_empty()) else {
            return Ok(None);
        };
        let bind = addr
            .parse::<SocketAddr>()
            .ok()
            .filter(|a| a.ip() == Ipv4Addr::LOCALHOST && a.port() != 0)
            .ok_or("NOVEL_CORE_ADMIN_BIND must be 127.0.0.1:<port>")?;
        let hash = Zeroizing::new(
            get("NOVEL_CORE_ADMIN_PASSWORD_HASH")
                .ok_or("NOVEL_CORE_ADMIN_PASSWORD_HASH required when admin is enabled")?,
        );
        auth::validate_hash(&hash)?;
        let name = "NOVEL_CORE_ADMIN_SECURE_COOKIE";
        let secure = parse_bool(name, get(name), true)?;
        let name = "NOVEL_CORE_ADMIN_TRUST_REAL_IP";
        let trust_real_ip = parse_bool(name, get(name), false)?;
        Ok(Some(Self {
            bind,
            hash,
            secure,
            trust_real_ip,
        }))
    }
}

struct AdminState {
    app: AppState,
    auth: auth::Auth,
    started: Instant,
    control: Arc<Control>,
    switch: tokio::sync::Mutex<()>,
    update_check: updates::UpdateCheck,
    diagnostic: tokio::sync::Mutex<()>,
    recovery: recovery::Previews,
    storage: pool_storage::Storage,
}

pub fn router(app: AppState, config: AdminConfig) -> Result<Router, String> {
    let state = Arc::new(AdminState {
        control: app
            .control
            .clone()
            .expect("management storage initialized before routing"),
        auth: auth::Auth::open(
            &app.config.data_dir,
            config.hash,
            config.secure,
            config.trust_real_ip,
        )?,
        app,
        update_check: updates::UpdateCheck::from_env(),
        diagnostic: tokio::sync::Mutex::new(()),
        recovery: Default::default(),
        storage: Default::default(),
        started: Instant::now(),
        switch: tokio::sync::Mutex::new(()),
    });
    let router = Router::new()
        .route("/api/dashboard", get(dashboard))
        .route(
            "/api/reports/daily",
            get(reports::preview).post(reports::configure),
        )
        .route("/api/reports/daily/send", post(reports::send))
        .route("/api/drain", post(stability::drain))
        .route("/api/availability", get(stability::availability))
        .route("/api/rankings", get(stability::rankings))
        .route("/api/resources", get(host::history))
        .route("/api/pools", get(pools::list))
        .route("/api/pools/storage", get(pool_storage::list))
        .route("/api/pools/storage/protect", post(pool_storage::protect))
        .route("/api/pools/storage/preview", post(pool_storage::preview))
        .route("/api/pools/storage/clean", post(pool_storage::clean))
        .route("/api/pools/history", get(pools::history))
        .route("/api/pools/events", get(pools::events))
        .route("/api/pools/diagnostics", post(pools::diagnostics))
        .route("/api/jobs", get(jobs::history))
        .route("/api/jobs/run", post(jobs::run))
        .route("/api/diagnostics/report", post(maintenance::report))
        .route("/api/disabled", post(set_disabled))
        .route("/api/instances", get(operations::instances))
        .route("/api/history", get(operations::history))
        .route("/api/history.csv", get(maintenance::export))
        .route(
            "/api/backups",
            get(maintenance::backups).post(maintenance::backup_now),
        )
        .route("/api/diagnostics", post(maintenance::diagnostics))
        .route("/api/backups/retention", post(transfer::retention))
        .route("/api/backups/remote/list", post(transfer::list))
        .route("/api/backups/remote/upload", post(transfer::upload))
        .route("/api/backups/remote/download", post(transfer::download))
        .route("/api/backups/export", post(transfer::export))
        .route("/api/backups/import", post(transfer::import))
        .route("/api/backups/preview", post(recovery::preview))
        .route("/api/backups/restore", post(recovery::restore))
        .route("/api/restarts", get(operations::restarts))
        .route("/api/updates", post(updates::check))
        .route("/api/security", get(auth::security))
        .route("/api/security/unban", post(auth::unban))
        .route("/api/security/revoke", post(auth::revoke))
        .route("/api/security/password", post(auth::password))
        .route("/api/security/totp/start", post(auth::start_totp))
        .route("/api/security/totp/enable", post(auth::enable_totp))
        .route("/api/security/totp/disable", post(auth::disable_totp))
        .route("/api/policy", post(operations::policy))
        .route("/api/settings", post(operations::settings))
        .route("/api/egress", get(egress::read).post(egress::save))
        .route("/api/egress/test", post(egress::test))
        .route("/api/settings/versions", get(operations::versions))
        .route("/api/settings/rollback", post(operations::rollback))
        .route("/api/logs", get(operations::logs))
        .route("/api/logs/stream", get(analytics::stream))
        .route("/api/analytics", get(analytics::summary))
        .route("/api/traffic", get(operations::traffic))
        .route("/api/alerts", get(operations::alerts))
        .route("/api/alerts/test", post(operations::test_alert))
        .route("/api/alerts/deliveries", get(operations::deliveries))
        .route("/api/cache/preview", post(operations::preview))
        .route("/api/cache/clean", post(operations::clean))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_login))
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .with_state(state);
    #[cfg(admin_web)]
    let router = router
        .route(
            "/",
            get(async || axum::response::Html(include_str!("../../web/dist/index.html"))),
        )
        .route(
            "/manifest.webmanifest",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "application/manifest+json")],
                    &include_bytes!("../../web/dist/manifest.webmanifest")[..],
                )
            }),
        )
        .route(
            "/sw.js",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    &include_bytes!("../../web/dist/sw.js")[..],
                )
            }),
        )
        .route(
            "/icon-192.png",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    &include_bytes!("../../web/dist/icon-192.png")[..],
                )
            }),
        )
        .route(
            "/icon-512.png",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "image/png")],
                    &include_bytes!("../../web/dist/icon-512.png")[..],
                )
            }),
        )
        .route(
            "/app.css",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../web/dist/app.css"),
                )
            }),
        )
        .route(
            "/app.js",
            get(async || {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../web/dist/app.js"),
                )
            }),
        );
    Ok(router
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn(protect)))
}

fn error(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

// Strict cookies plus a non-simple request header (no CORS support). Also reject
// cross-origin browser requests, including those between sibling subdomains.
async fn protect(req: Request, next: Next) -> Response {
    let h = req.headers();
    let expected = if req.uri().path() == "/api/backups/import" {
        "application/octet-stream"
    } else {
        "application/json"
    };
    let bad_post = req.method() == Method::POST
        && (!h.get("x-admin-request").is_some_and(|v| v == "1")
            || !h
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .eq_ignore_ascii_case(expected)
                })
            || h.get("sec-fetch-site").is_some_and(|v| v != "same-origin")
            || h.get(header::ORIGIN).is_some_and(|origin| {
                let origin = origin.to_str().unwrap_or("");
                let host = h
                    .get(header::HOST)
                    .and_then(|s| s.to_str().ok())
                    .unwrap_or("");
                host.is_empty()
                    || !(origin.strip_prefix("https://") == Some(host)
                        || origin.strip_prefix("http://") == Some(host))
            }));
    let mut response = if bad_post {
        error(StatusCode::FORBIDDEN, "请从管理面板发起操作")
    } else {
        next.run(req).await
    };
    let h = response.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; manifest-src 'self'; worker-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'"
    ));
    response
}

async fn require_login(State(state): State<Arc<AdminState>>, req: Request, next: Next) -> Response {
    if !state.auth.authorize(req.headers(), false) {
        return error(StatusCode::UNAUTHORIZED, "请登录管理面板");
    }
    next.run(req).await
}
async fn dashboard(State(state): State<Arc<AdminState>>) -> Response {
    let app = &state.app;
    let control = &state.control;
    let (cfg, settings_version) = control.versioned_settings();
    let cache = control.cache.read(&app.config.data_dir);
    let mut instances = app.instances.snapshot().await;
    for row in &mut instances {
        let policy = row["key"]
            .as_str()
            .and_then(|key| control.store.policy(key));
        row["banned"] = json!(policy.as_ref().is_some_and(|p| p.banned));
        row["note"] = json!(policy.map(|p| p.note).unwrap_or_default());
    }
    let file_disabled = app.config.data_dir.join("DISABLED").exists();
    let system = control
        .system
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    use std::sync::atomic::Ordering;
    Json(json!({
        "version": updates::current_version(),
        "updates_enabled":state.update_check.enabled(),
        "warnings":alerts::active(control),
        "uptime_secs": state.started.elapsed().as_secs(),
        "now": unix_now_secs(),
        "disabled": app.config.disabled || file_disabled,
        "env_disabled": app.config.disabled,
        "file_disabled": file_disabled,
        "system":system,
        "admission":control.admission.snapshot(),
        "concurrent":control.concurrent.load(Ordering::Relaxed),
        "telegram":control.alerts.is_some(),
        "storage_error":control.storage_error.load(Ordering::Relaxed),
        "settings":cfg.as_ref(),
        "settings_version":settings_version,
        "defaults":control::Settings::from(app.config.as_ref()),
        "config": {
            "max_instances":cfg.max_instances,
            "rate_limit_rps":cfg.rate_limit_rps,
            "rate_limit_burst":cfg.rate_limit_burst,
            "global_rate_limit_rps":cfg.global_rate_limit_rps,
            "global_rate_limit_burst":cfg.global_rate_limit_burst,
            "request_timeout_secs":cfg.request_timeout_secs,
            "allow_device_writes":app.config.allow_device_writes,
            "allow_account_routes":app.config.allow_account_routes,
            "log_level":cfg.log_level,
        },
        "instances": instances,
        "metrics": app.metrics.snapshot(),
        "cache": cache.as_ref(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct Switch {
    disabled: bool,
}

async fn set_disabled(State(state): State<Arc<AdminState>>, Json(body): Json<Switch>) -> Response {
    let cfg = &state.app.config;
    if cfg.disabled {
        return error(StatusCode::CONFLICT, "环境变量已停用服务，请修改配置并重启");
    }
    let _guard = state.switch.lock().await;
    let path = cfg.data_dir.join("DISABLED");
    let result = if body.disabled {
        tokio::fs::File::create_new(&path).await.map(|_| ())
    } else {
        tokio::fs::remove_file(&path).await
    };
    if let Err(e) = result {
        let expected = if body.disabled {
            std::io::ErrorKind::AlreadyExists
        } else {
            std::io::ErrorKind::NotFound
        };
        if e.kind() != expected {
            log::error!("admin failed to set disabled={}: {e}", body.disabled);
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "无法更改停用文件，请检查服务日志",
            );
        }
    }
    if cfg.is_disabled() != body.disabled {
        return error(StatusCode::CONFLICT, "服务状态已变化，请刷新后重试");
    }
    state.control.observe(&state.app, false).await;
    log::info!("admin set disabled={}", body.disabled);
    state
        .control
        .audit("业务开关", if body.disabled { "停用" } else { "恢复" })
        .await;
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests;
