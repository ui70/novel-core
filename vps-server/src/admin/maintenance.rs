use super::{error, operations::History, AdminState};
use crate::auth::{is_valid_instance_id, unix_now_secs};
use axum::{
    extract::{Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::{fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub(super) async fn backups(State(state): State<Arc<AdminState>>) -> Response {
    match state.control.backups.status(&state.app).await {
        Ok(status) => Json(status).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

pub(super) async fn backup_now(State(state): State<Arc<AdminState>>) -> Response {
    match state.control.backups.run(&state.app, true).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::CONFLICT, &e),
    }
}

// Only UTC timestamps and numeric fields are emitted. Notes and other
// administrator-defined text never become spreadsheet cells.
fn csv(data: &Value) -> Option<String> {
    let mut out = String::from(
        "\u{feff}小时起点 (UTC),请求数,成功数,失败数,平均响应时间 (ms),媒体传输量 (bytes)\r\n",
    );
    for row in data["series"].as_array()? {
        let requests = row["requests"].as_u64()?;
        let errors = row["errors"].as_u64()?;
        write!(
            out,
            "{},{},{},{},{:.3},{}\r\n",
            fqapi_core::timeutil::format_unix(row["time"].as_i64()?),
            requests,
            requests.checked_sub(errors)?,
            errors,
            row["avg_ms"].as_f64()?,
            row["media_bytes"].as_u64()?
        )
        .ok()?;
    }
    Some(out)
}

pub(super) async fn export(
    State(state): State<Arc<AdminState>>,
    Query(f): Query<History>,
) -> Response {
    let key = f.key.as_deref();
    if !matches!(f.days, 1 | 7 | 30) || key.is_some_and(|k| !is_valid_instance_id(k)) {
        return error(StatusCode::BAD_REQUEST, "导出范围无效");
    }
    let data = match state.control.store.history(key, f.days).await {
        Ok(data) => data,
        Err(e) => return error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    };
    let Some(body) = csv(&data) else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "统计数据格式异常，无法导出",
        );
    };
    let scope = key.unwrap_or("global");
    let days = f.days;
    state
        .control
        .audit("统计导出", &format!("{scope} · {days} 天"))
        .await;
    (
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8".to_owned()),
            (
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"novel-core-{scope}-{days}d.csv\""),
            ),
        ],
        body,
    )
        .into_response()
}

pub(super) fn check(name: &str, status: &str, detail: &str) -> Value {
    json!({"name":name,"status":status,"detail":detail})
}

