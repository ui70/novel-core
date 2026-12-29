use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use zeroize::Zeroizing;

pub const DEFAULT_BIND: &str = "127.0.0.1:18921";
pub const DEFAULT_DATA_DIR: &str = "/var/lib/novel-core";
pub const DEFAULT_TIMESTAMP_SKEW_SECS: u64 = 300;
pub const DEFAULT_RATE_LIMIT_RPS: u32 = 10;
pub const DEFAULT_RATE_LIMIT_BURST: u32 = 30;
pub const DEFAULT_GLOBAL_RATE_LIMIT_RPS: u32 = 100;
pub const DEFAULT_GLOBAL_RATE_LIMIT_BURST: u32 = 200;
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 25;
pub const DEFAULT_MAX_INSTANCES: usize = 128;
pub const MIN_HMAC_SECRET_LEN: usize = 16;

#[derive(Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub hmac_secret: Zeroizing<String>,
    pub hmac_secret_prev: Option<Zeroizing<String>>,
    pub device_pool_key: Option<Zeroizing<[u8; 32]>>,
    pub data_dir: PathBuf,
    /// Process-wide core config (upstream identity etc.), shared by every
    /// instance. Per-instance state lives under
    /// `data_dir/instances/<sha256(instance)[..32]>/` and is not overridable:
    /// a shared pool/filter path would break instance isolation.
    pub config_path: PathBuf,
    pub max_instances: usize,
    /// Kill switch from the environment. The `data_dir/DISABLED` file is the
    /// no-restart variant; see `is_disabled`.
    pub disabled: bool,
    pub timestamp_skew_secs: u64,
    pub rate_limit_rps: u32,
    pub rate_limit_burst: u32,
    pub global_rate_limit_rps: u32,
    pub global_rate_limit_burst: u32,
    pub request_timeout_secs: u64,
    pub trust_proxy_headers: bool,
    pub allow_device_writes: bool,
    pub allow_account_routes: bool,
    pub log_level: String,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind_addr", &self.bind_addr)
            .field("hmac_secret", &"[REDACTED]")
            .field(
                "hmac_secret_prev",
                &self.hmac_secret_prev.as_ref().map(|_| "[REDACTED]"),
            )
            .field(
                "device_pool_key",
                &self.device_pool_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("data_dir", &self.data_dir)
            .field("config_path", &self.config_path)
            .field("max_instances", &self.max_instances)
            .field("disabled", &self.disabled)
            .field("timestamp_skew_secs", &self.timestamp_skew_secs)
            .field("rate_limit_rps", &self.rate_limit_rps)
            .field("rate_limit_burst", &self.rate_limit_burst)
            .field("global_rate_limit_rps", &self.global_rate_limit_rps)
            .field("global_rate_limit_burst", &self.global_rate_limit_burst)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("trust_proxy_headers", &self.trust_proxy_headers)
            .field("allow_device_writes", &self.allow_device_writes)
            .field("allow_account_routes", &self.allow_account_routes)
            .field("log_level", &self.log_level)
            .finish()
    }
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok(), cfg!(target_os = "linux"))
    }

    pub fn from_lookup<F>(get: F, require_pool_key: bool) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let bind_raw = non_empty(get("NOVEL_CORE_BIND")).unwrap_or_else(|| DEFAULT_BIND.into());
        let bind_addr: SocketAddr = bind_raw
            .parse()
            .map_err(|e| format!("invalid NOVEL_CORE_BIND '{bind_raw}': {e}"))?;

        let hmac_secret_raw = get("NOVEL_CORE_HMAC_SECRET")
            .ok_or_else(|| "NOVEL_CORE_HMAC_SECRET is required".to_string())?;
        if hmac_secret_raw.len() < MIN_HMAC_SECRET_LEN {
            return Err(format!(
                "NOVEL_CORE_HMAC_SECRET must be at least {MIN_HMAC_SECRET_LEN} bytes"
            ));
        }
        let hmac_secret = Zeroizing::new(hmac_secret_raw);

        let hmac_secret_prev = match get("NOVEL_CORE_HMAC_SECRET_PREV") {
            Some(prev) if !prev.is_empty() => {
                if prev.len() < MIN_HMAC_SECRET_LEN {
                    return Err(format!(
                        "NOVEL_CORE_HMAC_SECRET_PREV must be at least {MIN_HMAC_SECRET_LEN} bytes"
                    ));
                }
                Some(Zeroizing::new(prev))
            }
            _ => None,
        };

        let device_pool_key =
            parse_device_pool_key(get("NOVEL_CORE_DEVICE_POOL_KEY"), require_pool_key)?;

        let data_dir = PathBuf::from(
            non_empty(get("NOVEL_CORE_DATA_DIR")).unwrap_or_else(|| DEFAULT_DATA_DIR.into()),
        );
        let config_path = non_empty(get("NOVEL_CORE_CONFIG_PATH"))
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("config").join("config.json"));
        // Legacy shared-path overrides are rejected rather than ignored:
        // each install instance owns instances/<hash>/config/{device_pool,
        // filter}.json, and silently honouring (or dropping) a shared path
        // would mix upstream identities/personal data across installs.
        for legacy in ["NOVEL_CORE_FILTER_PATH", "NOVEL_CORE_POOL_PATH"] {
            if non_empty(get(legacy)).is_some() {
                return Err(format!(
                    "{legacy} is no longer supported: device pool and filter                      paths are per-instance under NOVEL_CORE_DATA_DIR/instances/"
                ));
            }
        }
        let max_instances = parse_positive_u64(
            "NOVEL_CORE_MAX_INSTANCES",
            get("NOVEL_CORE_MAX_INSTANCES"),
            DEFAULT_MAX_INSTANCES as u64,
        )? as usize;
        let disabled = parse_bool("NOVEL_CORE_DISABLED", get("NOVEL_CORE_DISABLED"), false)?;

        let timestamp_skew_secs = parse_positive_u64(
            "NOVEL_CORE_TIMESTAMP_SKEW_SECS",
            get("NOVEL_CORE_TIMESTAMP_SKEW_SECS"),
            DEFAULT_TIMESTAMP_SKEW_SECS,
        )?;
        let rate_limit_rps = parse_positive_u32(
            "NOVEL_CORE_RATE_LIMIT_RPS",
            get("NOVEL_CORE_RATE_LIMIT_RPS"),
            DEFAULT_RATE_LIMIT_RPS,
        )?;
        let rate_limit_burst = parse_positive_u32(
            "NOVEL_CORE_RATE_LIMIT_BURST",
            get("NOVEL_CORE_RATE_LIMIT_BURST"),
            DEFAULT_RATE_LIMIT_BURST,
        )?;
        let global_rate_limit_rps = parse_positive_u32(
            "NOVEL_CORE_GLOBAL_RATE_LIMIT_RPS",
            get("NOVEL_CORE_GLOBAL_RATE_LIMIT_RPS"),
            DEFAULT_GLOBAL_RATE_LIMIT_RPS,
        )?;
        let global_rate_limit_burst = parse_positive_u32(
            "NOVEL_CORE_GLOBAL_RATE_LIMIT_BURST",
            get("NOVEL_CORE_GLOBAL_RATE_LIMIT_BURST"),
            DEFAULT_GLOBAL_RATE_LIMIT_BURST,
        )?;
        let request_timeout_secs = parse_positive_u64(
            "NOVEL_CORE_REQUEST_TIMEOUT_SECS",
            get("NOVEL_CORE_REQUEST_TIMEOUT_SECS"),
            DEFAULT_REQUEST_TIMEOUT_SECS,
        )?;

        let trust_proxy_headers = parse_bool(
            "NOVEL_CORE_TRUST_PROXY_HEADERS",
            get("NOVEL_CORE_TRUST_PROXY_HEADERS"),
            true,
        )?;
        let allow_device_writes = parse_bool(
            "NOVEL_CORE_ALLOW_DEVICE_WRITES",
            get("NOVEL_CORE_ALLOW_DEVICE_WRITES"),
            false,
        )?;
        let allow_account_routes = parse_bool(
            "NOVEL_CORE_ALLOW_ACCOUNT_ROUTES",
            get("NOVEL_CORE_ALLOW_ACCOUNT_ROUTES"),
            false,
        )?;

        let log_level = non_empty(get("NOVEL_CORE_LOG_LEVEL"))
            .unwrap_or_else(|| "info".to_string())
            .to_ascii_lowercase();
        match log_level.as_str() {
            "error" | "warn" | "info" | "debug" | "trace" => {}
            _ => {
                return Err(format!(
                    "invalid NOVEL_CORE_LOG_LEVEL '{log_level}': expected error|warn|info|debug|trace"
                ));
            }
        }

        Ok(ServerConfig {
            bind_addr,
            hmac_secret,
            hmac_secret_prev,
            device_pool_key,
            data_dir,
            config_path,
            max_instances,
            disabled,
            timestamp_skew_secs,
            rate_limit_rps,
            rate_limit_burst,
            global_rate_limit_rps,
            global_rate_limit_burst,
            request_timeout_secs,
            trust_proxy_headers,
            allow_device_writes,
            allow_account_routes,
            log_level,
        })
    }

    /// Kill switch, checked on every request: `NOVEL_CORE_DISABLED=true`
    /// (needs a restart to change) or the file `$NOVEL_CORE_DATA_DIR/DISABLED`
    /// existing (`touch` to stop, `rm` to resume, no restart either way).
    /// While disabled every route — `/healthz` included — returns 503 so
    /// clients automatically fall back to their local core.
    pub fn is_disabled(&self) -> bool {
        self.disabled || self.data_dir.join("DISABLED").exists()
    }

    /// Convenience builder for tests with deterministic defaults.
    pub fn for_test(hmac_secret: impl Into<String>) -> Self {
        let data_dir = PathBuf::from("/tmp/novel-core-test");
        ServerConfig {
            bind_addr: DEFAULT_BIND.parse().unwrap(),
            hmac_secret: Zeroizing::new(hmac_secret.into()),
            hmac_secret_prev: None,
            device_pool_key: None,
            config_path: data_dir.join("config").join("config.json"),
            max_instances: DEFAULT_MAX_INSTANCES,
            disabled: false,
            data_dir,
            timestamp_skew_secs: DEFAULT_TIMESTAMP_SKEW_SECS,
            rate_limit_rps: DEFAULT_RATE_LIMIT_RPS,
            rate_limit_burst: DEFAULT_RATE_LIMIT_BURST,
            global_rate_limit_rps: DEFAULT_GLOBAL_RATE_LIMIT_RPS,
            global_rate_limit_burst: DEFAULT_GLOBAL_RATE_LIMIT_BURST,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            trust_proxy_headers: true,
            allow_device_writes: false,
            allow_account_routes: false,
            log_level: "info".to_string(),
        }
    }
}

