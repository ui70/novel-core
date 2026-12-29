use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fqapi_core::config::Config;
use tokio_util::sync::CancellationToken;

use vps_server::config::ServerConfig;
use vps_server::instances::InstanceRegistry;
use vps_server::{admin, app};

struct StderrLogger;

impl log::Log for StderrLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::max_level()
            && (metadata.level() <= log::Level::Info
                || metadata.target().starts_with("vps_server")
                || metadata.target().starts_with("novel_core_server"))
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
    let logger = Box::leak(Box::new(StderrLogger));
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

    #[cfg(windows)]
    {
        let mut stop =
            tokio::signal::windows::ctrl_break().expect("failed to register Ctrl-Break handler");
        tokio::select! {
            _=tokio::signal::ctrl_c()=>{},
            _=stop.recv()=>{},
        }
        log::info!("received console signal, initiating graceful shutdown");
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
        log::info!("received Ctrl-C, initiating graceful shutdown");
    }

    shutdown.cancel();
}

async fn run() -> Result<(), String> {
    if let Some(arg) = std::env::args_os().nth(1) {
        return if arg == "--hash-password" && std::env::args_os().len() == 2 {
            admin::hash_stdin()
        } else {
            Err("usage: novel-core-server [--hash-password]".into())
        };
    }
    let admin_cfg = admin::AdminConfig::from_env()?;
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

    // Process-wide shared state (not instance crosstalk): the pool
    // encryption key provisioned above and the upstream App identity from
    // the shared config.json. Everything else — DevicePool file, src/
    // cache, filter.json — is per install instance under
    // $NOVEL_CORE_DATA_DIR/instances/<sha256(instance)[..32]>/, created
    // lazily by the registry on each instance's first request.
    fqapi_core::device::register::set_upstream_identity(core_cfg.upstream.clone());

    let instances_dir = server_cfg.data_dir.join("instances");
    std::fs::create_dir_all(&instances_dir)
        .map_err(|e| format!("create instances dir {}: {e}", instances_dir.display()))?;

    let instances = Arc::new(InstanceRegistry::for_runtime(
        server_cfg.data_dir.clone(),
        server_cfg.max_instances,
        Arc::new(core_cfg),
    ));

    let shutdown = CancellationToken::new();
    let bind_addr = server_cfg.bind_addr;
    let allow_device_writes = server_cfg.allow_device_writes;
    let allow_account_routes = server_cfg.allow_account_routes;
    let trust_proxy_headers = server_cfg.trust_proxy_headers;
    let disabled = server_cfg.is_disabled();

    let mut state = app::AppState::new(instances.clone(), server_cfg, shutdown.clone());
    // Turning off the HTTP panel must not remove previously enforced policies.
    if admin_cfg.is_some()
        || std::env::var("NOVEL_CORE_CLUSTER_BACKENDS").is_ok_and(|s| !s.is_empty())
        || std::env::var("NOVEL_CORE_HUB_URL").is_ok_and(|s| !s.is_empty())
        || state
            .config
            .data_dir
            .join("admin.sqlite3")
            .try_exists()
            .map_err(|e| e.to_string())?
    {
        state.control = Some(admin::Control::open(&state).await?);
    }
    let max_instances = state.instances.limit();
    let admin = if let Some(cfg) = admin_cfg {
        let listener = tokio::net::TcpListener::bind(cfg.bind)
            .await
            .map_err(|e| format!("bind admin {}: {e}", cfg.bind))?;
        log::info!("admin listening on {}", cfg.bind);
        Some((listener, admin::router(state.clone(), cfg)?))
    } else {
        None
    };
    let router = app::build_router_with_state(state.clone());
    let listener = tokio::net::TcpListener::bind(bind_addr)
        .await
        .map_err(|e| format!("bind {bind_addr}: {e}"))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;

    log::info!(
        "novel-core-server listening on {local_addr} (trust_proxy_headers={trust_proxy_headers}, allow_device_writes={allow_device_writes}, allow_account_routes={allow_account_routes}, max_instances={max_instances}, disabled={disabled})"
    );
    if disabled {
        log::warn!(
            "kill switch is ON (NOVEL_CORE_DISABLED or DISABLED file): all routes incl. /healthz return 503 until it is cleared"
        );
    }

    let worker = if let Some(control) = &state.control {
        Some(control.start(state.clone(), shutdown.clone()).await?)
    } else {
        None
    };
    let signal = tokio::spawn(wait_for_shutdown_signal(shutdown.clone()));
    let business = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned());
    let serve_result = if let Some((listener, router)) = admin {
        let panel = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown.clone().cancelled_owned());
        tokio::try_join!(async { business.await }, async { panel.await }).map(|_| ())
    } else {
        business.await
    };
    shutdown.cancel();
    signal.abort();
    instances.retire_all().await;
    if let (Some((run_id, worker)), Some(control)) = (worker, state.control) {
        let joined = worker
            .await
            .map_err(|e| format!("admin worker: {e}"))
            .and_then(|result| result.map_err(String::from));
        let flushed = control.store.flush().await;
        let clean = serve_result.is_ok() && joined.is_ok() && flushed.is_ok();
        let ended = control.store.end_run(run_id, clean).await;
        joined?;
        flushed?;
        ended?;
    }

    log::info!("novel-core-server stopped cleanly");
    serve_result.map_err(|e| format!("server error: {e}"))
}

#[tokio::main]
async fn main() {
    if let Err(err) = run().await {
        eprintln!("fatal: {err}");
        std::process::exit(1);
    }
}
