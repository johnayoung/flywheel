//! Specs over HTTP (see [`crate::specs`]): `GET|POST /api/specs` (the
//! list; start a spec session), `GET /api/specs/{id}` (one, whole), and
//! `POST /api/specs/{id}/{answer|discuss|submit|approve|resume}`.

use super::{ApiJson, ApiResult, AppState, blocking};
use crate::agent::SessionKind;
use crate::hub::HubError;
use crate::state::StateError;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) async fn list(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let rows = blocking(move || hub.specs_list()).await?;
    Ok(Json(rows).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct StartBody {
    request: String,
    folder: PathBuf,
    #[serde(default)]
    kind: Option<SessionKind>,
}

pub(super) async fn start(
    State(app): State<AppState>,
    ApiJson(body): ApiJson<StartBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let started = blocking(move || hub.spec_start(&body.request, &body.folder, body.kind)).await?;
    Ok((StatusCode::CREATED, Json(started)).into_response())
}

pub(super) async fn get(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_view(&id)).await?;
    Ok(Json(view).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct AnswerBody {
    qid: String,
    #[serde(default)]
    choice: Option<usize>,
    #[serde(default)]
    own: Option<String>,
}

pub(super) async fn answer(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<AnswerBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_answer(&id, &body.qid, body.choice, body.own)).await?;
    Ok(Json(view).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct DiscussBody {
    qid: String,
    text: String,
}

pub(super) async fn discuss(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<DiscussBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_discuss(&id, &body.qid, &body.text)).await?;
    Ok(Json(view).into_response())
}

pub(super) async fn submit(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_submit(&id)).await?;
    Ok(Json(view).into_response())
}

pub(super) async fn approve(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let flywheel = app.options.flywheel.clone();
    let view = blocking(move || {
        let Some(flywheel) = flywheel else {
            return Err(HubError::from(StateError::Invalid(
                "approving exports the spec to its project, and this hub runs without flywheel"
                    .into(),
            )));
        };
        let provider = Arc::clone(flywheel.provider());
        hub.spec_approve(&id, &|folder, slug, markdown| {
            provider.export_spec(folder, slug, markdown)
        })
    })
    .await?;
    Ok(Json(view).into_response())
}

pub(super) async fn resume(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_resume(&id)).await?;
    Ok(Json(view).into_response())
}
