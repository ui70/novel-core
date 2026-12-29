//! Request-scoped transport breaker. Counters use completion order and
//! monotonic time; in-flight calls never hold the lock over I/O.
use fqapi_core::upstream::http::observer::{Gate, Outcome, Sample, Service};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Config {
    threshold: u32,
    cooldown: Duration,
}

#[derive(Default)]
enum Phase {
    #[default]
    Closed,
    Open(Instant),
    Probing,
}

#[derive(Default)]
struct Circuit {
    phase: Phase,
    epoch: u64,
    failures: VecDeque<Instant>,
    rejected: u64,
}

impl Circuit {
    fn transition(&mut self, phase: Phase) {
        self.phase = phase;
        self.failures.clear();
        // A slow completion from before an opening, a probe, or a manual
        // reconfiguration cannot decide the current circuit's health.
        self.epoch = self.epoch.wrapping_add(1);
    }

    fn acquire(&mut self, now: Instant) -> Option<u64> {
        match self.phase {
            Phase::Closed => {}
            Phase::Open(until) if now >= until => self.transition(Phase::Probing),
            _ => {
                self.rejected = self.rejected.saturating_add(1);
                return None;
            }
        }
        Some(self.epoch)
    }

    fn complete(&mut self, cfg: Config, ticket: u64, sample: Sample, now: Instant) {
        if cfg.threshold == 0 || ticket != self.epoch {
            return;
        }
        let probe = matches!(self.phase, Phase::Probing);
        let failure = match sample.outcome {
            Outcome::Network | Outcome::Timeout => true,
            Outcome::HttpError => matches!(sample.status, Some(500..=599)),
            Outcome::Success => false,
            // A cancelled/invalid probe leaves the next probe available.
            Outcome::Cancelled | Outcome::LocalIo | Outcome::TooLarge | Outcome::Rejected => {
                if probe {
                    self.transition(Phase::Open(now));
                }
                return;
            }
        };
        if !failure {
            // A complete client error is evidence the transport is alive.
            if probe {
                self.transition(Phase::Closed);
            } else {
                self.failures.clear();
            }
            return;
        }
        while self
            .failures
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            self.failures.pop_front();
        }
        self.failures.push_back(now);
        if probe || self.failures.len() >= cfg.threshold as usize {
            self.transition(Phase::Open(now + cfg.cooldown));
        }
    }
}

#[derive(Default)]
struct State {
    config: Config,
    circuits: BTreeMap<Service, Circuit>,
}

#[derive(Default)]
pub(super) struct Breakers(Mutex<State>);

impl Breakers {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn configure(&self, threshold: u32, cooldown_secs: u64) {
        let config = Config {
            threshold,
            cooldown: Duration::from_secs(cooldown_secs),
        };
        let mut state = self.lock();
        if config != state.config {
            state.config = config;
            for circuit in state.circuits.values_mut() {
                circuit.transition(Phase::Closed);
            }
        }
    }

    pub(super) fn status(&self, service: Service) -> (&'static str, u64, u64) {
        let state = self.lock();
        let circuit = state.circuits.get(&service);
        let rejected = circuit.map_or(0, |c| c.rejected);
        if state.config.threshold == 0 {
            return ("disabled", 0, rejected);
        }
        let now = Instant::now();
        match circuit.map(|c| &c.phase) {
            Some(Phase::Open(until)) if *until > now => {
                let remaining = until.duration_since(now).as_secs_f64().ceil() as u64;
                ("open", remaining, rejected)
            }
            Some(Phase::Open(_) | Phase::Probing) => ("half_open", 0, rejected),
            _ => ("closed", 0, rejected),
        }
    }
}

impl Gate for Breakers {
    fn admit(&self, service: Service) -> Option<u64> {
        crate::pool_observation::started(service);
        self.lock()
            .circuits
            .entry(service)
            .or_default()
            .acquire(Instant::now())
    }

