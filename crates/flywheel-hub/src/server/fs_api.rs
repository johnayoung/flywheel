use super::{ApiQuery, AppState, error_response};
use crate::fsbrowse::{self, BrowseError, MAX_ENTRIES, MAX_SUGGESTIONS, ScanBounds};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct DirsQuery {
    path: Option<String>,
    prefix: Option<String>,
}

pub(super) async fn dirs(ApiQuery(query): ApiQuery<DirsQuery>) -> Response {
    let listed = tokio::task::spawn_blocking(move || {
        let home = crate::config::home_dir();
        fsbrowse::list_dirs(
            query.path.as_deref().unwrap_or_default(),
            query.prefix.as_deref(),
            home.as_deref(),
            MAX_ENTRIES,
        )
    })
    .await;
    match listed {
        Ok(Ok(listing)) => Json(listing).into_response(),
        Ok(Err(error)) => {
            let status = match error {
                BrowseError::NotFound(_) => StatusCode::NOT_FOUND,
                _ => StatusCode::BAD_REQUEST,
            };
            error_response(status, &error.to_string())
        }
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {e}"),
        ),
    }
}

pub(super) async fn suggestions(State(app): State<AppState>) -> Response {
    let hub = Arc::clone(&app.hub);
    let cache = Arc::clone(&app.repo_scan);
    let found = tokio::task::spawn_blocking(move || {
        let used = hub.used_folders();
        let home = crate::config::home_dir();
        let scan = match &home {
            Some(home) => cache.get(home, ScanBounds::DEFAULT),
            None => Arc::default(),
        };
        json!({
            "home": home,
            "suggestions": fsbrowse::suggestions(&used, &scan, MAX_SUGGESTIONS),
            "roots": scan.roots,
            "truncated": scan.truncated,
        })
    })
    .await;
    match found {
        Ok(body) => Json(body).into_response(),
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {e}"),
        ),
    }
}
