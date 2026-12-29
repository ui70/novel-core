use super::{error, AdminState};
use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct Window {
    hours: Option<u32>,
    start: Option<i64>,
    end: Option<i64>,
}

impl Window {
    fn valid_range(start: i64, end: i64, now: i64) -> bool {
        start >= (now / 60 * 60 - 7 * 86400).max(0) && start < end && end <= now
    }
}

pub(super) async fn history(
    State(state): State<Arc<AdminState>>,
    Query(window): Query<Window>,
) -> Response {
    let store = &state.control.store;
    let result = match (window.hours, window.start, window.end) {
        (Some(hours @ (1 | 24 | 168)), None, None) => store.host_history(hours).await,
        (None, Some(start), Some(end))
            if Window::valid_range(start, end, super::unix_now_secs()) =>
        {
            store.host_history_range(start, end).await
        }
        _ => {
            return error(
                StatusCode::BAD_REQUEST,
                "请选择 1、24、168 小时或近 7 天内的有效时段",
            )
        }
    };
    match result {
        Ok(data) => Json(data).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_range_rejects_outside_retention_or_reversed_bounds() {
        let now = 10 * 86400;
        assert!(Window::valid_range(3 * 86400, now, now));
        assert!(!Window::valid_range(now, now, now));
        assert!(!Window::valid_range(now, now - 60, now));
        assert!(!Window::valid_range(now - 60, now + 60, now));
        assert!(!Window::valid_range(i64::MIN, i64::MAX, now));
        assert!(!Window::valid_range(3 * 86400 - 1, now, now));
    }
}
