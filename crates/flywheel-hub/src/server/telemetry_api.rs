//! Session telemetry over HTTP (see [`crate::telemetry`]).
//!
//! What agent sessions send, authenticated by the session's own report
//! secret in [`crate::agent::SECRET_HEADER`] (no login, no cookie; these
//! two routes sit outside the origin guard, whose business is browsers):
//!
//! * `POST /api/telemetry/hook`: one Claude Code hook's JSON. An empty
//!   200 tells Claude Code the hook passed; the hub never blocks a tool.
//! * `POST /api/telemetry/mcp`: the agent tools (an MCP server).
//! * `POST /api/telemetry/capture`: a hook of a run the hub did not start,
//!   with the capture token (see [`crate::hub`]'s capture).
//!
//! What the UI, the CLI, and other hubs read and write, with the hub's
//! credential (a peer's included):
//!
//! * `GET /api/telemetry/fleet`: the fleet board, one page.
//! * `GET /api/telemetry/lanes`: the fleet in lanes (needs you, moving,
//!   waiting on time, finished, idle), grouped by project.
//! * `GET /api/telemetry/insights`: where time and money went.
//! * `GET /api/telemetry/sessions/{id}`: one session in full.
//! * `GET /api/telemetry/sessions/{id}/events`: its event log, paged.
//! * `GET /api/telemetry/capture/hooks`: the user-level hooks
//!   `fw hub capture install` writes.
//! * `POST /api/telemetry/batch`: another hub's events (a collector's
//!   intake; see [`crate::telemetry::forward`]).

use super::{ApiQuery, AppState, BodyBound, error_response};
use crate::agent::{BATCH_HEADER, BUDGET_HEADER, CAPTURE_HEADER, SECRET_HEADER, SESSION_HEADER};
use crate::hub::{CaptureFrom, CaptureRefused};
use crate::telemetry::{FleetQuery, What, forward, mcp, station};
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// What an agent may send in one request: a hook's payload carries the
/// tool's whole output (it is cut down before it is kept).
pub(super) const AGENT_BODY: BodyBound = BodyBound {
    limit: 8 * 1024 * 1024,
    timeout: Duration::from_secs(10),
};
/// The most one batch may be on the wire, and inflated.
pub(super) const BATCH_WIRE_MAX: usize = 8 * 1024 * 1024;
const BATCH_INFLATED_MAX: usize = 64 * 1024 * 1024;
/// The fleet board looks back this far unless asked (hours).
const DEFAULT_FLEET_HOURS: i64 = 24;
const DEFAULT_FLEET_LIMIT: usize = 200;
const DEFAULT_EVENTS_LIMIT: usize = 200;

/// The session and secret an agent's request names itself with.
fn agent_of(headers: &HeaderMap) -> Option<(String, String)> {
    let value = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    Some((value(SESSION_HEADER)?, value(SECRET_HEADER)?))
}

fn unnamed() -> Response {
    error_response(
        StatusCode::UNAUTHORIZED,
        "an agent session names itself with the x-flywheel-session and x-flywheel-secret \
         headers its hub gave it",
    )
}

pub(super) async fn hook(State(app): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some((session, secret)) = agent_of(&headers) else {
        return unnamed();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "the hook payload is not JSON");
    };
    let hub = Arc::clone(&app.hub);
    // Off the async workers: a report reads transcripts and saves state.
    let handled =
        tokio::task::spawn_blocking(move || hub.hook_report(&session, &secret, payload)).await;
    match handled {
        // No body: Claude Code reads an empty 2xx as "the hook passed".
        Ok(Ok(())) => StatusCode::OK.into_response(),
        Ok(Err(message)) => error_response(StatusCode::FORBIDDEN, &message),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        ),
    }
}

