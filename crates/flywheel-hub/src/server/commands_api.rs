use super::ApiQuery;
use super::{ApiJson, ApiResult, AppState, blocking, error_response, text};
use crate::commands::Command;
use crate::replies::{AgentReply, ReplyView};
use crate::transcript::{CommandFilter, MAX_COMMANDS, MAX_REPLIES, is_fresh};
use axum::Json;
use axum::extract::ws::Message;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub const DEFAULT_LIMIT: usize = 50;

#[derive(Deserialize)]
pub(super) struct CommandsQuery {
    limit: Option<String>,
    all: Option<String>,
}

pub(super) async fn list_commands(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<CommandsQuery>,
) -> ApiResult<Response> {
    let limit = match query.limit.as_deref() {
        None => DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_COMMANDS).contains(&n) => n,
            _ => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("limit must be an integer between 1 and {MAX_COMMANDS}"),
                ));
            }
        },
    };
    let all = match super::query_flag("all", query.all.as_deref()) {
        Ok(all) => all,
        Err(message) => return Ok(error_response(StatusCode::BAD_REQUEST, &message)),
    };
    let hub = Arc::clone(&app.hub);
    let list = blocking(move || hub.commands(&id, CommandFilter { all, limit })).await?;
    Ok(Json(list).into_response())
}

pub const DEFAULT_REPLIES: usize = 20;

#[derive(Deserialize)]
pub(super) struct RepliesQuery {
    limit: Option<String>,
}

pub(super) async fn list_replies(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<RepliesQuery>,
) -> ApiResult<Response> {
    let limit = match query.limit.as_deref() {
        None => DEFAULT_REPLIES,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_REPLIES).contains(&n) => n,
            _ => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("limit must be an integer between 1 and {MAX_REPLIES}"),
                ));
            }
        },
    };
    let hub = Arc::clone(&app.hub);
    let list = blocking(move || hub.replies(&id, limit)).await?;
    Ok(Json(list).into_response())
}

#[derive(Deserialize)]
pub(super) struct PasteRequest {
    text: String,
    #[serde(default)]
    run: bool,
}

pub(super) async fn paste(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<PasteRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let outcome = blocking(move || hub.paste(&id, &request.text, request.run)).await?;
    Ok(Json(outcome).into_response())
}

pub(super) fn event_message(session_id: &str, mut added: Vec<Command>) -> Message {
    added.reverse();
    let fresh = added.first().is_some_and(is_fresh);
    text(json!({
        "type": "commands",
        "session_id": session_id,
        "fresh": fresh,
        "commands": added,
    }))
}

pub(super) fn replies_message(session_id: &str, added: Vec<AgentReply>) -> Message {
    let replies: Vec<ReplyView> = added.into_iter().rev().map(ReplyView::from).collect();
    text(json!({
        "type": "replies",
        "session_id": session_id,
        "replies": replies,
    }))
}
