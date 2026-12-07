use crate::web;
use axum::http::header;
use axum::response::{IntoResponse, Response};

pub(super) async fn manifest() -> Response {
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        web::MANIFEST,
    )
        .into_response()
}

pub(super) async fn service_worker() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        web::service_worker(),
    )
        .into_response()
}