pub(super) async fn capture(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let value = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    };
    let Some(token) = value(CAPTURE_HEADER) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "a captured run's hook carries the x-flywheel-capture token `fw hub capture install` \
             wrote",
        );
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
        return error_response(StatusCode::BAD_REQUEST, "the hook payload is not JSON");
    };
    let from = CaptureFrom {
        parent: value(SESSION_HEADER),
        batch: value(BATCH_HEADER),
        budget: value(BUDGET_HEADER),
    };
    let hub = Arc::clone(&app.hub);
    // Off the async workers: pricing a run reads its transcript.
    let handled =
        tokio::task::spawn_blocking(move || hub.capture_report(&token, from, payload)).await;
    match handled {
        Ok(Ok(())) => StatusCode::OK.into_response(),
        Ok(Err(CaptureRefused::Token)) => error_response(
            StatusCode::UNAUTHORIZED,
            "the capture token is not this hub's: run `fw hub capture install` again",
        ),
        Ok(Err(CaptureRefused::Payload(why))) => {
            error_response(StatusCode::BAD_REQUEST, &format!("the hook payload {why}"))
        }
        Ok(Err(CaptureRefused::Hub(why))) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &why)
        }
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        ),
    }
}

pub(super) async fn capture_hooks(State(app): State<AppState>) -> Response {
    let hub = Arc::clone(&app.hub);
    match tokio::task::spawn_blocking(move || hub.capture_hooks()).await {
        Ok(Ok(settings)) => Json(settings).into_response(),
        Ok(Err(why)) => error_response(StatusCode::SERVICE_UNAVAILABLE, &why),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        ),
    }
}

pub(super) async fn progress_tool(
    State(app): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((session, secret)) = agent_of(&headers) else {
        return unnamed();
    };
    if !app.hub.agent_authenticated(&session, &secret) {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "the secret does not match that session",
        );
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return Json(json!({
            "jsonrpc": "2.0", "id": null,
            "error": { "code": -32700, "message": "parse error" },
        }))
        .into_response();
    };
    let host = AgentHost {
        hub: Arc::clone(&app.hub),
        machines: Arc::clone(&app.machines),
        session,
    };
    // The acting tools take the hub's locks: off the async runtime.
    let answered = tokio::task::spawn_blocking(move || mcp::answer_body(&message, &host)).await;
    match answered {
        Ok(Some(answer)) => Json(answer).into_response(),
        // Notifications only: accepted, nothing to say.
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "the tool call failed"),
    }
}

/// The hub, as the session calling a tool sees it.
struct AgentHost {
    hub: Arc<crate::hub::Hub>,
    /// Other hubs: a lead's children there, a child's lead there.
    machines: Arc<crate::machines::Machines>,
    session: String,
}

impl AgentHost {
    /// A note on `account`'s quota after a start under it (` Note:
    /// ...`), or nothing.
    fn quota_note(&self, account: Option<&str>) -> String {
        let caller = self.hub.store().session(&self.session).ok().cloned();
        caller
            .and_then(|c| self.hub.quota_gate(c.kind, account).ok().flatten())
            .map(|n| format!(" {n}"))
            .unwrap_or_default()
    }
}

impl mcp::Host for AgentHost {
    fn declared(&self, tool: &str, args: &serde_json::Value) {
        self.hub.record_declared(&self.session, tool, args);
    }

    fn list_sessions(&self, mine: bool) -> String {
        self.hub.agent_sessions(&self.session, mine)
    }

