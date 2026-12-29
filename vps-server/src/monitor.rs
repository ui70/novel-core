//! Host samples, gathered by a background worker rather than dashboard requests.
use std::path::Path;
use std::time::Instant;

use serde_json::{json, Value};
use sysinfo::{Networks, System, MINIMUM_CPU_UPDATE_INTERVAL};

#[derive(Default)]
pub struct Monitor {
    system: System,
    networks: Networks,
    last_sample: Option<Instant>,
}

impl Monitor {
    /// CPU and network rates need two samples. Unknown values stay null so the
    /// UI can distinguish an unavailable counter from an idle machine.
    pub fn sample(&mut self, dir: &Path) -> Value {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.networks.refresh(true);
        let now = Instant::now();
        let elapsed = self.last_sample.replace(now).map(|t| now.duration_since(t));
        let cpu = self.system.global_cpu_usage();
        let cpu_valid = elapsed.is_some_and(|d| d >= MINIMUM_CPU_UPDATE_INTERVAL)
            && !self.system.cpus().is_empty()
            && cpu.is_finite();
        let total = self.system.total_memory();

        // Count interfaces, not requests. Exclude the local Caddy/SSH hop.
        let mut present = false;
        let (mut rx, mut tx, mut rx_delta, mut tx_delta) = (0u64, 0u64, 0u64, 0u64);
        for (name, counters) in &self.networks {
            if name == "lo" || name == "lo0" || name.starts_with("Loopback ") {
                continue;
            }
            present = true;
            rx = rx.saturating_add(counters.total_received());
            tx = tx.saturating_add(counters.total_transmitted());
            rx_delta = rx_delta.saturating_add(counters.received());
            tx_delta = tx_delta.saturating_add(counters.transmitted());
        }
        let rate = |delta: u64| {
            elapsed
                .filter(|d| present && !d.is_zero())
                .map(|d| (delta as f64 / d.as_secs_f64()).round() as u64)
        };
        json!({
            "cpu_percent": cpu_valid.then_some(cpu.clamp(0.0, 100.0)),
            "memory_total": (total > 0).then_some(total),
            "memory_used": (total > 0).then(|| self.system.used_memory()),
            "disk_free": fs2::available_space(dir).ok(),
            "disk_total": fs2::total_space(dir).ok(),
            "rx_bytes": present.then_some(rx),
            "tx_bytes": present.then_some(tx),
            "rx_bps": rate(rx_delta),
            "tx_bps": rate(tx_delta),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_volume_and_waits_for_a_real_rate_sample() {
        let mut monitor = Monitor::default();
        let dir = std::env::temp_dir();
        let first = monitor.sample(&dir);
        assert!(first["cpu_percent"].is_null());
        assert!(first["rx_bps"].is_null());
        assert!(first["tx_bps"].is_null());
        assert_eq!(first["disk_total"], fs2::total_space(&dir).unwrap());
        std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
        let second = monitor.sample(&dir);
        if let Some(cpu) = second["cpu_percent"].as_f64() {
            assert!((0.0..=100.0).contains(&cpu));
        }
        if second["rx_bytes"].is_number() {
            assert!(second["rx_bps"].is_number());
            assert!(second["tx_bps"].is_number());
        }
    }
}
