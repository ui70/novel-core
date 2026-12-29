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
    hours: u32,
}

pub(super) async fn history(
    State(state): State<Arc<AdminState>>,
    Query(window): Query<Window>,
) -> Response {
    if !matches!(window.hours, 1 | 24 | 168) {
        return error(StatusCode::BAD_REQUEST, "资源历史仅支持 1、24 或 168 小时");
    }
    match state.control.store.host_history(window.hours).await {
        Ok(data) => Json(data).into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}