    fn start_session(&self, args: &mcp::StartArgs) -> Result<String, String> {
        let start = crate::hub::AgentStart {
            name: args.name.clone(),
            prompt: args.prompt.clone(),
            folder: args.folder.as_deref().map(std::path::PathBuf::from),
            worktree: args
                .worktree
                .as_ref()
                .map(|(task, base)| crate::state::WorktreeRequest {
                    task: task.clone(),
                    base: base.clone(),
                }),
            model: args.model.clone(),
            account: args.account.clone(),
            top_level: args.top_level,
            reviewing: None,
        };
        if let Some(machine) = args.machine.as_deref() {
            return super::remote_agents::start(
                &self.hub,
                &self.machines,
                &self.session,
                machine,
                &start,
            );
        }
        match self
            .hub
            .agent_start(&self.session, start)
            .map_err(|e| e.to_string())?
        {
            crate::hub::Opened::Started(view) if args.top_level => Ok(format!(
                "Started {name} (id {id}) as a top-level session: it answers to the operator, \
                 and its report goes to the operator's board, not to you. It shows in \
                 list_sessions.{note}",
                name = view.record.name,
                id = view.record.id,
                note = self.quota_note(view.record.account.as_deref()),
            )),
            crate::hub::Opened::Started(view) => Ok(format!(
                "Started {name} (id {id}), opened by you. It shows in list_sessions. Its report \
                 (its closing message) wakes you through your children watch: end your turn to \
                 wait instead of polling session_status.{note}",
                name = view.record.name,
                id = view.record.id,
                note = self.quota_note(view.record.account.as_deref()),
            )),
            crate::hub::Opened::Waiting { request, .. } => Ok(format!(
                "Waiting for the operator (request {rid}). You will get a message when it starts \
                 or is declined. Keep working.",
                rid = request.id,
            )),
        }
    }

    fn session_status(&self, to: &str) -> Result<String, String> {
        // A child it started on another machine first: a session here
        // with the same name is someone else's.
        if let Some(remote) =
            super::remote_agents::status_child(&self.hub, &self.machines, &self.session, to)
        {
            return remote;
        }
        self.hub
            .agent_session_status(&self.session, to)
            .map_err(|e| e.to_string())
    }

    fn message(
        &self,
        to: &str,
        text: &str,
        priority: bool,
        topic: Option<&str>,
    ) -> Result<String, String> {
        if let Some(remote) = super::remote_agents::message_child(
            &self.hub,
            &self.machines,
            &self.session,
            to,
            text,
            topic,
        ) {
            return remote;
        }
        self.hub
            .agent_message(&self.session, to, text, priority, topic)
            .map_err(|e| e.to_string())
            .or_else(|local| {
                super::remote_agents::message_parent(
                    &self.hub,
                    &self.machines,
                    &self.session,
                    to,
                    text,
                    topic,
                )
                .unwrap_or(Err(local))
            })
    }

    fn end_session(
        &self,
        to: &str,
        mode: crate::state::EndMode,
        final_prompt: Option<&str>,
        wait_minutes: Option<u32>,
        close: Option<crate::close::CloseChoices>,
        dry_run: bool,
    ) -> Result<String, String> {
        let end = crate::hub::AgentEnd {
            to: to.to_owned(),
            mode,
            final_prompt: final_prompt.map(str::to_owned),
            wait_minutes,
            close,
            dry_run,
        };
        if let Some(remote) = super::remote_agents::end_child(
            &self.hub,
            &self.machines,
            &self.session,
            to,
            mode,
            final_prompt,
            dry_run,
        ) {
            return remote;
        }
        self.hub
            .agent_end(&self.session, end)
            .map_err(|e| e.to_string())
    }

    fn replace_session(&self, args: &mcp::ReplaceArgs) -> Result<String, String> {
        let replace = crate::hub::AgentReplace {
            to: args.to.clone(),
            name: args.name.clone(),
            prompt: args.prompt.clone(),
            final_prompt: args.final_prompt.clone(),
            model: args.model.clone(),
            folder: args.folder.as_deref().map(std::path::PathBuf::from),
            worktree: args
                .worktree
                .as_ref()
                .map(|(task, base)| crate::state::WorktreeRequest {
                    task: task.clone(),
                    base: base.clone(),
                }),
            wait_minutes: args.wait_minutes,
            session: match args.session.as_deref().map(str::trim) {
                None | Some("") => None,
                Some("keep") => Some(crate::close::SessionChoice::Keep),
                Some("remove") => Some(crate::close::SessionChoice::Remove),
                Some(other) => return Err(format!("session {other:?}: keep or remove")),
            },
        };
        self.hub
            .agent_replace(&self.session, replace)
            .map_err(|e| e.to_string())
    }

    fn queued_messages(&self, to: Option<&str>) -> Result<String, String> {
        self.hub
            .agent_queued(&self.session, to)
            .map_err(|e| e.to_string())
    }

