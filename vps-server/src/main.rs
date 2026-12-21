use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fqapi_core::config::Config;
use fqapi_core::device::DevicePool;
use fqapi_core::endpoints::{Ctx, Server};
use fqapi_core::filter::FilterManager;
use fqapi_core::sign::Manager;
use fqapi_core::upstream::UpstreamClient;
use tokio_util::sync::CancellationToken;

use vps_server::app;
use vps_server::config::ServerConfig;

struct StderrLogger {
    max_level: log::LevelFilter,
}

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &log::Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(
            stderr,
            "[{secs}] {:<5} {}: {}",
            record.level(),
            record.target(),
            record.args()
        );
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
    }
}

fn parse_level_filter(level: &str) -> log::LevelFilter {
    match level.to_ascii_lowercase().as_str() {
        "error" => log::LevelFilter::Error,
        "warn" => log::LevelFilter::Warn,
        "debug" => log::LevelFilter::Debug,
        "trace" => log::LevelFilter::Trace,
        _ => log::LevelFilter::Info,
    }
}

fn install_logger(level: &str) {
    let max_level = parse_level_filter(level);
    let logger = Box::leak(Box::new(StderrLogger { max_level }));
    if log::set_logger(logger).is_ok() {
        log::set_max_level(max_level);
    }
}

async fn wait_for_shutdown_signal(shutdown: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm =
            signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                log::info!("received SIGINT, initiating graceful shutdown");
            }
            _ = sigterm.recv() => {
                log::info!("received SIGTERM, initiating graceful shutdown");
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        log::info!("received Ctrl-C, initiating graceful shutdown");
    }

    shutdown.cancel();
}

async fn run() -> Result<(), String> {
    let server_cfg = ServerConfig::from_env()?;
    install_logger(&server_cfg.log_level);

    if !server_cfg.bind_addr.ip().is_loopback() {
        log::warn!(
            "NOVEL_CORE_BIND={} is NOT loopback; prefer binding 127.0.0.1 behind a TLS reverse proxy (Caddy)",
            server_cfg.bind_addr
        );
    }

    if let Some(pool_key) = server_cfg.device_pool_key.as_ref() {
        fqapi_core::device::pool_crypto::provision_pool_key(pool_key.to_vec())?;
    }

    let core_cfg = if server_cfg.config_path.exists() {
        Config::load(&server_cfg.config_path.to_string_lossy())?
    } else {
        log::info!(
            "config file {} not found; using defaults",
            server_cfg.config_path.display()
        );
        Config::default()
    };

    if core_cfg.network_proxy.enabled {
        log::warn!(
            "config.json enables network_proxy, which is not applied in VPS server mode; configure outbound routing at the OS level if needed"
        );
    }

    fqapi_core::device::register::set_upstream_identity(core_cfg.upstream.clone());

    let src_dir = server_cfg.data_dir.join("src");
    std::fs::create_dir_all(&src_dir)
        .map_err(|e| format!("create src dir {}: {e}", src_dir.display()))?;
    if let Some(parent) = server_cfg.pool_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create pool parent dir {}: {e}", parent.display()))?;
    }

    let pool = DevicePool::for_runtime(&server_cfg.pool_path).await?;
    let signer = Manager::new();
    let up = Arc::new(UpstreamClient::new(pool.clone(), signer)?);
    let filters = Arc::new(FilterManager::load_with_base(
        &server_cfg.filter_path.to_string_lossy(),
        &server_cfg.data_dir.to_string_lossy(),
    )?);

    let ctx = Arc::new(Ctx {
        up,
        pool: pool.clone(),
        cfg: Arc::new(core_cfg),
        src_dir: src_dir.to_string_lossy().into_owned(),
        filters,
    });
    let server = Arc::new(Server::new(ctx));

    let shutdown = CancellationToken::new();
    let bind_addr = server_cfg.bind_addr;
    let allow_device_writes = server_cfg.allow_device_writes;
    let allow_account_routes = server_cfg.allow_account_routes;
    let trust_proxy_headers = server_cfg.trust_proxy_headers;

    let router = app::build_router(server, server_cfg, shutdown.clone());
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind {bind_addr}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;

    log::info!(
        "novel-core-server listening on {local_addr} (trust_proxy_headers={trust_proxy_headers}, allow_device_writes={allow_device_writes}, allow_account_routes={allow_account_routes})"
    );

    let serve_result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(wait_for_shutdown_signal(shutdown))
    .await
    .map_err(|e| format!("server error: {e}"));

    pool.retire().await;
    log::info!("novel-core-server stopped cleanly");
    serve_result
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("fatal: {err}");
        std::process::exit(1);
    }
}
