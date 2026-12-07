use super::{ApiJson, ApiResult, AppState, blocking};
use crate::agent_handoff::review::ReviewRequest;
use crate::agent_handoff::{ComposeRequest, Delivery};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::sync::Arc;

pub(super) async fn compose(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<ComposeRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let tools = app.options.review_tools.clone();
    let composed = blocking(move || hub.handoff_compose(&tools, &id, &request)).await?;
    Ok(Json(composed).into_response())
}

pub(super) async fn deliver(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(delivery): ApiJson<Delivery>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let delivered = blocking(move || hub.handoff_deliver(&id, &delivery)).await?;
    Ok(Json(delivered).into_response())
}

pub(super) async fn reviewer(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<ReviewRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let tools = app.options.review_tools.clone();
    let dry = request.dry_run;
    let launched = blocking(move || hub.request_review(&tools, &id, &request)).await?;
    let status = if dry || launched.reused {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(launched)).into_response())
}

pub(super) async fn findings(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let findings = blocking(move || hub.review_findings(&id)).await?;
    Ok(Json(findings).into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct SendBody {
    #[serde(default)]
    prompt: Option<String>,
}

pub(super) async fn send_findings(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<SendBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let delivered = blocking(move || hub.send_findings(&id, body.prompt.as_deref())).await?;
    Ok(Json(delivered).into_response())
}
