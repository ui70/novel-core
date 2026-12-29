use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::Router;
use fqapi_core::dispatch::{dispatch, Request as DispatchRequest};
use http_body_util::BodyExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::admin::analytics::{self, Completed, Stages};
use crate::admission::Denial;
use crate::auth::{
    self, HeaderAuthError, ReplayCache, ReplayError, SignedSrcError, HEADER_SERVER_TIME,
};
use crate::config::ServerConfig;
use crate::instances::InstanceRegistry;
use crate::metrics::{Metrics, Outcome};
use crate::rate_limit::{self, RateLimiter};
use crate::stream;

pub const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024;
pub const MEDIA_ROUTE_MIN_TIMEOUT_SECS: u64 = 90;

#[derive(Clone)]
pub struct AppState {
    pub control: Option<Arc<crate::admin::Control>>,
    /// Per-install-instance core servers (isolated pool/src/filter each).
    pub instances: Arc<InstanceRegistry>,
    pub config: Arc<ServerConfig>,
    pub rate_limiter: Arc<RateLimiter>,
    pub replay_cache: Arc<ReplayCache>,
    pub metrics: Arc<Metrics>,
    pub shutdown: CancellationToken,
}

impl AppState {
    pub fn new(
        instances: Arc<InstanceRegistry>,
        config: ServerConfig,
        shutdown: CancellationToken,
    ) -> Self {
        let rate_limiter = Arc::new(RateLimiter::new(
            config.rate_limit_rps,
            config.rate_limit_burst,
            config.global_rate_limit_rps,
            config.global_rate_limit_burst,
        ));
        let replay_cache = Arc::new(ReplayCache::for_config(
            config.global_rate_limit_rps,
            config.timestamp_skew_secs,
        ));
        AppState {
            control: None,
            instances,
            config: Arc::new(config),
            rate_limiter,
            replay_cache,
            metrics: Arc::default(),
            shutdown,
        }
    }
}

pub fn build_router(
    instances: Arc<InstanceRegistry>,
    config: ServerConfig,
    shutdown: CancellationToken,
) -> Router {
    build_router_with_state(AppState::new(instances, config, shutdown))
}

pub fn build_router_with_state(state: AppState) -> Router {
    Router::new().fallback(handle_http).with_state(state)
}

pub fn timeout_for_path(path: &str, base_timeout_secs: u64) -> Duration {
    let secs = if path.starts_with("/api/v1/manga/") || path.starts_with("/api/v1/videos/") {
        base_timeout_secs.max(MEDIA_ROUTE_MIN_TIMEOUT_SECS)
    } else {
        base_timeout_secs
    };
    Duration::from_secs(secs)
}

fn is_account_route(path: &str) -> bool {
    path == "/api/v1/account/fanqie" || path.starts_with("/api/v1/account/fanqie/")
}

fn json_response(
    status: StatusCode,
    payload: serde_json::Value,
    extra_headers: &[(&str, String)],
) -> AxumResponse {
    let body = serde_json::to_vec(&payload).unwrap_or_default();
    let mut builder = AxumResponse::builder()
        .status(status)
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "private, no-store")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    for (name, val) in extra_headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(val),
        ) {
            builder = builder.header(n, v);
        }
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| status.into_response())
}

fn error_response(
    status: StatusCode,
    message: &str,
    extra_headers: &[(&str, String)],
) -> AxumResponse {
    json_response(
        status,
        json!({ "success": false, "error": message }),
        extra_headers,
    )
}

fn declared_content_length_exceeds(headers: &HeaderMap, limit: usize) -> bool {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|len| len > limit as u64)
}

const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

async fn read_bounded_body(
    mut body: Body,
    limit: usize,
    shutdown: &CancellationToken,
) -> Result<Vec<u8>, StatusCode> {
    let read_fut = async {
        let mut out = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(|_| StatusCode::BAD_REQUEST)?;
            if let Ok(data) = frame.into_data() {
                if out.len().saturating_add(data.len()) > limit {
                    return Err(StatusCode::PAYLOAD_TOO_LARGE);
                }
                out.extend_from_slice(&data);
            }
        }
        Ok(out)
    };

    tokio::select! {
        biased;
        _ = shutdown.cancelled() => Err(StatusCode::SERVICE_UNAVAILABLE),
        res = tokio::time::timeout(BODY_READ_TIMEOUT, read_fut) => {
            match res {
                Ok(inner) => inner,
                Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
            }
        }
    }
}

