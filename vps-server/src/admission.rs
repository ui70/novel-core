//! Process-wide business request admission. Waiting requests never hold a
//! cache lease or an instance, and accepted streams keep their slot until drop.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denial {
    Draining,
    Overloaded,
    QueueFull,
    QueueTimeout,
    ShuttingDown,
}

#[derive(Clone)]
pub(crate) struct Admission(Arc<Mutex<State>>);

struct State {
    limit: usize,
    queue_limit: usize,
    wait: Duration,
    active: usize,
    queue: VecDeque<Waiter>,
    draining: bool,
    overloaded: bool,
    rejected: u64,
    timed_out: u64,
}

struct Waiter {
    health: bool,
    deadline: Instant,
    granted: Arc<AtomicBool>,
    tx: oneshot::Sender<Result<(), Denial>>,
}

pub(crate) struct Permit {
    gate: Admission,
    // None for immediate admission. Otherwise this identifies the queue
    // entry and records whether the slot was handed off before cancellation.
    granted: Option<Arc<AtomicBool>>,
}

impl Permit {
    pub(crate) fn was_queued(&self) -> bool {
        self.granted.is_some()
    }
}

impl Default for Admission {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(State {
            limit: 64,
            queue_limit: 128,
            wait: Duration::from_millis(3000),
            active: 0,
            queue: VecDeque::new(),
            draining: false,
            overloaded: false,
            rejected: 0,
            timed_out: 0,
        })))
    }
}

impl State {
    fn closed(&self, health: bool) -> Option<Denial> {
        if self.draining {
            Some(Denial::Draining)
        } else if self.overloaded && !health {
            Some(Denial::Overloaded)
        } else {
            None
        }
    }

    fn available(&self) -> bool {
        self.limit == 0 || self.active < self.limit
    }

    fn promote(&mut self) {
        while self.available() {
            let Some(waiter) = self.queue.pop_front() else {
                break;
            };
            if waiter.tx.is_closed() {
                continue;
            }
            if Instant::now() >= waiter.deadline {
                let _ = waiter.tx.send(Err(Denial::QueueTimeout));
                continue;
            }
            // Drop takes this same lock, even if the waiting future is
            // cancelled after send but before the receiver gets polled.
            waiter.granted.store(true, Ordering::Relaxed);
            self.active += 1;
            let _ = waiter.tx.send(Ok(()));
        }
    }

    fn count(&mut self, denial: Denial) -> Denial {
        if denial == Denial::QueueTimeout {
            self.timed_out += 1;
        } else {
            self.rejected += 1;
        }
        denial
    }
}

impl Admission {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn configure(&self, max: usize, queue: usize, timeout_ms: u64) {
        let mut state = self.state();
        state.limit = max;
        state.queue_limit = queue;
        state.wait = Duration::from_millis(timeout_ms);
        state.promote();
        while state.queue.len() > queue {
            if let Some(waiter) = state.queue.pop_back() {
                let _ = waiter.tx.send(Err(Denial::QueueFull));
            }
        }
    }

    pub(crate) fn set_draining(&self, draining: bool) {
        let mut state = self.state();
        state.draining = draining;
        if draining {
            for waiter in state.queue.drain(..) {
                let _ = waiter.tx.send(Err(Denial::Draining));
            }
        }
    }

    pub(crate) fn set_overloaded(&self, overloaded: bool) {
        let mut state = self.state();
        state.overloaded = overloaded;
        if overloaded {
            for waiter in std::mem::take(&mut state.queue) {
                if waiter.health {
                    state.queue.push_back(waiter);
                } else {
                    let _ = waiter.tx.send(Err(Denial::Overloaded));
                }
            }
        }
    }

    pub(crate) fn draining(&self) -> bool {
        self.state().draining
    }

    pub(crate) fn overloaded(&self) -> bool {
        self.state().overloaded
    }

    pub(crate) fn snapshot(&self) -> Value {
        let state = self.state();
        json!({
            "active": state.active,
            "queued": state.queue.len(),
            "rejected": state.rejected,
            "timed_out": state.timed_out,
            "draining": state.draining,
            "overloaded": state.overloaded,
        })
    }

    /// Fail before reading the body when possible. Admission checks the
    /// modes again under the slot allocation lock after authentication.
    pub(crate) fn preflight(&self, health: bool) -> Option<Denial> {
        let mut state = self.state();
        state.closed(health).map(|reason| state.count(reason))
    }

    pub(crate) async fn acquire(
        &self,
        health: bool,
        shutdown: &CancellationToken,
    ) -> Result<Permit, Denial> {
        let (permit, rx, deadline) = {
            let mut state = self.state();
            if shutdown.is_cancelled() {
                return Err(state.count(Denial::ShuttingDown));
            }
            if let Some(reason) = state.closed(health) {
                return Err(state.count(reason));
            }
            if state.available() {
                state.active += 1;
                return Ok(Permit {
                    gate: self.clone(),
                    granted: None,
                });
            }
            if state.queue.len() >= state.queue_limit || state.wait.is_zero() {
                return Err(state.count(Denial::QueueFull));
            }
            let (tx, rx) = oneshot::channel();
            let granted = Arc::new(AtomicBool::new(false));
            let deadline = Instant::now() + state.wait;
            state.queue.push_back(Waiter {
                health,
                deadline,
                granted: granted.clone(),
                tx,
            });
            (
                Permit {
                    gate: self.clone(),
                    granted: Some(granted),
                },
                rx,
                deadline,
            )
        };
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => Err(Denial::ShuttingDown),
            result = rx => result.unwrap_or(Err(Denial::ShuttingDown)),
            _ = tokio::time::sleep_until(deadline) => Err(Denial::QueueTimeout),
        };
        result.map_err(|reason| self.state().count(reason))?;
        Ok(permit)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.gate.state();
        if let Some(ticket) = &self.granted {
            if !ticket.load(Ordering::Relaxed) {
                state.queue.retain(|w| !Arc::ptr_eq(&w.granted, ticket));
                return;
            }
        }
        state.active -= 1;
        state.promote();
    }
}

#[cfg(test)]
mod tests;
