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
    /// `text`: the saves as plain text, for a browser tab.
    format: Option<String>,
}

/// `{"current": {"text","by","at"} | null, "history": [...]}`: the saved
/// state and the saves on record, newest first (`limit`, at most 20);
/// `format=text`: the saves as plain text.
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
    let text = query.format.as_deref() == Some("text");
    let (current, history) = blocking(move || {
        let id = hub.session_id_named(&id)?;
        let current = hub.session(&id)?.record.work_state;
        Ok((current, hub.state_history(&id, limit)))
    })
    .await?;
    if !text {
        return Ok(Json(json!({ "current": current, "history": history })).into_response());
    }
    let mut out = String::new();
    for save in &history {
        out.push_str(&format!(
            "--- saved {} by {} ---\n{}\n\n",
            save.at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            save.by,
            save.text
        ));
    }
    if out.is_empty() {
        out = current.map_or_else(
            || "No saves on record.\n".to_owned(),
            |c| format!("{}\n", c.text),
        );
    }
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        out,
    )
        .into_response())
}
