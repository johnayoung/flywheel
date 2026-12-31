use super::ApiQuery;
use super::query_flag;
use super::{ApiJson, ApiResult, AppState, blocking, error_response};
use crate::agent::SessionKind;
use crate::hub::RemoveOptions;
use crate::state::expand_home;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct RemoveQuery {
    remove_worktree: Option<String>,
    force: Option<String>,
    if_ended: Option<String>,
}

pub(super) async fn remove_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<RemoveQuery>,
) -> ApiResult<Response> {
    let options = match (
        query_flag("remove_worktree", query.remove_worktree.as_deref()),
        query_flag("force", query.force.as_deref()),
    ) {
        (Ok(remove_worktree), Ok(force)) => RemoveOptions {
            remove_worktree,
            force,
        },
        (Err(message), _) | (_, Err(message)) => {
            return Ok(error_response(StatusCode::BAD_REQUEST, &message));
        }
    };
    let hub = Arc::clone(&app.hub);
    match query_flag("if_ended", query.if_ended.as_deref()) {
        Ok(false) => {}
        Ok(true) if options.remove_worktree || options.force => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "if_ended keeps the worktree: give it alone",
            ));
        }
        Ok(true) => {
            blocking(move || hub.remove_ended_session(&id)).await?;
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        Err(message) => return Ok(error_response(StatusCode::BAD_REQUEST, &message)),
    }
    let outcome = blocking(move || {
        let label = hub
            .session(&id)
            .map_or_else(|_| id.clone(), |v| v.record.label());
        let result = hub.remove_session_with(&id, options);
        if options.remove_worktree {
            match &result {
                Ok(done) => {
                    if let Some(w) = &done.worktree {
                        eprintln!(
                            "fw hub: closed {label} and removed worktree {}{}; branch {} {}",
                            w.path.display(),
                            if options.force { " (forced)" } else { "" },
                            w.branch,
                            if w.branch_deleted {
                                "deleted (merged)"
                            } else {
                                "kept"
                            }
                        );
                    }
                }
                Err(e) => eprintln!("fw hub: removing {label}'s worktree refused or failed: {e}"),
            }
        }
        result
    })
    .await?;
    if options.remove_worktree {
        Ok(Json(outcome).into_response())
    } else {
        Ok(StatusCode::NO_CONTENT.into_response())
    }
}

pub(super) async fn worktree_info(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let info = blocking(move || hub.worktree_info(&id)).await?;
    Ok(Json(info).into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct CompanionRequest {
    cols: Option<u16>,
    rows: Option<u16>,
    text: Option<String>,
    #[serde(default)]
    run: bool,
}

pub(super) async fn companion(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<CompanionRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    match request.text {
        Some(text) => {
            let outcome = blocking(move || {
                hub.send_to_companion(&id, &text, request.run, request.cols, request.rows)
            })
            .await?;
            let status = if outcome.created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            Ok((status, Json(outcome)).into_response())
        }
        None => {
            let (view, created) =
                blocking(move || hub.companion(&id, request.cols, request.rows)).await?;
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            Ok((status, Json(view)).into_response())
        }
    }
}

#[derive(Deserialize)]
pub(super) struct PlanQuery {
    folder: Option<String>,
    task: Option<String>,
    base: Option<String>,
    kind: Option<String>,
}

pub(super) async fn plan(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<PlanQuery>,
) -> ApiResult<Response> {
    let Some(folder) = query.folder.filter(|f| !f.trim().is_empty()) else {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "folder is required",
        ));
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let folder = expand_home(&PathBuf::from(folder.trim()), home.as_deref());
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || {
        let kind = query.kind.as_deref().and_then(SessionKind::parse);
        Ok(hub.worktree_plan(&folder, kind, query.task.as_deref(), query.base.as_deref()))
    })
    .await?;
    Ok(Json(view).into_response())
}