    fn cancel_message(&self, to: &str, item: Option<&str>) -> Result<String, String> {
        self.hub
            .agent_cancel(&self.session, to, item)
            .map_err(|e| e.to_string())
    }

    fn give_session(&self, to: &str, new_owner: &str) -> Result<String, String> {
        self.hub
            .give_session(&self.session, to, new_owner)
            .map_err(|e| e.to_string())
    }

    fn label(
        &self,
        to: Option<&str>,
        change: &crate::labels::Change,
        cond: Option<&crate::labels::Cond>,
    ) -> Result<String, String> {
        self.hub
            .agent_label(&self.session, to, change, cond)
            .map_err(|e| e.to_string())
    }

    fn fenced(&self, tool: &str, args: &serde_json::Value) -> Option<String> {
        self.hub.fenced(&self.session, tool, args)
    }

    fn record_ruling(&self, action: crate::rulings::RulingAction) -> Result<String, String> {
        self.hub
            .agent_ruling(&self.session, action)
            .map_err(|e| e.to_string())
    }

    fn save_state(&self, text: Option<&str>, history: Option<usize>) -> Result<String, String> {
        self.hub
            .agent_save_state(&self.session, text, history)
            .map_err(|e| e.to_string())
    }

    fn watch(&self, new: crate::watch::NewWatch) -> Result<String, String> {
        self.hub
            .agent_watch(&self.session, new)
            .map_err(|e| e.to_string())
    }

    fn edit_watch(&self, id: &str, prompt: &str) -> Result<String, String> {
        self.hub
            .agent_watch_edit(&self.session, id, prompt)
            .map_err(|e| e.to_string())
    }

    fn unwatch(&self, id: &str) -> Result<String, String> {
        self.hub
            .agent_unwatch(&self.session, id)
            .map_err(|e| e.to_string())
    }