fn non_empty(val: Option<String>) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn parse_device_pool_key(
    raw: Option<String>,
    required: bool,
) -> Result<Option<Zeroizing<[u8; 32]>>, String> {
    let Some(val) = non_empty(raw) else {
        if required {
            return Err(
                "NOVEL_CORE_DEVICE_POOL_KEY is required on Linux (64 hex chars = 32 bytes)"
                    .to_string(),
            );
        }
        return Ok(None);
    };
    if val.len() != 64 {
        return Err(format!(
            "NOVEL_CORE_DEVICE_POOL_KEY must be exactly 64 hex chars (32 bytes), got {} chars",
            val.len()
        ));
    }
    let decoded = hex::decode(&val)
        .map_err(|_| "NOVEL_CORE_DEVICE_POOL_KEY must be valid hex".to_string())?;
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&decoded);
    Ok(Some(Zeroizing::new(arr)))
}

fn parse_positive_u64(name: &str, raw: Option<String>, default: u64) -> Result<u64, String> {
    let Some(val) = non_empty(raw) else {
        return Ok(default);
    };
    let parsed: u64 = val
        .parse()
        .map_err(|e| format!("invalid {name} '{val}': {e}"))?;
    if parsed == 0 {
        return Err(format!("{name} must be >= 1"));
    }
    Ok(parsed)
}

