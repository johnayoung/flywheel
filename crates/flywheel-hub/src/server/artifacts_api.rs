use super::ApiQuery;
use super::{ApiResult, AppState, blocking};
use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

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

pub(super) async fn dir(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.artifacts_dir_view(&id)).await?;
    Ok(Json(view).into_response())
}

pub(super) async fn dirs(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || Ok(hub.artifact_dirs())).await?;
    Ok(Json(view).into_response())
}

#[derive(Deserialize)]
pub(super) struct RemoveQuery {
    #[serde(default)]
    scratch: bool,
    path: Option<String>,
}

pub(super) async fn remove(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<RemoveQuery>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let removed = blocking(move || match query.path {
        Some(_) if query.scratch => Err(crate::state::StateError::Invalid(
            "delete the scratch or a path, not both".into(),
        )
        .into()),
        Some(path) => hub.remove_artifact_path(&id, &path),
        None => hub.remove_artifacts(&id, query.scratch),
    })
    .await?;
    Ok(Json(removed).into_response())
}

#[derive(Deserialize)]
pub(super) struct StateQuery {
    limit: Option<usize>,
    format: Option<String>,
}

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
