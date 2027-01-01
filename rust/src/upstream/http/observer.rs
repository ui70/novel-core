//! Optional per-task transport observation. No URL, headers, request or
//! response data, or error strings cross this boundary.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Service {
    Novel,
    Reading,
    Playback,
    Images,
    Video,
    Registration,
    Shuqi,
    Other,
}

fn classify(url: &str) -> Service {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return Service::Other;
    };
    let host = parsed.host_str().unwrap_or_default();
    // The last two registration steps share hosts with normal business calls.
    if matches!(
        (host, parsed.path()),
        (
            "api5-normal-sinfonlinea.fqnovel.com",
            "/reading/user/privilege/add/v/"
        ) | ("reading.snssdk.com", "/reading/crypt/registerkey")
    ) {
        return Service::Registration;
    }
    match host {
        "reading.snssdk.com" | "novel.snssdk.com" => Service::Reading,
        "novelfm-hl.snssdk.com" | "api5-sinfonlineb.novelfm.com" => Service::Playback,
        "log.snssdk.com"
        | "ichannel.snssdk.com"
        | "log5-applog-lq.fqnovel.com"
        | "log5-applog-lf.fqnovel.com" => Service::Registration,
        "www.shuqi.com" | "ocean.shuqireader.com" => Service::Shuqi,
        host if host.ends_with(".byteimg.com") => Service::Images,
        host if host.ends_with(".fqnovelvod.com") => Service::Video,
        host if host.ends_with(".fqnovel.com")
            && (parsed.path().starts_with("/novel/player/")
                || parsed
                    .path()
                    .starts_with("/reading/bookapi/video_tab/multi_video_model/")) =>
        {
            Service::Playback
        }
        host if host == "fanqienovel.com"
            || host.ends_with(".fqnovel.com")
            || host.ends_with(".fanqiesdk.com") =>
        {
            Service::Novel
        }
        _ => Service::Other,
    }
}

#[test]
fn playback_and_identity_routes_have_separate_circuits_from_novels() {
    for url in [
        "https://log5-applog-lq.fqnovel.com/service/2/device_register/",
        "https://log5-applog-lf.fqnovel.com/service/2/app_alert_check/",
        "https://api5-normal-sinfonlinea.fqnovel.com/reading/user/privilege/add/v/?aid=1",
        "https://reading.snssdk.com/reading/crypt/registerkey?aid=1",
    ] {
        assert_eq!(classify(url), Service::Registration);
    }
    let host = "https://api5-normal-sinfonlineb.fqnovel.com";
    assert_eq!(
        classify("https://reading.snssdk.com/reading/book"),
        Service::Reading
    );
    assert_eq!(
        classify("https://api5-normal-sinfonlinea.fqnovel.com/reading/book"),
        Service::Novel
    );
    for path in [
        "/novel/player/multi_video_model/v1/",
        "/reading/bookapi/video_tab/multi_video_model/v1/?id=1",
    ] {
        assert_eq!(classify(&format!("{host}{path}")), Service::Playback);
    }
    assert_eq!(
        classify(&format!("{host}/reading/bookapi/directory/all_items/v")),
        Service::Novel
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    HttpError,
    Network,
    Timeout,
    Cancelled,
    TooLarge,
    LocalIo,
    /// Refused before any bytes were sent. Excluded from transport totals.
    Rejected,
}

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub service: Service,
    pub status: Option<u16>,
    pub elapsed: Duration,
    pub outcome: Outcome,
}

type Callback = Arc<dyn Fn(Sample) + Send + Sync>;

/// Optional per-service admission policy. An allowed exchange carries its
/// opaque ticket to completion, including on cancellation or a builder error.
pub trait Gate: Send + Sync {
    fn admit(&self, service: Service) -> Option<u64>;
    fn finish(&self, ticket: u64, sample: Sample);
}

struct Observer {
    callback: Callback,
    gate: Option<Arc<dyn Gate>>,
}

tokio::task_local! {
    static OBSERVER: Observer;
}

/// Only directly polled futures inherit this scope, never unrelated work
/// or detached background tasks. Each retry is one HTTP exchange.
pub async fn scope<F: Future>(
    callback: impl Fn(Sample) + Send + Sync + 'static,
    work: F,
) -> F::Output {
    with_gate(callback, None, work).await
}

pub async fn with_gate<F: Future>(
    callback: impl Fn(Sample) + Send + Sync + 'static,
    gate: Option<Arc<dyn Gate>>,
    work: F,
) -> F::Output {
    let observer = Observer {
        callback: Arc::new(callback),
        gate,
    };
    OBSERVER.scope(observer, work).await
}

/// Capture admission policy before spawning detached maintenance. The
/// request's diagnostics sink and deadline must stay with the foreground task.
pub(crate) fn background_with_gate<F: Future>(work: F) -> impl Future<Output = F::Output> {
    let gate = OBSERVER
        .try_with(|observer| observer.gate.clone())
        .ok()
        .flatten();
    with_gate(|_| {}, gate, work)
}

struct Active {
    callback: Callback,
    admission: Option<(Arc<dyn Gate>, u64)>,
    started: Instant,
    service: Service,
    status: Option<u16>,
}

/// Capture the callback at send time: an outer deadline or a dropped
/// client can destroy the future after leaving the task-local scope.
pub(crate) struct Exchange(Option<Active>);

impl Exchange {
    pub(crate) fn start(service: impl FnOnce() -> Service) -> Result<Self, &'static str> {
        OBSERVER
            .try_with(|observer| {
                let service = service();
                let admission = if let Some(gate) = &observer.gate {
                    let Some(ticket) = gate.admit(service) else {
                        (observer.callback)(Sample {
                            service,
                            status: None,
                            elapsed: Duration::ZERO,
                            outcome: Outcome::Rejected,
                        });
                        return Err("upstream circuit open");
                    };
                    Some((gate.clone(), ticket))
                } else {
                    None
                };
                Ok(Self(Some(Active {
                    callback: observer.callback.clone(),
                    admission,
                    service,
                    started: Instant::now(),
                    status: None,
                })))
            })
            .unwrap_or(Ok(Self(None)))
    }

    pub(super) fn http(url: &str) -> Result<Self, &'static str> {
        Self::start(|| classify(url))
    }

    pub(crate) fn status(&mut self, status: u16) {
        if let Some(active) = self.0.as_mut() {
            active.status = Some(status);
        }
    }

    pub(crate) fn network_error(&mut self, error: &reqwest::Error) {
        if error.is_builder() {
            // Release a reserved probe without recording a network attempt.
            self.settle(Outcome::Cancelled, false);
        } else if error.is_timeout() {
            self.finish(Outcome::Timeout);
        } else {
            self.finish(Outcome::Network);
        }
    }

    pub(crate) fn complete(&mut self) {
        if let Some(active) = self.0.as_ref() {
            let ok = matches!(active.status, Some(200..=399));
            self.finish(if ok {
                Outcome::Success
            } else {
                Outcome::HttpError
            });
        }
    }

    pub(crate) fn finish(&mut self, outcome: Outcome) {
        self.settle(outcome, true);
    }

    fn settle(&mut self, outcome: Outcome, report: bool) {
        if let Some(active) = self.0.take() {
            let sample = Sample {
                service: active.service,
                status: active.status,
                elapsed: active.started.elapsed(),
                outcome,
            };
            if let Some((gate, ticket)) = active.admission {
                gate.finish(ticket, sample);
            }
            if report {
                (active.callback)(sample);
            }
        }
    }
}

impl Drop for Exchange {
    fn drop(&mut self) {
        self.finish(Outcome::Cancelled);
    }
}
