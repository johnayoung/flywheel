//! Sessions: `/api/sessions` (list, get, create, rename, kill, restart),
//! the agent kinds, folder checks, a session's screen text, and typed input.

use super::ApiQuery;
use super::{ApiError, ApiJson, ApiResult, AppState, MAX_SCREEN_LINES, blocking, error_response};
use crate::hub::{CreateSession, HubError, Opened};
use crate::pty::WriteOutcome;
use crate::state::{is_git_root, validate_folder};
use crate::vt::{DEFAULT_RECENT_LINES, TextSource};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

#[derive(Deserialize)]
pub(super) struct SessionFilter {
    workspace_id: Option<String>,
    /// Label terms, comma-separated (`team=web,fw.state=done|blocked`).
    label: Option<String>,
}

pub(super) async fn list_sessions(
    State(app): State<AppState>,
    ApiQuery(filter): ApiQuery<SessionFilter>,
) -> ApiResult<Response> {
    let terms =
        crate::labels::parse_terms(&[filter.label.unwrap_or_default()]).map_err(HubError::from)?;
    let hub = Arc::clone(&app.hub);
    let workspace = filter.workspace_id;
    let sessions =
        blocking(move || Ok(hub.sessions_labelled(workspace.as_deref(), &terms))).await?;
    Ok(Json(json!({ "sessions": sessions })).into_response())
}

/// `PATCH /api/sessions/{id}/labels`: `{"labels":{key: value|null}}`,
/// when `if` (the one key's value now) or `if_unset` holds.
#[derive(Deserialize)]
pub(super) struct LabelsPatch {
    labels: crate::labels::Change,
    #[serde(default, rename = "if")]
    if_value: Option<String>,
    #[serde(default)]
    if_unset: bool,
}

pub(super) async fn get_labels(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let record = app.hub.session(&id)?.record;
    let state = app
        .hub
        .fleet_states(&[record.id.as_str()])
        .remove(&record.id);
    Ok(Json(json!({ "labels": record.labels, "state": state })).into_response())
}

pub(super) async fn patch_labels(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<LabelsPatch>,
) -> ApiResult<Response> {
    let cond = match (patch.if_value, patch.if_unset) {
        (Some(_), true) => {
            return Err(HubError::from(crate::state::StateError::Invalid(
                "give if or if_unset, not both".into(),
            ))
            .into());
        }
        (Some(value), false) => Some(crate::labels::Cond::Is(value)),
        (None, true) => Some(crate::labels::Cond::Unset),
        (None, false) => None,
    };
    let hub = Arc::clone(&app.hub);
    let labels = blocking(move || hub.set_labels(&id, &patch.labels, cond.as_ref(), false)).await?;
    Ok(Json(json!({ "labels": labels })).into_response())
}

pub(super) async fn get_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    Ok(Json(app.hub.session(&id)?).into_response())
}

pub(super) async fn create_session(
    State(app): State<AppState>,
    ApiJson(request): ApiJson<CreateSession>,
) -> ApiResult<Response> {
    // A parent on another hub only from a hub registered here (whose
    // machine link carries the child's messages back).
    if let Some(parent) = &request.parent
        && app.machines.by_hub_id(&parent.hub_id).is_none()
    {
        return Ok(error_response(
            StatusCode::FORBIDDEN,
            &format!(
                "hub {} is not a machine of this hub: `fw hub machine add` it here first",
                parent.hub_id
            ),
        ));
    }
    let hub = Arc::clone(&app.hub);
    Ok(match blocking(move || hub.open_session(request)).await? {
        Opened::Started(view) => (StatusCode::CREATED, Json(view)).into_response(),
        // An agent session's start that waits on the operator.
        Opened::Waiting { from, request } => (
            StatusCode::ACCEPTED,
            Json(json!({ "waiting": request, "opened_by": from })),
        )
            .into_response(),
    })
}

#[derive(Deserialize)]
pub(super) struct SessionPatch {
    name: Option<String>,
}

pub(super) async fn update_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<SessionPatch>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || match patch.name {
        Some(name) => hub.rename_session(&id, &name),
        None => Ok(hub.session(&id)?),
    })
    .await?;
    Ok(Json(view).into_response())
}

