//! Loops over HTTP (see [`crate::loops`]): `GET /api/loops`, `POST
//! /api/loops` (a draft, or `start: true`), `GET|PATCH|DELETE
//! /api/loops/{id}` (one; its stops or oracle; forget it), `POST
//! /api/loops/{id}/{start|pause|stop}`, and `PUT /api/loops/{id}/note`.

use super::{ApiJson, ApiResult, AppState, blocking};
use crate::hub::loops::{LoopEdit, NewLoop};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub(super) async fn list_loops(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let loops = blocking(move || hub.loops()).await?;
    Ok(Json(json!({ "loops": loops })).into_response())
}

pub(super) async fn add_loop(
    State(app): State<AppState>,
    ApiJson(new): ApiJson<NewLoop>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let created = blocking(move || hub.loop_create(new)).await?;
    Ok((StatusCode::CREATED, Json(created)).into_response())
}

pub(super) async fn get_loop(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let found = blocking(move || hub.loop_named(&id)).await?;
    Ok(Json(found).into_response())
}

pub(super) async fn edit_loop(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(edit): ApiJson<LoopEdit>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let edited = blocking(move || hub.loop_edit(&id, edit)).await?;
    Ok(Json(edited).into_response())
}

pub(super) async fn remove_loop(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let removed = blocking(move || hub.loop_remove(&id)).await?;
    Ok(Json(removed).into_response())
}

/// `POST /api/loops/{id}/{action}`: `start`, `pause`, or `stop`.
pub(super) async fn act_loop(
    State(app): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let acted = blocking(move || match action.as_str() {
        "start" => hub.loop_start(&id),
        "pause" => hub.loop_pause(&id),
        "stop" => hub.loop_stop(&id),
        other => Err(crate::hub::HubError::State(
            crate::state::StateError::NotFound(format!(
                "loop action {other:?} (start, pause, stop)"
            )),
        )),
    })
    .await?;
    Ok(Json(acted).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct NoteBody {
    note: String,
}

pub(super) async fn note_loop(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(body): ApiJson<NoteBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let noted = blocking(move || hub.loop_note(&id, &body.note)).await?;
    Ok(Json(noted).into_response())
}