    fn finish(&self, ticket: u64, sample: Sample) {
        let mut state = self.lock();
        let cfg = state.config;
        if let Some(circuit) = state.circuits.get_mut(&sample.service) {
            circuit.complete(cfg, ticket, sample, Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(outcome: Outcome, status: Option<u16>) -> Sample {
        Sample {
            service: Service::Reading,
            status,
            elapsed: Duration::ZERO,
            outcome,
        }
    }

    #[test]
    fn only_recent_consecutive_upstream_failures_trip_the_circuit() {
        let cfg = Config {
            threshold: 3,
            cooldown: Duration::from_secs(5),
        };
        let mut circuit = Circuit::default();
        let now = Instant::now();
        let ticket = circuit.acquire(now).unwrap();
        let network = sample(Outcome::Network, None);
        let timeout = sample(Outcome::Timeout, None);
        let unavailable = sample(Outcome::HttpError, Some(503));
        circuit.complete(cfg, ticket, network, now);
        circuit.complete(cfg, ticket, timeout, now);
        let now = now + WINDOW;
        circuit.complete(cfg, ticket, unavailable, now);
        assert_eq!(circuit.failures.len(), 1);
        for healthy in [
            sample(Outcome::Success, Some(200)),
            sample(Outcome::HttpError, Some(404)),
        ] {
            circuit.complete(cfg, ticket, network, now);
            circuit.complete(cfg, ticket, healthy, now);
            assert!(circuit.failures.is_empty());
        }
        circuit.complete(cfg, ticket, timeout, now);
        for outcome in [Outcome::Cancelled, Outcome::TooLarge, Outcome::LocalIo] {
            circuit.complete(cfg, ticket, sample(outcome, None), now);
        }
        circuit.complete(cfg, ticket, network, now);
        assert_eq!(circuit.acquire(now), Some(ticket));
        circuit.complete(cfg, ticket, unavailable, now);
        assert!(circuit.acquire(now).is_none());
    }

    #[test]
    fn only_the_current_probe_can_reopen_or_close_a_tripped_circuit() {
        let cfg = Config {
            threshold: 1,
            cooldown: Duration::from_secs(5),
        };
        let mut circuit = Circuit::default();
        let now = Instant::now();
        let old = circuit.acquire(now).unwrap();
        let ok = sample(Outcome::Success, Some(200));
        let timeout = sample(Outcome::Timeout, None);
        circuit.complete(cfg, old, timeout, now);
        circuit.complete(cfg, old, ok, now);
        assert!(circuit.acquire(now).is_none());
        let now = now + cfg.cooldown;
        let first = circuit.acquire(now).unwrap();
        assert!(circuit.acquire(now).is_none());
        circuit.complete(cfg, first, sample(Outcome::Cancelled, None), now);
        let second = circuit.acquire(now).unwrap();
        circuit.complete(cfg, old, ok, now);
        assert!(circuit.acquire(now).is_none());
        circuit.complete(cfg, second, timeout, now);
        assert!(circuit.acquire(now).is_none());
        let now = now + cfg.cooldown;
        let third = circuit.acquire(now).unwrap();
        circuit.complete(cfg, third, ok, now);
        circuit.complete(cfg, old, timeout, now);
        assert!(circuit.acquire(now).is_some());
        assert!(circuit.acquire(now).is_some());
    }

    #[test]
    fn service_isolation_and_configuration_preserve_rejection_totals() {
        let breakers = Breakers::default();
        let service = Service::Reading;
        let failure = sample(Outcome::Network, None);
        breakers.configure(1, 30);
        let initial = breakers.admit(service).unwrap();
        breakers.finish(initial, failure);
        breakers.configure(1, 30);
        assert!(breakers.admit(service).is_none());
        assert_eq!(breakers.status(service).0, "open");
        assert!(breakers.admit(Service::Video).is_some());
        assert_eq!(breakers.status(Service::Video), ("closed", 0, 0));
        breakers.configure(0, 30);
        let disabled = breakers.admit(service).unwrap();
        breakers.finish(disabled, failure);
        assert_eq!(breakers.status(service), ("disabled", 0, 1));
        breakers.configure(1, 30);
        breakers.finish(initial, failure);
        assert_eq!(breakers.status(service), ("closed", 0, 1));
    }
}
