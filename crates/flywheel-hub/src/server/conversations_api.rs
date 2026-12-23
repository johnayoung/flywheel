use super::ApiQuery;
use super::{ApiJson, ApiResult, AppState, blocking, error_response};
use crate::accounts::{AccountError, Store};
use crate::agent::SessionKind;
use crate::conversations::{DEFAULT_LIMIT, MAX_LIMIT};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct ConversationsQuery {
    kind: SessionKind,
    #[serde(default)]
    folder: Option<PathBuf>,
    #[serde(default)]
    limit: Option<usize>,
}

pub(super) async fn list(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<ConversationsQuery>,
) -> ApiResult<Response> {
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT);
    if !(1..=MAX_LIMIT).contains(&limit) {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            &format!("limit must be between 1 and {MAX_LIMIT}"),
        ));
    }
    let hub = Arc::clone(&app.hub);
    let list = blocking(move || hub.conversations(&id, query.folder.as_deref(), query.kind, limit))
        .await?;
    Ok(Json(json!({ "conversations": list })).into_response())
}

pub(super) async fn accounts(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let listed = blocking(move || Ok(hub.claude_accounts())).await?;
    Ok(Json(listed).into_response())
}

#[derive(Deserialize)]
pub(super) struct AccountBody {
    name: String,
    token: String,
    #[serde(default)]
    replace: bool,
}

pub(super) async fn agent_accounts(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let agents = blocking(move || Ok(hub.agent_accounts())).await?;
    Ok(Json(json!({ "agents": agents })).into_response())
}

#[derive(Deserialize)]
pub(super) struct ModelsQuery {
    #[serde(default)]
    kind: Option<SessionKind>,
    #[serde(default)]
    account: Option<String>,
}

pub(super) async fn agent_models(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<ModelsQuery>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let agents = blocking(move || hub.agent_models(query.kind, query.account.as_deref())).await?;
    Ok(Json(json!({ "agents": agents })).into_response())
}

fn account_kind(name: &str) -> Result<SessionKind, AccountError> {
    let kind = SessionKind::parse(name)
        .filter(|k| k.is_agent())
        .ok_or_else(|| {
            AccountError::NotFound(format!("no agent {name:?}: {}", crate::agent::agents_or()))
        })?;
    if crate::accounts::store_of(kind).is_none() {
        return Err(AccountError::Invalid(crate::accounts::unsupported(kind)));
    }
    Ok(kind)
}

#[derive(Deserialize)]
pub(super) struct AgentAccountBody {
    name: String,
    token: Option<String>,
    #[serde(default)]
    replace: bool,
}

pub(super) async fn add_agent_account(
    State(app): State<AppState>,
    Path(kind): Path<String>,
    ApiJson(body): ApiJson<AgentAccountBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let result = blocking(move || {
        let name = body.name.trim();
        Ok(account_kind(&kind).and_then(|kind| {
            match crate::accounts::store_of(kind) {
                Some(Store::Home) => hub.add_codex_login(name)?,
                _ => crate::accounts::add(
                    hub.state_dir(),
                    name,
                    body.token.as_deref().unwrap_or_default(),
                    body.replace,
                )?,
            }
            Ok(hub.account_named(kind, name))
        }))
    })
    .await?;
    Ok(match result {
        Ok(account) => (StatusCode::CREATED, Json(json!(account))).into_response(),
        Err(e) => account_error(&e),
    })
}

pub(super) async fn agent_account(
    State(app): State<AppState>,
    Path((kind, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let result = blocking(move || {
        Ok(account_kind(&kind).and_then(|kind| {
            hub.account_named(kind, &name).ok_or_else(|| {
                AccountError::NotFound(format!("no {} account {name:?}", kind.as_str()))
            })
        }))
    })
    .await?;
    Ok(match result {
        Ok(account) => Json(json!(account)).into_response(),
        Err(e) => account_error(&e),
    })
}

pub(super) async fn remove_agent_account(
    State(app): State<AppState>,
    Path((kind, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let result = blocking(move || {
        Ok(
            account_kind(&kind).and_then(|kind| match crate::accounts::store_of(kind) {
                Some(Store::Home) => {
                    crate::accounts::codex::remove(hub.state_dir(), &name, hub.codex_program())
                }
                _ => crate::accounts::remove(hub.state_dir(), &name),
            }),
        )
    })
    .await?;
    Ok(match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => account_error(&e),
    })
}

fn account_error(e: &AccountError) -> Response {
    let status = match e {
        AccountError::Invalid(_) => StatusCode::BAD_REQUEST,
        AccountError::NotFound(_) => StatusCode::NOT_FOUND,
        AccountError::Exists(_) | AccountError::InUse(_) => StatusCode::CONFLICT,
        AccountError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    error_response(status, &e.to_string())
}

pub(super) async fn add_account(
    State(app): State<AppState>,
    ApiJson(body): ApiJson<AccountBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let name = body.name.trim().to_owned();
    let result = blocking(move || {
        Ok(
            crate::accounts::add(hub.state_dir(), &name, &body.token, body.replace).map(|()| {
                crate::accounts::list(hub.state_dir())
                    .into_iter()
                    .find(|a| a.name == name)
            }),
        )
    })
    .await?;
    Ok(match result {
        Ok(account) => (StatusCode::CREATED, Json(json!(account))).into_response(),
        Err(e) => account_error(&e),
    })
}

pub(super) async fn remove_account(
    State(app): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let result = blocking(move || Ok(crate::accounts::remove(hub.state_dir(), &name))).await?;
    Ok(match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => account_error(&e),
    })
}