async fn probe(addr: SocketAddr) -> Option<u16> {
    // Only the configured loopback business listener, never a supplied URL.
    let mut stream = tokio::net::TcpStream::connect(addr).await.ok()?;
    stream
        .write_all(
            format!("GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).await.ok()?;
    line.split_whitespace().nth(1)?.parse().ok()
}

async fn business(state: &AdminState) -> Value {
    let cfg = &state.app.config;
    let mut addr = cfg.bind_addr;
    if addr.ip().is_unspecified() {
        addr.set_ip(if addr.is_ipv4() {
            std::net::Ipv4Addr::LOCALHOST.into()
        } else {
            std::net::Ipv6Addr::LOCALHOST.into()
        });
    }
    let label = "业务服务";
    if !addr.ip().is_loopback() {
        return check(label, "warn", "业务监听地址不是回环地址，已跳过本机探测");
    }
    let code = tokio::time::timeout(Duration::from_secs(3), probe(addr))
        .await
        .ok()
        .flatten();
    match code {
        Some(503) if state.control.admission.draining() => {
            check(label, "warn", "业务正在排空，/healthz 按预期返回 503")
        }
        Some(200) if state.control.admission.overloaded() => {
            check(label, "warn", "过载保护已触发，暂时拒绝业务请求")
        }
        Some(200) if !cfg.is_disabled() => check(label, "ok", "本机 /healthz 返回 200"),
        Some(503) if cfg.is_disabled() => {
            check(label, "warn", "业务已主动停用，/healthz 按预期返回 503")
        }
        Some(429) => check(label, "warn", "业务端口可达，健康检查触发全局限流"),
        Some(status) => check(
            label,
            "error",
            &format!("业务状态与健康检查不符，HTTP {status}"),
        ),
        None => check(label, "error", "无法在 3 秒内读取本机健康检查响应"),
    }
}

fn disk_checks(cfg: &crate::config::ServerConfig, threshold: u64) -> Vec<Value> {
    let root = &cfg.data_dir;
    let startup = match cfg.config_path.try_exists() {
        Ok(false) => check("核心配置", "ok", "未设置自定义配置文件，使用启动默认值"),
        Ok(true)
            if fqapi_core::config::Config::load(&cfg.config_path.to_string_lossy()).is_ok() =>
        {
            check("核心配置", "ok", "磁盘上的核心配置可解析")
        }
        _ => check(
            "核心配置",
            "error",
            "无法读取或解析核心配置，请在重启前检查文件",
        ),
    };
    let mut checks = vec![startup];
    checks.extend(storage_checks(root, threshold));
    checks
}

pub(super) fn storage_checks(root: &std::path::Path, threshold: u64) -> Vec<Value> {
    let storage = match fs2::available_space(root) {
        Ok(bytes) => {
            let mib = bytes / 1024 / 1024;
            let level = if bytes == 0 {
                "error"
            } else if mib < threshold {
                "warn"
            } else {
                "ok"
            };
            check("磁盘可用空间", level, &format!("数据分区剩余 {mib} MiB"))
        }
        Err(_) => check("磁盘可用空间", "error", "无法读取数据分区信息"),
    };
    let path = root.join(format!(".check-{:032x}", rand::random::<u128>()));
    let writable = match std::fs::File::create_new(&path) {
        Ok(mut file) => {
            let written = std::io::Write::write_all(&mut file, b"ok").and_then(|_| file.sync_all());
            drop(file);
            std::fs::remove_file(&path).is_ok() && written.is_ok()
        }
        Err(_) => false,
    };
    let directory = if writable && root.join("instances").read_dir().is_ok() {
        check("数据目录", "ok", "临时文件写入与清理成功，实例目录可读取")
    } else {
        check("数据目录", "error", "请检查数据目录权限和磁盘空间")
    };
    vec![storage, directory]
}

fn upstream_check(rows: &Value, now: i64) -> Value {
    let mut seen = 0;
    let mut failures = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        if matches!(row["circuit"].as_str(), Some("open" | "half_open")) {
            seen += 1;
            failures.push(format!(
                "{} 熔断中或等待探测",
                row["name"].as_str().unwrap_or("其他")
            ));
            continue;
        }
        if !row["last_seen"]
            .as_i64()
            .is_some_and(|t| (now - 900..=now).contains(&t))
        {
            continue;
        }
        seen += 1;
        if let Some(n) = row["consecutive_failures"].as_u64().filter(|n| *n > 0) {
            failures.push(format!(
                "{} 连续失败 {n} 次",
                row["name"].as_str().unwrap_or("其他")
            ));
        }
    }
    let label = "上游请求";
    if seen == 0 {
        check(label, "warn", "近 15 分钟无有效样本，未主动探测")
    } else if failures.is_empty() {
        check(
            label,
            "ok",
            &format!("近 15 分钟有 {seen} 类上游请求，最近一次均成功"),
        )
    } else {
        check(label, "warn", &failures.join("、"))
    }
}

fn cache_check(state: &AdminState, policy: &super::cache::CachePolicy) -> Value {
    let cache = state.control.cache.read(&state.app.config.data_dir);
    let (time, partial, bytes, over_instance) = cache.inspection(policy.instance_mib);
    let label = "媒体缓存";
    if time == 0 || time < unix_now_secs() - 120 {
        check(label, "warn", "等待最新扫描结果，请稍后复查")
    } else if partial {
        check(label, "warn", "缓存扫描不完整，请查看目录权限和维护记录")
    } else if over_instance || (policy.global_mib > 0 && bytes > policy.global_mib * 1024 * 1024) {
        check(
            label,
            "warn",
            "缓存超过配额，请查看维护记录，使用中的媒体将跳过清理",
        )
    } else {
        check(
            label,
            "ok",
            &format!("最近扫描共 {} MiB，未超过配额", bytes / 1024 / 1024),
        )
    }
}

async fn inspect(state: &AdminState, upstream: &Value) -> Vec<Value> {
    let settings = state.control.settings();
    let cfg = state.app.config.clone();
    let threshold = settings.cache.min_free_mib;
    let (service, files, db, backups) = tokio::join!(
        business(state),
        tokio::task::spawn_blocking(move || disk_checks(&cfg, threshold)),
        state.control.store.quick_check(),
        state.control.backups.status(&state.app)
    );
    let mut checks = vec![service];
    match files {
        Ok(rows) => checks.extend(rows),
        Err(_) => checks.push(check("本地存储", "error", "检查任务未完成")),
    }
    checks.push(if db.is_ok() {
        check("管理数据库", "ok", "SQLite quick_check 通过")
    } else {
        check(
            "管理数据库",
            "error",
            "快速一致性检查失败，请检查数据库和日志",
        )
    });
    checks.push(if state.app.instances.limit() != settings.max_instances {
        check("运行配置", "warn", "内存实例上限与配置不一致，请刷新后复查")
    } else if settings.valid() {
        check("运行配置", "ok", "配置范围有效，实例上限与运行状态一致")
    } else {
        check("运行配置", "warn", "部分启动参数超出面板允许编辑的范围")
    });
    checks.push(match backups {
        Ok(v) if v["running"] == true => check("本地备份", "ok", "正在处理快照，请稍后复查"),
        Ok(v) if !v["last_error"].is_null() => {
            check("本地备份", "error", "最近一次备份未完成，请查看备份记录")
        }
        Ok(v)
            if v["items"][0]["time"]
                .as_i64()
                .is_some_and(|t| t >= unix_now_secs() - 86400) =>
        {
            check(
                "本地备份",
                "ok",
                "最近 24 小时内已创建快照，完整性请查看维护记录",
            )
        }
        Ok(_) => check("本地备份", "warn", "最近 24 小时没有新快照"),
        Err(_) => check("本地备份", "error", "无法读取备份目录"),
    });
    checks.push(match state.control.jobs.verification_failed() {
        Some(true) => check(
            "备份完整性",
            "error",
            "最近校验失败，请查看维护记录，确认备份可读后重新校验",
        ),
        Some(false) => check("备份完整性", "ok", "上次校验通过，新增或修改后请复验"),
        None => check("备份完整性", "warn", "本次启动尚无校验结果"),
    });
    checks.push(cache_check(state, &settings.cache));
    checks.push(upstream_check(upstream, unix_now_secs()));
    checks
}

pub(super) async fn diagnostics(State(state): State<Arc<AdminState>>) -> Response {
    diagnose(state, false).await
}

pub(super) async fn report(State(state): State<Arc<AdminState>>) -> Response {
    diagnose(state, true).await
}

async fn diagnose(state: Arc<AdminState>, download: bool) -> Response {
    let Ok(_guard) = state.diagnostic.try_lock() else {
        return error(StatusCode::CONFLICT, "正在执行服务诊断");
    };
    let c = &state.control;
    let upstream = c.upstream.snapshot();
    let checks = inspect(&state, &upstream).await;
    c.audit(
        if download {
            "导出诊断报告"
        } else {
            "服务诊断"
        },
        &format!(
            "{} 项检查，{} 项异常",
            checks.len(),
            checks.iter().filter(|c| c["status"] != "ok").count()
        ),
    )
    .await;
    let time = unix_now_secs();
    if !download {
        return Json(json!({"time":time,"checks":checks})).into_response();
    }
    // Keep user-provided strings, identifiers, raw events, file paths, URLs and
    // secrets out of this portable report. Analytics uses fixed route labels.
    let cfg = c.settings();
    let host = c.system.read().unwrap_or_else(|e| e.into_inner()).clone();
    let cache = c.cache.read(&state.app.config.data_dir);
    let (scanned_at, partial, total_bytes, _) = cache.inspection(cfg.cache.instance_mib);
    let body = json!({
        "time":time, "checks":checks,
        "runtime":{"version":super::updates::current_version(), "os":std::env::consts::OS,
            "arch":std::env::consts::ARCH, "uptime_secs":state.started.elapsed().as_secs(),
            "disabled":state.app.config.is_disabled(), "telegram_configured":c.alerts.is_some()},
        "settings":{"max_instances":cfg.max_instances,"rate_limit_rps":cfg.rate_limit_rps,
            "rate_limit_burst":cfg.rate_limit_burst,"global_rate_limit_rps":cfg.global_rate_limit_rps,
            "global_rate_limit_burst":cfg.global_rate_limit_burst,"request_timeout_secs":cfg.request_timeout_secs,
            "stability":cfg.stability,"log_level":cfg.log_level,"cache":cfg.cache,"alerts":cfg.alerts},
        "admission":c.admission.snapshot(),"system":host, "cache":{"scanned_at":scanned_at, "partial":partial, "total_bytes":total_bytes},
        "active_warnings":super::alerts::active(c),
        "recent_failures":c.analytics.recent_failures(),
        "upstream":upstream, "analytics":c.analytics.snapshot(), "metrics":state.app.metrics.snapshot()
    });
    (
        [(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=novel-core-diagnostics-{time}.json"),
        )],
        Json(body),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn upstream_check_never_treats_idle_as_success() {
        let rows = json!([{"name":"小说接口","last_seen":100,"consecutive_failures":3}]);
        assert_eq!(upstream_check(&rows, 999)["status"], "warn");
        assert!(upstream_check(&rows, 999)["detail"]
            .as_str()
            .unwrap()
            .contains("失败 3 次"));
        assert!(upstream_check(&rows, 1001)["detail"]
            .as_str()
            .unwrap()
            .contains("无有效样本"));
        assert_eq!(
            upstream_check(&json!([{"last_seen":900,"consecutive_failures":0}]), 999)["status"],
            "ok"
        );
    }

    #[test]
    fn export_only_uses_time_and_numbers() {
        let history = json!({"series":[{"time":3600,"requests":9,"errors":2,"avg_ms":23.3758,"media_bytes":191,"note":"private"}]});
        let body = csv(&history).unwrap();
        assert!(body.starts_with('\u{feff}'));
        assert!(body.ends_with("1970-01-01 01:00:00,9,7,2,23.376,191\r\n"));
        assert!(!body.contains("private"));
    }
}