pub(super) async fn list_kinds(State(app): State<AppState>) -> Response {
    let hub = Arc::clone(&app.hub);
    match tokio::task::spawn_blocking(move || hub.kinds()).await {
        Ok(kinds) => Json(json!({ "kinds": kinds })).into_response(),
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {e}"),
        ),
    }
}

#[derive(Deserialize)]
pub(super) struct RepoQuery {
    path: Option<String>,
}

/// Validate one candidate folder path for the workspace form: always 200,
/// `{"ok":true,"path":canonical,"git":bool}` or `{"ok":false,"error":...}`
/// (a missing or blank `path` included).
pub(super) async fn check_folder(ApiQuery(query): ApiQuery<RepoQuery>) -> Response {
    let Some(path) = query.path.filter(|p| !p.trim().is_empty()) else {
        return Json(json!({ "ok": false, "error": "path is required" })).into_response();
    };
    let raw = std::path::PathBuf::from(path.trim());
    let result = tokio::task::spawn_blocking(move || {
        validate_folder(&raw).map(|path| {
            let git = is_git_root(&path);
            (path, git)
        })
    })
    .await;
    match result {
        Ok(Ok((path, git))) => {
            Json(json!({ "ok": true, "path": path, "git": git })).into_response()
        }
        Ok(Err(e)) => Json(json!({ "ok": false, "error": e.to_string() })).into_response(),
        Err(e) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {e}"),
        ),
    }
}