    fn lease(&self, args: &mcp::LeaseArgs) -> Result<String, String> {
        self.hub
            .agent_lease(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn record_review(&self, input: &crate::hub::reviews::ReviewInput) -> Result<String, String> {
        self.hub
            .agent_record_review(&self.session, input)
            .map_err(|e| e.to_string())
    }

    fn request_review(
        &self,
        request: &crate::hub::reviews::ReviewRequest,
    ) -> Result<String, String> {
        self.hub
            .agent_request_review(&self.session, request)
            .map_err(|e| e.to_string())
    }

    fn adopt_worktree(&self, adopt: &crate::hub::changes::Adopt) -> Result<String, String> {
        self.hub
            .agent_adopt(&self.session, adopt)
            .map_err(|e| e.to_string())
    }

    fn spec_start(&self, args: &serde_json::Value) -> Result<String, String> {
        self.hub
            .agent_spec_start(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn spec_ask(&self, args: &serde_json::Value) -> Result<String, String> {
        self.hub
            .agent_spec_ask(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn spec_draft(&self, args: &serde_json::Value) -> Result<String, String> {
        self.hub
            .agent_spec_draft(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn build_report(&self, args: &serde_json::Value) -> Result<String, String> {
        self.hub
            .agent_build_report(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn spec_review(&self, args: &serde_json::Value) -> Result<String, String> {
        self.hub
            .agent_spec_review(&self.session, args)
            .map_err(|e| e.to_string())
    }

    fn check_reviewed(
        &self,
        repo: &str,
        range: &str,
        patch_equivalent: bool,
    ) -> Result<String, String> {
        self.hub
            .agent_check_reviewed(&self.session, repo, range, patch_equivalent)
            .map_err(|e| e.to_string())
    }

    fn handoff(
        &self,
        prompt: &str,
        name: Option<&str>,
        reason: Option<&str>,
    ) -> Result<String, String> {
        let (kept, replaced) = self
            .hub
            .propose_handoff(&self.session, prompt, name, reason)
            .map_err(|e| e.to_string())?;
        let replaced = match replaced.as_slice() {
            [] => String::new(),
            old => format!(
                " It replaces your earlier pending handoff {} with the same name.",
                old.iter()
                    .map(|h| h.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        Ok(format!(
            "Handoff {hid} is saved on the operator's Needs-you list; they start the new session \
             from it.{replaced} End your turn now. If it does not show in Needs you, the operator \
             can run: fw hub continue {session} --handoff {hid}",
            hid = kept.id,
            session = self.session,
        ))
    }
}

#[derive(Deserialize, Default)]
pub(super) struct FleetParams {
    /// Comma-separated statuses (`blocked,working`); empty: all.
    status: Option<String>,
    /// One hub's sessions only (its hub id; `local`: this hub's).
    host: Option<String>,
    /// Sessions with an event in the last N hours (`0`: any age).
    hours: Option<String>,
    limit: Option<String>,
    offset: Option<String>,
    /// `1`: captured runs are counted in their rollups, not listed.
    rollup: Option<String>,
    /// Only one rollup's runs (its key).
    batch: Option<String>,
    /// Label terms, comma-separated (`team=web,pr`).
    label: Option<String>,
}

fn number<T: std::str::FromStr>(raw: Option<&str>, name: &str) -> Result<Option<T>, String> {
    match raw.map(str::trim).filter(|r| !r.is_empty()) {
        None => Ok(None),
        Some(raw) => raw
            .parse()
            .map(Some)
            .map_err(|_| format!("{name} must be a whole number, not {raw:?}")),
    }
}

/// The hub id a `host` parameter names (`local` and nothing: this hub).
fn host_of(app: &AppState, raw: Option<&str>) -> Option<String> {
    match raw.map(str::trim).filter(|h| !h.is_empty()) {
        None => None,
        Some("local") => Some(app.hub.telemetry().host().to_owned()),
        Some(host) => Some(host.to_owned()),
    }
}

async fn read<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, crate::telemetry::StoreError> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &e.to_string(),
        )),
        Err(join) => Err(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        )),
    }
}

pub(super) async fn fleet(
    State(app): State<AppState>,
    ApiQuery(params): ApiQuery<FleetParams>,
) -> Response {
    let parsed = (|| {
        let hours: i64 = number(params.hours.as_deref(), "hours")?.unwrap_or(DEFAULT_FLEET_HOURS);
        Ok::<_, String>(FleetQuery {
            statuses: params
                .status
                .as_deref()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            host: host_of(&app, params.host.as_deref()),
            active_since: (hours > 0)
                .then(|| crate::telemetry::now_ms() - hours.saturating_mul(3_600_000)),
            limit: number(params.limit.as_deref(), "limit")?.unwrap_or(DEFAULT_FLEET_LIMIT),
            offset: number(params.offset.as_deref(), "offset")?.unwrap_or(0),
            rollup: params.rollup.as_deref() == Some("1"),
            batch: params
                .batch
                .as_deref()
                .map(str::trim)
                .filter(|b| !b.is_empty())
                .map(str::to_owned),
            labels: crate::labels::parse_terms(&[params.label.unwrap_or_default()])
                .map_err(|e| e.to_string())?,
        })
    })();
    let query = match parsed {
        Ok(query) => query,
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let hub = Arc::clone(&app.hub);
    let own = hub.telemetry().host().to_owned();
    let fleet = move || {
        let mut page = hub.telemetry().fleet(&query)?;
        hub.name_batches(&mut page.batches);
        Ok(page)
    };
    match read(fleet).await {
        Ok(page) => Json(json!({
            // This hub's id: the `host` of the sessions it owns.
            "host": own,
            "now": crate::telemetry::now_ms(),
            "sessions": page.sessions,
            "total": page.total,
            "counts": page.counts,
            "hosts": page.hosts,
            "batches": page.batches,
        }))
        .into_response(),
        Err(refused) => refused,
    }
}

/// Insights look back this far unless asked (hours): a week.
const DEFAULT_INSIGHTS_HOURS: i64 = 7 * 24;

#[derive(Deserialize, Default)]
pub(super) struct InsightsParams {
    host: Option<String>,
    /// The last N hours (`0`: everything kept).
    hours: Option<String>,
    /// One project only.
    project: Option<String>,
}

pub(super) async fn insights(
    State(app): State<AppState>,
    ApiQuery(params): ApiQuery<InsightsParams>,
) -> Response {
    let hours: i64 = match number(params.hours.as_deref(), "hours") {
        Ok(hours) => hours.unwrap_or(DEFAULT_INSIGHTS_HOURS),
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let since = if hours > 0 {
        crate::telemetry::now_ms() - hours.saturating_mul(3_600_000)
    } else {
        i64::MIN
    };
    let host = host_of(&app, params.host.as_deref());
    let project = params
        .project
        .map(|p| p.trim().to_owned())
        .filter(|p| !p.is_empty());
    let telemetry = Arc::clone(app.hub.telemetry());
    match read(move || telemetry.insights(since, host.as_deref(), project.as_deref())).await {
        Ok(found) => Json(json!({
            "now": crate::telemetry::now_ms(),
            "hours": hours,
            "insights": found,
        }))
        .into_response(),
        Err(refused) => refused,
    }
}

#[derive(Deserialize, Default)]
pub(super) struct LanesParams {
    host: Option<String>,
    /// Sessions with an event in the last N hours (`0`: any age).
    hours: Option<String>,
}

pub(super) async fn lanes(
    State(app): State<AppState>,
    ApiQuery(params): ApiQuery<LanesParams>,
) -> Response {
    let hours: i64 = match number(params.hours.as_deref(), "hours") {
        Ok(hours) => hours.unwrap_or(DEFAULT_FLEET_HOURS),
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let since = (hours > 0).then(|| crate::telemetry::now_ms() - hours.saturating_mul(3_600_000));
    let host = host_of(&app, params.host.as_deref());
    let hub = Arc::clone(&app.hub);
    let own = hub.telemetry().host().to_owned();
    match read(move || hub.lanes(host, since)).await {
        Ok(view) => Json(json!({
            "host": own,
            "now": crate::telemetry::now_ms(),
            "total": view.total,
            "placed": view.placed,
            "runs": view.runs,
            "lanes": view.lanes,
        }))
        .into_response(),
        Err(refused) => refused,
    }
}

/// `GET /api/workstreams`: every agent session on this hub, by
/// workstream (a lead and everyone under it), each with a headline built
/// from what the hub witnessed (see [`crate::workstreams`]).
pub(super) async fn workstreams(State(app): State<AppState>) -> Response {
    let hub = Arc::clone(&app.hub);
    match tokio::task::spawn_blocking(move || hub.workstreams()).await {
        Ok(streams) => Json(json!({
            "now": crate::telemetry::now_ms(),
            "workstreams": streams,
        }))
        .into_response(),
        Err(join) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &join.to_string()),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct MapParams {
    workspace: String,
    #[serde(default)]
    folder: Option<usize>,
}

/// `GET /api/map?workspace=ID[&folder=N]`: the living map of a
/// workspace folder's repo (see [`crate::hub::map`]).
pub(super) async fn map(
    State(app): State<AppState>,
    ApiQuery(params): ApiQuery<MapParams>,
) -> Response {
    let hub = Arc::clone(&app.hub);
    match tokio::task::spawn_blocking(move || hub.map(&params.workspace, params.folder)).await {
        Ok(Ok(view)) => Json(view).into_response(),
        Ok(Err(e)) => super::ApiError::from(e).into_response(),
        Err(join) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &join.to_string()),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct SessionParams {
    host: Option<String>,
    /// Events after this `seq`.
    after: Option<String>,
    limit: Option<String>,
    /// `1`: the newest `limit` events instead of the oldest after `after`.
    newest: Option<String>,
}

pub(super) async fn session(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(params): ApiQuery<SessionParams>,
) -> Response {
    let host = host_of(&app, params.host.as_deref());
    let telemetry = Arc::clone(app.hub.telemetry());
    let found = tokio::task::spawn_blocking(move || telemetry.detail(host.as_deref(), &id)).await;
    match found {
        Ok(Some(detail)) => Json(json!({
            "now": crate::telemetry::now_ms(),
            "session": detail,
        }))
        .into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "no telemetry for that session (it has reported nothing yet)",
        ),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        ),
    }
}

pub(super) async fn events(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(params): ApiQuery<SessionParams>,
) -> Response {
    let (after, limit) = match (
        number::<u64>(params.after.as_deref(), "after"),
        number::<usize>(params.limit.as_deref(), "limit"),
    ) {
        (Ok(after), Ok(limit)) => (after.unwrap_or(0), limit.unwrap_or(DEFAULT_EVENTS_LIMIT)),
        (Err(message), _) | (_, Err(message)) => {
            return error_response(StatusCode::BAD_REQUEST, &message);
        }
    };
    let newest = params.newest.as_deref() == Some("1");
    let host = host_of(&app, params.host.as_deref());
    let telemetry = Arc::clone(app.hub.telemetry());
    match read(move || telemetry.events(host.as_deref(), &id, after, limit, newest)).await {
        Ok(events) => {
            // Each call carries the kind of work it is (the live map's
            // station; see `telemetry::station`).
            let events: Vec<Value> = events
                .into_iter()
                .map(|event| {
                    let station = match &event.what {
                        What::ToolStarted { name, summary, .. }
                        | What::ToolFinished { name, summary, .. } => {
                            Some(station::of(name, summary.as_deref()).name())
                        }
                        _ => None,
                    };
                    let mut value = serde_json::to_value(&event).unwrap_or(Value::Null);
                    if let (Some(station), Some(fields)) = (station, value.as_object_mut()) {
                        fields.insert("station".into(), Value::from(station));
                    }
                    value
                })
                .collect();
            Json(json!({ "events": events })).into_response()
        }
        Err(refused) => refused,
    }
}

/// GET /api/telemetry/sessions/{id}/turns: the session's newest turns,
/// each folded into where its time went, what it touched, and how it ended.
pub(super) async fn turns(
    State(app): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(params): ApiQuery<SessionParams>,
) -> Response {
    let limit = match number::<usize>(params.limit.as_deref(), "limit") {
        Ok(limit) => limit.unwrap_or(DEFAULT_TURNS),
        Err(message) => return error_response(StatusCode::BAD_REQUEST, &message),
    };
    let host = host_of(&app, params.host.as_deref());
    let telemetry = Arc::clone(app.hub.telemetry());
    match read(move || telemetry.turns(host.as_deref(), &id, limit)).await {
        Ok(Some(turns)) => Json(json!({
            "now": crate::telemetry::now_ms(),
            "turns": turns,
        }))
        .into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            "no telemetry for that session (it has reported nothing yet)",
        ),
        Err(refused) => refused,
    }
}

/// Turns a turns read gives by default.
const DEFAULT_TURNS: usize = 20;

pub(super) async fn batch(
    State(app): State<AppState>,
    peer: Option<axum::Extension<crate::peers::PeerInfo>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let deflated = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(forward::DEFLATED));
    let telemetry = Arc::clone(app.hub.telemetry());
    let peers = Arc::clone(&app.peers);
    let taken = tokio::task::spawn_blocking(move || {
        let bad = |e: String| (StatusCode::BAD_REQUEST, e);
        let events = forward::decode(&body, deflated, BATCH_INFLATED_MAX).map_err(bad)?;
        let received = events.len();
        // A peer's events name only hubs no other peer reports for.
        if let Some(axum::Extension(peer)) = &peer {
            let mut hosts: Vec<String> = events.iter().map(|e| e.host.clone()).collect();
            hosts.sort_unstable();
            hosts.dedup();
            peers
                .claim_hosts(&peer.id, &hosts)
                .map_err(|e| (StatusCode::FORBIDDEN, e))?;
        }
        telemetry
            .ingest(events)
            .map(|accepted| (received, accepted))
            .map_err(bad)
    })
    .await;
    match taken {
        Ok(Ok((received, accepted))) => {
            Json(json!({ "received": received, "accepted": accepted })).into_response()
        }
        Ok(Err((status, message))) => error_response(status, &message),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("worker task failed: {join}"),
        ),
    }
}
