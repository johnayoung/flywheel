//! `GET /api/sessions/{id}/artifacts` and `GET /api/sessions/{id}/state`:
//! what a session wrote outside the repo (see [`crate::artifacts`]) and
//! its saved working state with the saves before it (see
//! [`crate::workstate`]). A file is read through `/api/sessions/{id}/file`.

use super::ApiQuery;
use super::{ApiResult, AppState, blocking};
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// `{"dir","files":[{"path","size","modified"}],"count","bytes","truncated"}`,
/// newest first.
pub(super) async fn artifacts(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let listing = blocking(move || {
        let id = hub.session_id_named(&id)?;
        Ok(crate::artifacts::list(&crate::reports::artifacts_dir(
            hub.state_dir(),
            &id,
        )))
    })
    .await?;
    Ok(Json(listing).into_response())
}

#[derive(Deserialize)]
pub(super) struct StateQuery {
    limit: Option<usize>,
}

/// `{"current": {"text","by","at"} | null, "history": [...]}`: the saved
/// state and the saves on record, newest first (`limit`, at most 20).
pub(super) async fn state(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<StateQuery>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let limit = query
        .limit
        .unwrap_or(crate::workstate::HISTORY_MAX)
        .clamp(1, crate::workstate::HISTORY_MAX);
    let body = blocking(move || {
        let id = hub.session_id_named(&id)?;
        let current = hub.session(&id)?.record.work_state;
        Ok(json!({ "current": current, "history": hub.state_history(&id, limit) }))
    })
    .await?;
    Ok(Json(body).into_response())
}