pub(super) async fn kill_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    // The operator's force: recorded as ended by the operator.
    blocking(move || hub.operator_kill(&id)).await?;
    Ok(StatusCode::ACCEPTED.into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct RestartRequest {
    cols: Option<u16>,
    rows: Option<u16>,
    /// Set instead of relaunching: opt it out of relaunches after hub
    /// upgrades (`true`) or back in.
    never: Option<bool>,
}

pub(super) async fn restart_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<RestartRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || match request.never {
        Some(never) => hub.set_never_relaunch(&id, never),
        None => hub.restart_session(&id, request.cols, request.rows),
    })
    .await?;
    Ok(Json(view).into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct RelaunchAllRequest {
    /// Update Claude Code first (`claude update`).
    #[serde(default)]
    update: bool,
    /// Only sessions of these kinds; default: every agent kind.
    #[serde(default)]
    kinds: Vec<crate::agent::SessionKind>,
    /// Only these sessions (ids); default: every running agent session.
    #[serde(default)]
    ids: Vec<String>,
    /// Do not wait for the processes their agents started (they go with
    /// them); still never mid-turn.
    #[serde(default)]
    now: bool,
}

/// Relaunch every running agent session (or those `ids`) in place at its
/// next safe point, resuming its conversation; Claude Code updated first
/// on `update`.
pub(super) async fn relaunch_all(
    State(app): State<AppState>,
    ApiJson(request): ApiJson<RelaunchAllRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let done = blocking(move || {
        hub.relaunch_every(request.update, (&request.kinds, &request.ids), request.now)
    })
    .await?;
    Ok(Json(done).into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct ContinueRequest {
    /// The new session's first prompt; default: the pending handoff's.
    prompt: Option<String>,
    /// The pending handoff to start (its id); default: the only one.
    handoff: Option<String>,
    /// The new session's name; default: the handoff's, else the old
    /// session's numbered on.
    name: Option<String>,
    /// Start it although an earlier successor still runs (else 409).
    #[serde(default)]
    another: bool,
}

/// Start a new session that continues an agent session's work (its
/// handoff accepted): 201 with the new session.
pub(super) async fn continue_session(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<ContinueRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || {
        hub.continue_session(
            &id,
            request.prompt.as_deref(),
            request.handoff.as_deref(),
            request.name.as_deref(),
            request.another,
        )
    })
    .await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

#[derive(Deserialize, Default)]
pub(super) struct StartApproval {
    /// The new session's first prompt; default: the one asked for.
    prompt: Option<String>,
    /// Its name; default: the one asked for.
    name: Option<String>,
}

/// Start a session an agent asked to start: 201 with the new session.
pub(super) async fn approve_start(
    State(app): State<AppState>,
    Path((id, start)): Path<(String, String)>,
    ApiJson(request): ApiJson<StartApproval>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || {
        hub.approve_start(
            &id,
            &start,
            request.prompt.as_deref(),
            request.name.as_deref(),
        )
    })
    .await?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

/// Decline a session an agent asked to start: 204.
pub(super) async fn decline_start(
    State(app): State<AppState>,
    Path((id, start)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    blocking(move || hub.decline_start(&id, &start)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Start an end (or replacement) an agent asked for: 200 with the
/// session being ended.
pub(super) async fn approve_end(
    State(app): State<AppState>,
    Path((id, end)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.approve_end(&id, &end)).await?;
    Ok(Json(view).into_response())
}

/// Decline an end an agent asked for: 204.
pub(super) async fn decline_end(
    State(app): State<AppState>,
    Path((id, end)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    blocking(move || hub.decline_end(&id, &end)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Call off a session's end in progress: 200 with the session.
pub(super) async fn cancel_ending(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.cancel_ending(&id)).await?;
    Ok(Json(view).into_response())
}

#[derive(Deserialize)]
pub(super) struct StartPolicyRequest {
    /// `ask`, `allowed`, `off`, or `default` (the hub's).
    policy: String,
}

/// Set whether a session's agent may start sessions: the session.
pub(super) async fn set_start_policy(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<StartPolicyRequest>,
) -> ApiResult<Response> {
    let policy = match request.policy.trim() {
        "default" => None,
        raw => Some(
            crate::state::StartPolicy::parse(raw)
                .map_err(|why| HubError::from(crate::state::StateError::Invalid(why)))?,
        ),
    };
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.set_start_policy(&id, policy)).await?;
    Ok(Json(view).into_response())
}

#[derive(Deserialize)]
pub(super) struct OwnerRequest {
    /// The agent session to put it under (id or name); null: back under
    /// whoever opened it.
    owner: Option<String>,
}

/// Put a session under a lead (or back under its opener): the session.
pub(super) async fn set_owner(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<OwnerRequest>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    let view = blocking(move || hub.set_owner(&id, request.owner.as_deref())).await?;
    Ok(Json(view).into_response())
}

/// Dismiss a pending handoff unstarted: 204.
pub(super) async fn dismiss_handoff(
    State(app): State<AppState>,
    Path((id, handoff)): Path<(String, String)>,
) -> ApiResult<Response> {
    let hub = Arc::clone(&app.hub);
    blocking(move || hub.dismiss_handoff(&id, &handoff)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
pub(super) struct ScreenQuery {
    source: Option<String>,
    /// Parsed by hand so a bad value gets the API's JSON error.
    lines: Option<String>,
}

/// The rendered text of a session's terminal: `source=visible` (default)
/// is the screen's rows; `source=recent` the last `lines` logical lines of
/// scrollback plus screen.
pub(super) async fn session_screen(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(query): ApiQuery<ScreenQuery>,
) -> ApiResult<Response> {
    // An unknown session is a 404 whatever the options say.
    let label = app.hub.session(&id)?.record.label();
    let lines = match query.lines.as_deref() {
        None => DEFAULT_RECENT_LINES,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if (1..=MAX_SCREEN_LINES).contains(&n) => n,
            _ => {
                return Ok(error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("lines must be an integer between 1 and {MAX_SCREEN_LINES}"),
                ));
            }
        },
    };
    let source = match query.source.as_deref().unwrap_or("visible") {
        "visible" if query.lines.is_some() => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                "lines applies to source=recent only (visible is always the whole screen)",
            ));
        }
        "visible" => TextSource::Visible,
        "recent" => TextSource::Recent { lines },
        other => {
            return Ok(error_response(
                StatusCode::BAD_REQUEST,
                &format!("unknown source {other:?} (visible or recent)"),
            ));
        }
    };
    let Some(session) = app.hub.live_session(&id) else {
        return Ok(error_response(
            StatusCode::NOT_FOUND,
            &format!("session {label} has no terminal on this server"),
        ));
    };
    let text = blocking(move || Ok(session.screen_text(source))).await?;
    let source = match source {
        TextSource::Visible => "visible",
        TextSource::Recent { .. } => "recent",
    };
    let mut body =
        serde_json::to_value(text).map_err(|e| ApiError(HubError::Internal(e.to_string())))?;
    body["source"] = json!(source);
    Ok(Json(body).into_response())
}

#[derive(Deserialize)]
pub(super) struct InputRequest {
    #[serde(default)]
    data: String,
    /// Send `data` the way a terminal pastes it: newlines as `CR`, wrapped
    /// in bracketed-paste markers when the program enabled them.
    #[serde(default)]
    paste: bool,
    /// Press Enter afterwards (a separate `CR`, [`ENTER_DELAY`](crate::pty::ENTER_DELAY) later).
    #[serde(default)]
    enter: bool,
}

fn input_refused(outcome: WriteOutcome, label: &str) -> Option<Response> {
    match outcome {
        WriteOutcome::Queued => None,
        WriteOutcome::Closed => Some(error_response(
            StatusCode::CONFLICT,
            &format!("session {label} has exited"),
        )),
        WriteOutcome::Backlogged => Some(error_response(
            StatusCode::CONFLICT,
            "input dropped: the terminal is not reading its input",
        )),
        WriteOutcome::HandingOff => Some(error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "input dropped: the hub is handing over to a new process; retry",
        )),
    }
}

/// Type into a session (for scripts and `fw hub send`): `data` as is, or
/// pasted (`paste`), then optionally Enter. Answers
/// `{"bytes","bracketed"}`.
pub(super) async fn session_input(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiJson(request): ApiJson<InputRequest>,
) -> ApiResult<Response> {
    let view = app.hub.session(&id)?;
    let label = view.record.label();
    let Some(session) = app.hub.live_session(&id) else {
        return Ok(error_response(
            StatusCode::CONFLICT,
            &format!("session {label} has no terminal on this server"),
        ));
    };
    if session.exit_info().is_some() {
        return Ok(error_response(
            StatusCode::CONFLICT,
            &format!("session {label} has exited"),
        ));
    }
    if request.data.is_empty() && !request.enter {
        return Ok(error_response(
            StatusCode::BAD_REQUEST,
            "nothing to send: give data and/or enter",
        ));
    }
    let bracketed = request.paste && session.bracketed_paste();
    let bytes = if request.paste {
        crate::pty::paste_bytes(&request.data, bracketed)
    } else {
        request.data.into_bytes()
    };
    app.hub.note_typing(&id, &bytes);
    if request.enter {
        app.hub.note_typing(&id, b"\r");
    }
    // Text and Enter under the paste turn: no queued prompt (or other
    // paste) writes between them.
    let hub = Arc::clone(&app.hub);
    let record = view.record.clone();
    let enter = request.enter;
    let written = blocking(move || {
        let _turn = hub.queue_runtime().paste_turn();
        let mut sent = bytes.len();
        if !bytes.is_empty() {
            let outcome = session.write(bytes);
            if outcome != WriteOutcome::Queued {
                return Ok(Err(outcome));
            }
        }
        if enter {
            if sent > 0 {
                std::thread::sleep(crate::pty::ENTER_DELAY);
            }
            let outcome = session.write(b"\r".to_vec());
            if outcome != WriteOutcome::Queued {
                return Ok(Err(outcome));
            }
            sent += 1;
            // A command may have run: its git badge is looked at shortly.
            hub.nudge_badge_soon(&record);
        }
        Ok(Ok(sent))
    })
    .await?;
    let sent = match written {
        Ok(sent) => sent,
        Err(outcome) => {
            return Ok(input_refused(outcome, &label).unwrap_or_else(|| {
                error_response(StatusCode::INTERNAL_SERVER_ERROR, "input not written")
            }));
        }
    };
    Ok(Json(json!({ "bytes": sent, "bracketed": bracketed })).into_response())
}