fn parse_positive_u32(name: &str, raw: Option<String>, default: u32) -> Result<u32, String> {
    let Some(val) = non_empty(raw) else {
        return Ok(default);
    };
    let parsed: u32 = val
        .parse()
        .map_err(|e| format!("invalid {name} '{val}': {e}"))?;
    if parsed == 0 {
        return Err(format!("{name} must be >= 1"));
    }
    Ok(parsed)
}

pub(crate) fn parse_bool(name: &str, raw: Option<String>, default: bool) -> Result<bool, String> {
    let Some(val) = non_empty(raw) else {
        return Ok(default);
    };
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "invalid {name} '{val}': expected true|false|1|0|yes|no"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[test]
    fn requires_hmac_secret_of_at_least_16_bytes() {
        let err = ServerConfig::from_lookup(lookup_from(&[]), false).unwrap_err();
        assert!(err.contains("NOVEL_CORE_HMAC_SECRET"));

        let err = ServerConfig::from_lookup(
            lookup_from(&[("NOVEL_CORE_HMAC_SECRET", "short-15-bytes!")]),
            false,
        )
        .unwrap_err();
        assert!(err.contains("16"));

        let cfg = ServerConfig::from_lookup(
            lookup_from(&[("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef")]),
            false,
        )
        .unwrap();
        assert_eq!(cfg.bind_addr, "127.0.0.1:18921".parse().unwrap());
        assert!(!cfg.allow_device_writes);
        assert!(!cfg.allow_account_routes);
        assert!(cfg.trust_proxy_headers);
    }

    #[test]
    fn enforces_device_pool_key_when_required() {
        let err = ServerConfig::from_lookup(
            lookup_from(&[("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef")]),
            true,
        )
        .unwrap_err();
        assert!(err.contains("NOVEL_CORE_DEVICE_POOL_KEY"));

        let err = ServerConfig::from_lookup(
            lookup_from(&[
                ("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef"),
                ("NOVEL_CORE_DEVICE_POOL_KEY", "not-hex"),
            ]),
            true,
        )
        .unwrap_err();
        assert!(err.contains("64 hex"));

        let key_hex = "ab".repeat(32);
        let cfg = ServerConfig::from_lookup(
            lookup_from(&[
                ("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef"),
                ("NOVEL_CORE_DEVICE_POOL_KEY", &key_hex),
            ]),
            true,
        )
        .unwrap();
        assert_eq!(*cfg.device_pool_key.unwrap(), [0xab; 32]);
    }

    #[test]
    fn instance_cap_and_kill_switch_env() {
        let cfg = ServerConfig::from_lookup(
            lookup_from(&[("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef")]),
            false,
        )
        .unwrap();
        assert_eq!(cfg.max_instances, DEFAULT_MAX_INSTANCES);
        assert!(!cfg.disabled);

        let cfg = ServerConfig::from_lookup(
            lookup_from(&[
                ("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef"),
                ("NOVEL_CORE_MAX_INSTANCES", "7"),
                ("NOVEL_CORE_DISABLED", "true"),
            ]),
            false,
        )
        .unwrap();
        assert_eq!(cfg.max_instances, 7);
        assert!(cfg.disabled);
        assert!(cfg.is_disabled());

        let err = ServerConfig::from_lookup(
            lookup_from(&[
                ("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef"),
                ("NOVEL_CORE_MAX_INSTANCES", "0"),
            ]),
            false,
        )
        .unwrap_err();
        assert!(err.contains("NOVEL_CORE_MAX_INSTANCES"));
    }

    #[test]
    fn legacy_shared_pool_and_filter_paths_are_rejected() {
        for legacy in ["NOVEL_CORE_POOL_PATH", "NOVEL_CORE_FILTER_PATH"] {
            let err = ServerConfig::from_lookup(
                lookup_from(&[
                    ("NOVEL_CORE_HMAC_SECRET", "0123456789abcdef"),
                    (legacy, "/tmp/shared.json"),
                ]),
                false,
            )
            .unwrap_err();
            assert!(err.contains(legacy), "{err}");
            assert!(err.contains("per-instance"), "{err}");
        }
    }

    #[test]
    fn disabled_file_toggles_without_restart() {
        let dir = std::env::temp_dir().join(format!("vps-config-disabled-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = ServerConfig::for_test("0123456789abcdef");
        cfg.data_dir = dir.clone();
        assert!(!cfg.is_disabled());
        std::fs::write(dir.join("DISABLED"), b"").unwrap();
        assert!(cfg.is_disabled());
        std::fs::remove_file(dir.join("DISABLED")).unwrap();
        assert!(!cfg.is_disabled());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn debug_redacts_all_secrets() {
        let key_hex = "cd".repeat(32);
        let cfg = ServerConfig::from_lookup(
            lookup_from(&[
                ("NOVEL_CORE_HMAC_SECRET", "super-secret-primary-value"),
                ("NOVEL_CORE_HMAC_SECRET_PREV", "super-secret-previous-val"),
                ("NOVEL_CORE_DEVICE_POOL_KEY", &key_hex),
            ]),
            true,
        )
        .unwrap();
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-primary-value"));
        assert!(!dbg.contains("super-secret-previous-val"));
        assert!(!dbg.contains(&key_hex));
        assert!(dbg.contains("[REDACTED]"));
    }
}