fn collect_forwarded_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|(k, _)| {
            let name = k.as_str();
            !name.starts_with("x-fq-")
                && !name.eq_ignore_ascii_case("authorization")
                && !name.eq_ignore_ascii_case("cookie")
        })
        .map(|(k, v)| {
            (
                k.as_str().to_ascii_lowercase(),
                String::from_utf8_lossy(v.as_bytes()).into_owned(),
            )
        })
        .collect()
}

async fn handle_http(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    req: axum::extract::Request,
) -> AxumResponse {
    let started = Instant::now();
    let method_str = req.method().as_str().to_string();
    let raw_path_owned = {
        let p = req.uri().path();
        if p.is_empty() {
            "/".to_string()
        } else {
            p.to_string()
        }
    };
    let client_ip =
        rate_limit::extract_client_ip(peer.ip(), req.headers(), state.config.trust_proxy_headers);

    let control = state
        .control
        .as_ref()
        .filter(|_| raw_path_owned != "/healthz");
    let inflight = control.map(|c| c.enter());
    let mut outcome = Outcome::Gateway;
    let mut key = None;
    let mut stages = Stages::new(started, control.is_some());
    let request = process_request(&state, &mut outcome, &mut key, &mut stages, req);
    let (mut response, upstream) = if let Some(c) = control {
        c.upstream.observe(request).await
    } else {
        (request.await, serde_json::Value::Null)
    };
    let finished = Instant::now();
    stages.end(finished);
    let elapsed = finished - started;
    let route = analytics::route(&raw_path_owned);
    let id = control.map(|_| format!("{:032x}", rand::random::<u128>()));
    state
        .metrics
        .record(&raw_path_owned, response.status(), outcome, elapsed);
    log::info!(
        "http {} {} -> {} ({}ms, client={}, request_id={})",
        analytics::method(&method_str),
        route,
        response.status().as_u16(),
        elapsed.as_millis(),
        client_ip,
        id.as_deref().unwrap_or("-")
    );
    if let (Some(c), Some(id)) = (control, id) {
        response.headers_mut().insert(
            "x-request-id",
            HeaderValue::from_str(&id).expect("hex request ID"),
        );
        c.record(
            key.as_deref(),
            response.status().as_u16(),
            elapsed.as_millis() as u64,
            matches!(
                outcome,
                Outcome::Disabled
                    | Outcome::Draining
                    | Outcome::Overloaded
                    | Outcome::QueueFull
                    | Outcome::QueueTimeout
                    | Outcome::ShuttingDown
            ),
        );
        c.analytics.record(Completed {
            id: &id,
            path: &raw_path_owned,
            method: &method_str,
            route,
            key: key.as_deref(),
            status: response.status().as_u16(),
            outcome,
            elapsed,
            stages,
            upstream,
        });
        let response = if method_str == "HEAD" {
            response
        } else {
            stream::measure_traffic(response, c.store.clone(), key, route)
        };
        return stream::hold(response, inflight);
    }
    response
}

// Called only after the client or media signature authenticates this install.
fn check_install(
    state: &AppState,
    instance: &str,
    key: &mut Option<String>,
    outcome: &mut Outcome,
) -> Option<AxumResponse> {
    let result = if let Some(control) = &state.control {
        let hash = key.insert(auth::instance_dir_key(instance));
        let Some((rate, burst)) = control.instance_limit(hash) else {
            return Some(error_response(
                StatusCode::FORBIDDEN,
                "instance suspended",
                &[],
            ));
        };
        state
            .rate_limiter
            .instance_at(instance, Instant::now(), rate, burst)
    } else {
        state.rate_limiter.check_instance(instance)
    };
    result.err().map(|retry_after| {
        *outcome = Outcome::InstanceLimit;
        rate_limited(retry_after)
    })
}

fn rate_limited(retry_after: u64) -> AxumResponse {
    error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "rate limit exceeded",
        &[("retry-after", retry_after.to_string())],
    )
}

fn admission_denied(reason: Denial, outcome: &mut Outcome) -> AxumResponse {
    let (decision, message) = match reason {
        Denial::Draining => (Outcome::Draining, "server draining"),
        Denial::Overloaded => (Outcome::Overloaded, "server overloaded"),
        Denial::QueueFull => (Outcome::QueueFull, "request queue full"),
        Denial::QueueTimeout => (Outcome::QueueTimeout, "request queue timeout"),
        Denial::ShuttingDown => (Outcome::ShuttingDown, "server shutting down"),
    };
    *outcome = decision;
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        message,
        &[("retry-after", "1".to_string())],
    )
}

