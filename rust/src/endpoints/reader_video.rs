//! Read-only novel-to-adaptation mapping used by the reader's video entry.

use futures::future::BoxFuture;
use serde_json::Value;

use crate::endpoints::base::{reading724_with, Upstream, HOST_FQNOVEL};
use crate::endpoints::{Ctx, Params, Server};
use crate::error::{ApiError, ApiResult};

fn video_match<'a>(ctx: &'a Ctx, params: &'a Params) -> BoxFuture<'a, ApiResult<Value>> {
    Box::pin(async move {
        let book_id = params.get_str("book_id");
        if book_id.is_empty() {
            return Err(ApiError::BadRequest("book_id is required".to_string()));
        }
        Upstream::new(ctx.up.clone())
            .device_get(
                HOST_FQNOVEL,
                "/reading/reader/video/timepoint/",
                reading724_with(&[("book_id", &book_id), ("req_type", "2")]),
            )
            .await
    })
}

pub fn register(server: &mut Server) {
    server.add_route("reader_video_match", video_match);
}
