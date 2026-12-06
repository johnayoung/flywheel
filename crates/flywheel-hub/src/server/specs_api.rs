//! Specs over HTTP (see [`crate::specs`]): `GET|POST /api/specs` (the
//! list; start a spec session), `GET /api/specs/{id}` (one, whole), and
//! `POST /api/specs/{id}/{answer|discuss|submit|approve|resume|retry|withdraw|reopen}`.

use super::{ApiJson, ApiResult, AppState, blocking};
use crate::agent::SessionKind;
use crate::hub::HubError;
use crate::state::StateError;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

pub(super) async fn list(State(app): State<AppState>) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let rows = blocking(move || hub.specs_list()).await?;
    Ok(Json(rows).into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct StartBody {
    request: String,
    folder: PathBuf,
    #[serde(default)]
    kind: Option<SessionKind>,
}

pub(super) async fn start(
    State(app): State<AppState>,
    headers: HeaderMap,
    ApiJson(body): ApiJson<StartBody>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    // An agent session's own credential makes it the poster; a login, the
    // hub token, or a peer is the operator.
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let agent = header(crate::agent::SESSION_HEADER).zip(header(crate::agent::SECRET_HEADER));
    let started = blocking(move || {
        let poster = hub.spec_poster(agent.as_ref().map(|(s, k)| (s.as_str(), k.as_str())));
        hub.spec_start(&body.request, &body.folder, body.kind, &poster)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(started)).into_response())
}

pub(super) async fn get(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.spec_view(&id)).await?;
    Ok(Json(view).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub(super) struct ActBody {
    #[serde(default)]
    qid: String,
    #[serde(default)]
    choice: Option<usize>,
    #[serde(default)]
    own: Option<String>,
    #[serde(default)]
    text: String,
    /// `approve`: the task count the operator confirmed.
    #[serde(default)]
    confirm: Option<usize>,
}

/// `POST /api/specs/{id}/{action}`: `answer` `{qid, choice?|own?}`,
/// `discuss` `{qid, text}`, `submit`, `approve` `{confirm}`, `resume`, `retry`,
/// `withdraw`, or `reopen` (no body).
pub(super) async fn act(
    State(app): State<AppState>,
    Path((id, action)): Path<(String, String)>,
    raw: axum::body::Bytes,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    // submit, approve, and resume take no body.
    let body: ActBody = if raw.iter().all(u8::is_ascii_whitespace) {
        ActBody::default()
    } else {
        serde_json::from_slice(&raw).map_err(|e| {
            super::ApiError(HubError::from(StateError::Invalid(format!(
                "the request body: {e}"
            ))))
        })?
    };
    let flywheel = app.options.flywheel.clone();
    let view = blocking(move || match action.as_str() {
        "answer" => hub.spec_answer(&id, &body.qid, body.choice, body.own),
        "discuss" => hub.spec_discuss(&id, &body.qid, &body.text),
        "submit" => hub.spec_submit(&id),
        "resume" => hub.spec_resume(&id),
        "retry" => hub.spec_retry(&id),
        "withdraw" => hub.spec_withdraw(&id),
        "reopen" => hub.spec_reopen(&id),
        "approve" => {
            hub.spec_approve_check(&id, body.confirm)?;
            let Some(flywheel) = flywheel else {
                return Err(HubError::from(StateError::Invalid(
                    "approving exports the spec and writes its tasks to its project, and this \
                     hub runs without flywheel"
                        .into(),
                )));
            };
            hub.spec_approve(
                &id,
                body.confirm,
                &crate::hub::ViaProvider(flywheel.provider().as_ref()),
            )
        }
        other => Err(HubError::from(StateError::NotFound(format!(
            "spec action {other:?} (answer, discuss, submit, approve, resume, retry, withdraw, reopen)"
        )))),
    })
    .await?;
    Ok(Json(view).into_response())
}
