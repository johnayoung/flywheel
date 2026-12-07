use super::{ApiJson, ApiResult, AppState, blocking};
use crate::broadcast::BroadcastRequest;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;

pub(super) async fn broadcast(
    State(app): State<AppState>,
    ApiJson(request): ApiJson<BroadcastRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let done = blocking(move || hub.broadcast(&request)).await?;
    Ok(Json(done).into_response())
}
