use super::{AppState, error_response};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

pub(super) async fn status(State(app): State<AppState>) -> Response {
    let push = app.options.notifier.as_ref().map(|notifier| {
        let config = notifier.config();
        json!({
            "host": config.host(),
            "events": config.events(),
            "debounce_secs": config.debounce.as_secs(),
            "settle_secs": config.settle.as_secs(),
            "detail": config.detail,
        })
    });
    Json(json!({ "push": push })).into_response()
}

pub(super) async fn test(State(app): State<AppState>) -> Response {
    let Some(notifier) = app.options.notifier.clone() else {
        return error_response(
            StatusCode::CONFLICT,
            "push notifications are off: start the hub with --notify-url or <state-dir>/notify.toml",
        );
    };
    match notifier.send_test().await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error_response(StatusCode::BAD_GATEWAY, &e),
    }
}