fn body_error(status: StatusCode, outcome: &mut Outcome) -> AxumResponse {
    let message = match status {
        StatusCode::PAYLOAD_TOO_LARGE => "request body too large",
        StatusCode::REQUEST_TIMEOUT => "request body read timeout",
        StatusCode::SERVICE_UNAVAILABLE => return admission_denied(Denial::ShuttingDown, outcome),
        _ => "failed to read request body",
    };
    error_response(status, message, &[])
}

async fn process_request(
    state: &AppState,
    outcome: &mut Outcome,
    key: &mut Option<String>,
    stages: &mut Stages,
    req: axum::extract::Request,
) -> AxumResponse {
    let method = req.method().as_str().to_string();
    let uri = req.uri().clone();
    let raw_path = if uri.path().is_empty() {
        "/"
    } else {
        uri.path()
    };
    let raw_query = uri.query().unwrap_or("");

    // Kill switch first, before rate limiting, so a disabled server always
    // answers 503 (never a masking 429) and clients fall back to local.
    // /healthz is 503 too while disabled, 200 when running.
    if state.config.is_disabled() {
        *outcome = Outcome::Disabled;
        if raw_path == "/healthz" {
            return json_response(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "status": "disabled" }),
                &[],
            );
        }
        return error_response(StatusCode::SERVICE_UNAVAILABLE, "server disabled", &[]);
    }

    if let Some(control) = &state.control {
        if raw_path == "/healthz" {
            if control.admission.draining() {
                *outcome = Outcome::Draining;
                return json_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    json!({ "status": "draining" }),
                    &[("retry-after", "1".to_string())],
                );
            }
        } else if let Some(reason) = control.admission.preflight(raw_path == "/health") {
            return admission_denied(reason, outcome);
        }
    }

    // Global bucket is charged for every request, authenticated or not, so
    // auth floods stay bounded. The per-instance bucket is charged later,
    // only after the request authenticates as that instance.
    let limit = if let Some(control) = &state.control {
        let (rate, burst) = control.global_limit();
        state.rate_limiter.global_at(Instant::now(), rate, burst)
    } else {
        state.rate_limiter.check_global()
    };
    if let Err(retry_after) = limit {
        *outcome = Outcome::GlobalLimit;
        return rate_limited(retry_after);
    }

    // Unauthenticated liveness probe (does not disclose device pool state).
    if raw_path == "/healthz" {
        if method.eq_ignore_ascii_case("GET") {
            return json_response(StatusCode::OK, json!({ "status": "ok" }), &[]);
        }
        return error_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "method not allowed",
            &[("allow", "GET".to_string())],
        );
    }

    stages.begin("鉴权与访问控制");
    let now = auth::unix_now_secs();
    let forwarded_headers = collect_forwarded_headers(req.headers());
    let mut cluster_read = None;
    let direct = !req.headers().contains_key(crate::admin::gateway::HOP);

    // Signed media capability path: /_signed/{exp}/{instance}/{sig}/src/{rest}
    // The instance in the path selects whose isolated src/ cache serves it
    // and whose rate-limit bucket is charged.
    let signed_path = raw_path == "/_signed" || raw_path.starts_with("/_signed/");
    let (instance, timestamp, dispatch_req) = if signed_path {
        if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
            return error_response(
                StatusCode::METHOD_NOT_ALLOWED,
                "method not allowed",
                &[("allow", "GET, HEAD".to_string())],
            );
        }
        if declared_content_length_exceeds(req.headers(), MAX_REQUEST_BODY_BYTES) {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large", &[]);
        }
        let signed = match auth::verify_signed_src_path(
            raw_path,
            now,
            &state.config.hmac_secret,
            state.config.hmac_secret_prev.as_deref().map(String::as_str),
        ) {
            Ok(signed) => signed,
            Err(SignedSrcError::InvalidFormat) => {
                return error_response(StatusCode::UNAUTHORIZED, "invalid signed media path", &[]);
            }
            Err(SignedSrcError::ExpiredOrFuture { server_time }) => {
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    "signed media url expired",
                    &[(HEADER_SERVER_TIME, server_time.to_string())],
                );
            }
            Err(SignedSrcError::InvalidSignature) => {
                return error_response(StatusCode::UNAUTHORIZED, "invalid signature", &[]);
            }
            Err(SignedSrcError::ForbiddenPath) => {
                return error_response(StatusCode::FORBIDDEN, "forbidden media path", &[]);
            }
        };

        if let Some(denied) = check_install(state, &signed.instance, key, outcome) {
            return denied;
        }

        // Drain any unexpected body under the strict cap and timeout.
        stages.begin("读取请求体");
        if let Err(status) =
            read_bounded_body(req.into_body(), MAX_REQUEST_BODY_BYTES, &state.shutdown).await
        {
            return body_error(status, outcome);
        }

        (
            signed.instance,
            None,
            DispatchRequest {
                method,
                path: signed.path,
                query: String::new(),
                body: Vec::new(),
                headers: forwarded_headers,
            },
        )
    } else {
        // Pre-body HMAC header validation (rejects missing/malformed/skewed requests early).
        let parsed = match auth::parse_and_validate_hmac_headers(
            req.headers(),
            now,
            state.config.timestamp_skew_secs,
        ) {
            Ok(p) => p,
            Err(HeaderAuthError::MissingOrInvalid(msg)) => {
                return error_response(StatusCode::UNAUTHORIZED, msg, &[]);
            }
            Err(HeaderAuthError::TimestampSkew { server_time }) => {
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    "timestamp outside allowed skew",
                    &[(HEADER_SERVER_TIME, server_time.to_string())],
                );
            }
        };

        // Hard 16 KiB body cap before reading body.
        if declared_content_length_exceeds(req.headers(), MAX_REQUEST_BODY_BYTES) {
            return error_response(StatusCode::PAYLOAD_TOO_LARGE, "request body too large", &[]);
        }

        stages.begin("读取请求体");
        let body = match read_bounded_body(req.into_body(), MAX_REQUEST_BODY_BYTES, &state.shutdown)
            .await
        {
            Ok(b) => b,
            Err(status) => return body_error(status, outcome),
        };

        // Re-check timestamp skew against fresh wall-clock time AFTER body
        // reading completes so a slow-body connection cannot outlive the replay
        // cache window and replay an evicted nonce.
        stages.begin("验签与访问控制");
        let now_after_body = auth::unix_now_secs();
        if now_after_body.abs_diff(parsed.timestamp) > state.config.timestamp_skew_secs {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "timestamp outside allowed skew",
                &[(HEADER_SERVER_TIME, now_after_body.to_string())],
            );
        }

        let body_sha256 = auth::sha256_hex(&body);
        let canonical = auth::canonical_request_string(
            &method,
            raw_path,
            raw_query,
            &parsed.timestamp_raw,
            &parsed.nonce,
            &body_sha256,
            &parsed.instance,
        );
        if !auth::verify_hmac_signature(
            &canonical,
            &parsed.signature,
            &state.config.hmac_secret,
            state.config.hmac_secret_prev.as_deref().map(String::as_str),
        ) {
            return error_response(StatusCode::UNAUTHORIZED, "invalid signature", &[]);
        }

        // Per-instance bucket, charged only now that the signature (which
        // binds the instance) verified: a forged X-FQ-Instance cannot burn
        // another install's bucket. Before the replay insert so a 429 does
        // not consume the nonce.
        if let Some(denied) = check_install(state, &parsed.instance, key, outcome) {
            return denied;
        }

        // Populate replay cache ONLY after signature verification succeeds,
        // using the fresh post-body timestamp.
        match state.replay_cache.check_and_insert(
            &parsed.instance,
            &parsed.nonce,
            parsed.timestamp,
            now_after_body,
            state.config.timestamp_skew_secs,
        ) {
            Ok(()) => {}
            Err(ReplayError::Replayed) => {
                return error_response(StatusCode::UNAUTHORIZED, "replayed nonce", &[]);
            }
            Err(ReplayError::CacheFull) => {
                return error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "replay protection capacity reached",
                    &[],
                );
            }
        }

        // Route-level security gates.
        if !state.config.allow_account_routes && is_account_route(raw_path) {
            return error_response(
                StatusCode::FORBIDDEN,
                "account routes are disabled on this server",
                &[],
            );
        }

        if !state.config.allow_device_writes && fqapi_core::dispatch::requires_capability(raw_path)
        {
            return error_response(
                StatusCode::FORBIDDEN,
                "device-bound write routes are disabled on this server",
                &[],
            );
        }

        if raw_path == "/src" || raw_path.starts_with("/src/") {
            let rest = raw_path.strip_prefix("/src/").unwrap_or("");
            if !auth::validate_src_subpath(rest) {
                return error_response(StatusCode::FORBIDDEN, "forbidden media path", &[]);
            }
        }

        if direct && method == "GET" && body.is_empty() {
            if let Some(control) = &state.control {
                cluster_read = control.gateway.prepare(&uri, &parsed);
            }
        }
        (
            parsed.instance,
            Some(parsed.timestamp),
            DispatchRequest {
                method,
                path: raw_path.to_string(),
                query: raw_query.to_string(),
                body,
                headers: forwarded_headers,
            },
        )
    };

    // Queue authenticated requests only. The nonce is already reserved, so
    // concurrent retries cannot enqueue the same signed operation twice.
    let permit = if let Some(control) = &state.control {
        stages.begin("并发准入");
        let permit = match control
            .admission
            .acquire(raw_path == "/health", &state.shutdown)
            .await
        {
            Ok(permit) => permit,
            Err(reason) => return admission_denied(reason, outcome),
        };
        // Access and validity may change while waiting. Do not charge rate
        // limits again or let an expired capability create an instance.
        if permit.was_queued() && state.config.is_disabled() {
            *outcome = Outcome::Disabled;
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "server disabled", &[]);
        }
        if permit.was_queued()
            && key
                .as_deref()
                .is_some_and(|hash| control.instance_limit(hash).is_none())
        {
            return error_response(StatusCode::FORBIDDEN, "instance suspended", &[]);
        }
        let current = auth::unix_now_secs();
        if let Some(timestamp) = timestamp {
            if current.abs_diff(timestamp) > state.config.timestamp_skew_secs {
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    "timestamp outside allowed skew",
                    &[(HEADER_SERVER_TIME, current.to_string())],
                );
            }
        } else if current != now
            && auth::verify_signed_src_path(
                raw_path,
                current,
                &state.config.hmac_secret,
                state.config.hmac_secret_prev.as_deref().map(String::as_str),
            )
            .is_err()
        {
            return error_response(
                StatusCode::UNAUTHORIZED,
                "signed media url expired",
                &[(HEADER_SERVER_TIME, current.to_string())],
            );
        }
        Some(permit)
    } else {
        None
    };

    let mut timeout = timeout_for_path(
        &dispatch_req.path,
        state
            .control
            .as_ref()
            .map_or(state.config.request_timeout_secs, |c| c.timeout()),
    );
    if let (Some(control), Some(read)) = (&state.control, cluster_read) {
        stages.begin("集群调度");
        let start = Instant::now();
        let response = tokio::select! {
            biased;
            _ = state.shutdown.cancelled() => return admission_denied(Denial::ShuttingDown, outcome),
            response = control.gateway.forward(read, timeout.min(Duration::from_secs(600)) / 3 * 2) => response,
        };
        if let Some(response) = response {
            *outcome = Outcome::Dispatched;
            return stream::hold(response, permit);
        }
        timeout = timeout.saturating_sub(start.elapsed());
    }

    // Lazily create (or fetch) this instance's isolated core server. Only
    // authenticated, gate-passing requests reach here, so instance
    // directories/pools cannot be created by unauthenticated traffic.
    stages.begin("获取实例与缓存");
    let guard = if let (Some(c), Some(hash)) = (&state.control, key.as_deref()) {
        Some(c.cache.lock(hash).await)
    } else {
        None
    };
    let handle = match state.instances.get_or_create(&instance).await {
        Ok(handle) => handle,
        Err(err) => {
            log::error!(
                "instance {} unavailable: {err}",
                auth::instance_dir_key(&instance)
            );
            return error_response(StatusCode::SERVICE_UNAVAILABLE, "instance unavailable", &[]);
        }
    };

    let shutdown = state.shutdown.clone();
    *outcome = Outcome::Dispatched;
    stages.begin("核心处理");

    let response = tokio::select! {
        biased;
        _ = shutdown.cancelled() => {
            admission_denied(Denial::ShuttingDown, outcome)
        }
        result = tokio::time::timeout(timeout, dispatch(&handle.server, &dispatch_req)) => {
            match result {
                Ok(resp) => {
                    stages.begin("构建响应");
                    stream::into_axum_response(resp, shutdown.child_token()).await
                },
                Err(_) => error_response(StatusCode::GATEWAY_TIMEOUT, "request deadline exceeded", &[]),
            }
        }
    };
    let response = if dispatch_req.path.starts_with("/src/")
        && dispatch_req.method != "HEAD"
        && response.status().is_success()
    {
        let storage = state
            .control
            .as_ref()
            .zip(key.as_ref())
            .map(|(c, k)| (c.store.clone(), k.clone()));
        stream::measure_media(response, state.metrics.clone(), storage)
    } else {
        response
    };
    if let Some(guard) = guard {
        stream::hold(response, (guard, permit))
    } else {
        response
    }
}
