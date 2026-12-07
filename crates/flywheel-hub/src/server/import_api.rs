use super::ApiQuery;
use super::{ApiJson, ApiResult, AppState, blocking, error_response};
use crate::state::expand_home;
use crate::util::Canonical;
use crate::vscode::{self, DEFAULT_SEARCH_DEPTH, ResolveEnv};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct ImportRequest {
    path: PathBuf,
    name: Option<String>,
    #[serde(default)]
    update: bool,
}

pub(super) async fn import_workspace(
    State(app): State<AppState>,
    ApiJson(request): ApiJson<ImportRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let report = blocking(move || {
        hub.import_code_workspace(&request.path, request.name.as_deref(), request.update)
    })
    .await?;
    let status = if report.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(report)).into_response())
}

#[derive(Deserialize)]
pub(super) struct FindQuery {
    root: Option<String>,
}

pub(super) async fn find_code_workspaces(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<FindQuery>,
) -> Response {
    let env = ResolveEnv::current();
    let root = match query
        .root
        .as_deref()
        .map(str::trim)
        .filter(|r| !r.is_empty())
    {
        Some(raw) => expand_home(&PathBuf::from(raw), env.home.as_deref()),
        None => match app.hub.import_root() {
            Some(root) => root,
            None => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "no search root: pass root (HOME is not set)",
                );
            }
        },
    };
    if !root.is_absolute() {
        return error_response(
            StatusCode::BAD_REQUEST,
            &format!("search root {} must be absolute", root.display()),
        );
    }
    if !root.is_dir() {
        return error_response(
            StatusCode::BAD_REQUEST,
            &format!("search root {} is not a directory", root.display()),
        );
    }
    let hub = Arc::clone(&app.hub);
    let listed = tokio::task::spawn_blocking(move || {
        let found = vscode::discover(&root, DEFAULT_SEARCH_DEPTH);
        let workspaces = hub.workspaces();
        let files: Vec<Value> = found
            .files
            .iter()
            .map(|file| match vscode::read(file, &env) {
                Ok(parsed) => json!({
                    "path": file,
                    "name": parsed.name,
                    "folders": parsed.folders.len(),
                    "paths": parsed
                        .folders
                        .iter()
                        .map(|f| f.path.canonical().unwrap_or_else(|_| f.path.clone()))
                        .collect::<Vec<_>>(),
                    "skipped": parsed.skipped.len(),
                    "workspace_id": workspaces
                        .iter()
                        .find(|w| w.name == parsed.name)
                        .map(|w| w.id.clone()),
                }),
                Err(error) => json!({
                    "path": file,
                    "name": vscode::default_name(file),
                    "error": error,
                }),
            })
            .collect();
        json!({
            "root": root,
            "depth": DEFAULT_SEARCH_DEPTH,
            "files": files,
            "truncated": found.truncated,
        })
    })
    .await;
    match listed {
        Ok(body) => Json(body).into_response(),
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {e}"),
        ),
    }
}
