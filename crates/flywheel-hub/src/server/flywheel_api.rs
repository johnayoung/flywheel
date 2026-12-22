use super::ApiQuery;
use super::{AppState, error_response};
use crate::agent::SessionKind;
use crate::flywheel::{
    FlywheelEvent, FlywheelMonitor, FlywheelSummary, MAX_SAY_CHARS, PauseClearRefused, PauseTarget,
    RelandRefused, Steer, SteerRefused, WorkerScope, mark_queued, reland_session_command,
    reland_session_name, runs_reland, runs_worker, valid_run_id, worker_session_command,
    worker_session_name,
};
use crate::hub::{CreateSession, Hub};
use crate::state::Workspace;
use crate::util::Canonical;
use axum::Json;
use axum::extract::State;
use axum::extract::ws::Message;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;

const RUN_OUTPUT_TIMEOUT: Duration = Duration::from_secs(20);
const PANEL_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) struct Refusal {
    status: StatusCode,
    message: String,
}

impl Refusal {
    pub(super) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        error_response(self.status, &self.message)
    }
}

pub(super) fn still_reading(what: &str) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!("an earlier {what} is still waiting on the store; try again shortly"),
    )
}

pub(super) fn monitor(app: &AppState) -> Result<Arc<FlywheelMonitor>, Refusal> {
    app.options.flywheel.clone().ok_or_else(|| {
        Refusal::new(
            StatusCode::NOT_FOUND,
            "the Flywheel panel is not available in this hub",
        )
    })
}

fn workspace_folder(hub: &Hub, folder: &str) -> Result<(PathBuf, Vec<Workspace>), Refusal> {
    let raw = PathBuf::from(folder);
    let workspaces = hub.workspaces();
    let holding = |path: &Path| -> Vec<Workspace> {
        workspaces
            .iter()
            .filter(|w| w.has_folder(path))
            .cloned()
            .collect()
    };
    let mut found = holding(&raw);
    let mut path = raw.clone();
    if found.is_empty()
        && let Ok(canonical) = raw.canonical()
    {
        found = holding(&canonical);
        path = canonical;
    }
    if found.is_empty() {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            format!("{folder} is not a folder of any workspace"),
        ));
    }
    Ok((path, found))
}

pub(super) async fn off_runtime<T: Send + 'static>(
    limit: Duration,
    what: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Refusal> {
    match tokio::time::timeout(limit, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(join)) => Err(Refusal::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{what} failed: {join}"),
        )),
        Err(_) => Err(Refusal::new(
            StatusCode::GATEWAY_TIMEOUT,
            format!("{what} took longer than {}s", limit.as_secs()),
        )),
    }
}

pub(super) async fn adopted_folder(
    app: &AppState,
    monitor: &Arc<FlywheelMonitor>,
    folder: String,
) -> Result<(PathBuf, Vec<Workspace>), Refusal> {
    let hub = Arc::clone(&app.hub);
    let provider = Arc::clone(monitor.provider());
    off_runtime(Duration::from_secs(5), "checking the folder", move || {
        let (path, workspaces) = workspace_folder(&hub, &folder)?;
        if !provider.adopted(&path) {
            return Err(Refusal::new(
                StatusCode::NOT_FOUND,
                format!(
                    "{} is not a flywheel project (no project id flywheel knows; run `fw init` there)",
                    path.display()
                ),
            ));
        }
        Ok((path, workspaces))
    })
    .await?
}

pub(super) async fn list(State(app): State<AppState>) -> Response {
    match &app.options.flywheel {
        Some(monitor) => {
            Json(json!({ "enabled": true, "folders": monitor.summaries() })).into_response()
        }
        None => Json(json!({ "enabled": false, "folders": [] })).into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct PanelQuery {
    folder: String,
}

pub(super) async fn panel(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<PanelQuery>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    let (path, _) = match adopted_folder(&app, &monitor, query.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let panel = match monitor.panel(&path) {
        Some(panel) => (*panel).clone(),
        None => {
            let Some(guard) = monitor.begin_read(format!("panel\0{}", path.display())) else {
                return still_reading("panel read");
            };
            let provider = Arc::clone(monitor.provider());
            let folder = path.clone();
            let read = off_runtime(PANEL_TIMEOUT, "reading the panel", move || {
                let panel = provider.panel(&folder);
                drop(guard);
                panel
            })
            .await;
            match read {
                Ok(panel) => panel,
                Err(refusal) => return refusal.into_response(),
            }
        }
    };
    let hub = Arc::clone(&app.hub);
    let marked = off_runtime(Duration::from_secs(5), "reading the workers", move || {
        let mut panel = panel;
        mark_queued(&mut panel, &path, &hub.sessions(None));
        if let Some(intake) = panel.intake.take() {
            panel.intake = Some(crate::autopilot::with_history(
                intake,
                hub.activity(),
                &path,
            ));
        }
        panel
    })
    .await;
    match marked {
        Ok(panel) => Json(panel).into_response(),
        Err(refusal) => refusal.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct RunQuery {
    folder: String,
    run: String,
    #[serde(default)]
    since: usize,
}

pub(super) async fn run_output(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<RunQuery>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    if !valid_run_id(&query.run) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "run must be 1-128 letters, digits, '-' or '_'",
        );
    }
    let (path, _) = match adopted_folder(&app, &monitor, query.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(guard) = monitor.begin_read(format!("run\0{}\0{}", path.display(), query.run)) else {
        return still_reading("read of this run");
    };
    let provider = Arc::clone(monitor.provider());
    let (run, since) = (query.run, query.since);
    let read = off_runtime(RUN_OUTPUT_TIMEOUT, "reading the run", move || {
        let output = provider.run_output(&path, &run, since);
        drop(guard);
        output
    })
    .await;
    match read {
        Ok(Ok(output)) => Json(output).into_response(),
        Ok(Err(message)) => error_response(StatusCode::NOT_FOUND, &message),
        Err(refusal) => refusal.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    folder: String,
    task: String,
}

pub(super) async fn task_history(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<HistoryQuery>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    let task = query.task.trim().to_owned();
    if let Err(why) = WorkerScope::new(vec![task.clone()], false) {
        return error_response(StatusCode::BAD_REQUEST, &why);
    }
    let (path, _) = match adopted_folder(&app, &monitor, query.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(guard) = monitor.begin_read(format!("history\0{}\0{task}", path.display())) else {
        return still_reading("read of this task's runs");
    };
    let provider = Arc::clone(monitor.provider());
    let read = off_runtime(RUN_OUTPUT_TIMEOUT, "reading the task's runs", move || {
        let history = provider.task_history(&path, &task);
        drop(guard);
        history
    })
    .await;
    match read {
        Ok(Ok(history)) => Json(history).into_response(),
        Ok(Err(message)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &message),
        Err(refusal) => refusal.into_response(),
    }
}

#[derive(Deserialize)]
pub(super) struct WorkerRequest {
    folder: String,
    workspace_id: Option<String>,
    #[serde(default)]
    another: bool,
    #[serde(default)]
    tasks: Vec<String>,
    #[serde(default)]
    with_prereqs: bool,
    agent: Option<SessionKind>,
    model: Option<String>,
    effort: Option<String>,
    account: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
}

fn account_refusal(hub: &crate::hub::Hub, kind: SessionKind, account: &str) -> Option<String> {
    let state_dir = hub.state_dir();
    if let Err(e) = crate::accounts::validate_name(account) {
        return Some(e.to_string());
    }
    let same = |a: &std::path::Path, b: &std::path::Path| {
        a == b || matches!((a.canonical(), b.canonical()), (Ok(x), Ok(y)) if x == y)
    };
    match crate::paths::default_state_dir() {
        Some(home) if same(state_dir, &home) => {}
        _ => {
            return Some(format!(
                "this hub's state dir {} is not $FLYWHEEL_HOME/hub, where `fw worker \
                 --account` reads accounts; start the hub without --state-dir",
                state_dir.display()
            ));
        }
    }
    hub.check_account(kind, account)
        .err()
        .map(|e| e.to_string())
}

pub(super) async fn chosen_scope(
    app: &AppState,
    mut scope: WorkerScope,
    agent: Option<SessionKind>,
    model: Option<&str>,
    effort: Option<&str>,
    account: Option<&str>,
) -> Result<WorkerScope, String> {
    if let Some(kind) = agent {
        if !kind.is_agent() {
            return Err(format!(
                "a worker runs {}, not a shell",
                crate::agent::agents_or()
            ));
        }
        scope = scope.with_agent(kind);
    }
    if let Some(model) = model.map(str::trim).filter(|m| !m.is_empty()) {
        scope = scope.with_model(agent, model)?;
    }
    if let Some(effort) = effort.map(str::trim).filter(|e| !e.is_empty()) {
        scope = scope.with_effort(effort)?;
    }
    if let Some(account) = account.map(str::trim).filter(|a| !a.is_empty()) {
        let hub = Arc::clone(&app.hub);
        let name = account.to_owned();
        let kind = agent.unwrap_or(SessionKind::DEFAULT_AGENT);
        let refused = tokio::task::spawn_blocking(move || account_refusal(&hub, kind, &name))
            .await
            .unwrap_or_else(|join| Some(format!("checking the account failed: {join}")));
        if let Some(why) = refused {
            return Err(why);
        }
        scope = scope.with_account(account)?;
    }
    Ok(scope)
}

enum StartRefused {
    Running { id: String, name: String },
    Hub(crate::hub::HubError),
}

pub(super) async fn start_worker(
    State(app): State<AppState>,
    super::ApiJson(mut request): super::ApiJson<WorkerRequest>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    let scope = match WorkerScope::new(std::mem::take(&mut request.tasks), request.with_prereqs) {
        Ok(scope) => scope,
        Err(why) => return error_response(StatusCode::BAD_REQUEST, &why),
    };
    let scope = match chosen_scope(
        &app,
        scope,
        request.agent,
        request.model.as_deref(),
        request.effort.as_deref(),
        request.account.as_deref(),
    )
    .await
    {
        Ok(scope) => scope,
        Err(why) => return error_response(StatusCode::BAD_REQUEST, &why),
    };
    let (path, workspaces) = match adopted_folder(&app, &monitor, request.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let workspace = match session_workspace(&path, &workspaces, request.workspace_id.as_deref()) {
        Ok(w) => w,
        Err(refusal) => return refusal.into_response(),
    };
    let hub = Arc::clone(&app.hub);
    let starter = Arc::clone(&monitor);
    let folder = path.clone();
    let created = tokio::task::spawn_blocking(move || {
        let _starting = starter.starting();
        let sessions = hub.sessions(None);
        if !request.another
            && let Some(running) = sessions.iter().find(|s| runs_worker(s, &folder))
        {
            return Err(StartRefused::Running {
                id: running.record.id.clone(),
                name: running.record.name.clone(),
            });
        }
        let name = worker_session_name(&scope, sessions.iter().map(|s| s.record.name.as_str()));
        let command = worker_session_command(&starter.provider().worker_command(&folder, &scope));
        hub.create_session(CreateSession {
            workspace_id: workspace.id,
            repo: Some(folder),
            name: Some(name),
            kind: Default::default(),
            command: Some(command),
            cols: request.cols,
            rows: request.rows,
            worktree: None,
            ..CreateSession::default()
        })
        .map_err(StartRefused::Hub)
    })
    .await;
    match created {
        Ok(Ok(view)) => {
            monitor.refresh(&path);
            (StatusCode::CREATED, Json(view)).into_response()
        }
        Ok(Err(StartRefused::Running { id, name })) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!(
                    "a worker is already running in {} (session {name:?}); \
                     start another only to run tasks in parallel with it",
                    path.display()
                ),
                "running": { "id": id, "name": name },
            })),
        )
            .into_response(),
        Ok(Err(StartRefused::Hub(e))) => super::ApiError(e).into_response(),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("starting the worker failed: {join}"),
        ),
    }
}

#[derive(Deserialize)]
pub(super) struct RelandRequest {
    folder: String,
    task: String,
    workspace_id: Option<String>,
    cols: Option<u16>,
    rows: Option<u16>,
}

enum RelandStartRefused {
    Refused(RelandRefused),
    Running { id: String, name: String },
    Hub(crate::hub::HubError),
}

fn session_workspace(
    path: &Path,
    workspaces: &[Workspace],
    requested: Option<&str>,
) -> Result<Workspace, Refusal> {
    match requested {
        Some(id) => workspaces
            .iter()
            .find(|w| w.id == id)
            .cloned()
            .ok_or_else(|| {
                Refusal::new(
                    StatusCode::BAD_REQUEST,
                    format!("{} is not a folder of workspace {id}", path.display()),
                )
            }),
        None => Ok(workspaces[0].clone()),
    }
}

pub(super) async fn start_reland(
    State(app): State<AppState>,
    super::ApiJson(request): super::ApiJson<RelandRequest>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    let task = request.task.trim().to_owned();
    if let Err(why) = WorkerScope::new(vec![task.clone()], false) {
        return error_response(StatusCode::BAD_REQUEST, &why);
    }
    let (path, workspaces) = match adopted_folder(&app, &monitor, request.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let workspace = match session_workspace(&path, &workspaces, request.workspace_id.as_deref()) {
        Ok(w) => w,
        Err(refusal) => return refusal.into_response(),
    };
    let hub = Arc::clone(&app.hub);
    let starter = Arc::clone(&monitor);
    let folder = path.clone();
    let (cols, rows) = (request.cols, request.rows);
    let created = tokio::task::spawn_blocking(move || {
        let _starting = starter.starting();
        let sessions = hub.sessions(None);
        if let Some(running) = sessions.iter().find(|s| runs_reland(s, &folder, &task)) {
            return Err(RelandStartRefused::Running {
                id: running.record.id.clone(),
                name: running.record.name.clone(),
            });
        }
        starter
            .provider()
            .relandable(&folder, &task)
            .map_err(RelandStartRefused::Refused)?;
        let name = reland_session_name(&task, sessions.iter().map(|s| s.record.name.as_str()));
        let command = reland_session_command(&starter.provider().reland_command(&folder, &task));
        hub.create_session(CreateSession {
            workspace_id: workspace.id,
            repo: Some(folder),
            name: Some(name),
            kind: Default::default(),
            command: Some(command),
            cols,
            rows,
            worktree: None,
            ..CreateSession::default()
        })
        .map_err(RelandStartRefused::Hub)
    })
    .await;
    match created {
        Ok(Ok(view)) => {
            monitor.refresh(&path);
            (StatusCode::CREATED, Json(view)).into_response()
        }
        Ok(Err(RelandStartRefused::Refused(refused))) => {
            let status = match &refused {
                RelandRefused::UnknownTask(_) => StatusCode::NOT_FOUND,
                RelandRefused::NothingToReland(_) => StatusCode::CONFLICT,
                RelandRefused::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            error_response(status, &refused.to_string())
        }
        Ok(Err(RelandStartRefused::Running { id, name })) => (
            StatusCode::CONFLICT,
            Json(json!({
                "error": format!("a re-land of this task is already running (session {name:?})"),
                "running": { "id": id, "name": name },
            })),
        )
            .into_response(),
        Ok(Err(RelandStartRefused::Hub(e))) => super::ApiError(e).into_response(),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("starting the re-land failed: {join}"),
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ClearPausesRequest {
    folder: String,
    #[serde(default)]
    ids: Option<Vec<i64>>,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    all: Option<bool>,
    reason: String,
}

fn pause_target(request: &ClearPausesRequest) -> Result<PauseTarget, &'static str> {
    let all = request.all == Some(true);
    match (&request.ids, &request.account, all) {
        (Some(ids), None, false) if !ids.is_empty() => Ok(PauseTarget::Ids(ids.clone())),
        (Some(_), None, false) => Err("ids must name at least one pause"),
        (None, Some(account), false) => Ok(PauseTarget::Account(account.clone())),
        (None, None, true) => Ok(PauseTarget::All),
        _ => Err("name exactly one of ids, account, or all: true"),
    }
}

pub(super) async fn clear_pauses(
    State(app): State<AppState>,
    super::ApiJson(request): super::ApiJson<ClearPausesRequest>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    if request.reason.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "reason must be non-empty");
    }
    let target = match pause_target(&request) {
        Ok(target) => target,
        Err(why) => return error_response(StatusCode::BAD_REQUEST, why),
    };
    let (path, _) = match adopted_folder(&app, &monitor, request.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let provider = Arc::clone(monitor.provider());
    let folder = path.clone();
    let reason = request.reason;
    let cleared =
        tokio::task::spawn_blocking(move || provider.clear_pauses(&folder, &target, &reason)).await;
    match cleared {
        Ok(Ok(ids)) => {
            monitor.refresh(&path);
            Json(json!({ "cleared": ids })).into_response()
        }
        Ok(Err(PauseClearRefused::NoMatch(m))) => error_response(StatusCode::CONFLICT, &m),
        Ok(Err(PauseClearRefused::Store(m))) => {
            error_response(StatusCode::INTERNAL_SERVER_ERROR, &m)
        }
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("clearing the pauses failed: {join}"),
        ),
    }
}

#[derive(Deserialize)]
pub(super) struct SayRequest {
    folder: String,
    run: String,
    message: String,
}

#[derive(Deserialize)]
pub(super) struct InterruptRequest {
    folder: String,
    run: String,
}

pub(super) async fn say(
    State(app): State<AppState>,
    super::ApiJson(request): super::ApiJson<SayRequest>,
) -> Response {
    if request.message.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "message must be non-empty");
    }
    if request.message.chars().count() > MAX_SAY_CHARS {
        return error_response(
            StatusCode::BAD_REQUEST,
            &format!("message is limited to {MAX_SAY_CHARS} characters"),
        );
    }
    let steer = Steer::Say {
        text: request.message,
    };
    steer_run(app, request.folder, request.run, steer).await
}

pub(super) async fn interrupt(
    State(app): State<AppState>,
    super::ApiJson(request): super::ApiJson<InterruptRequest>,
) -> Response {
    steer_run(app, request.folder, request.run, Steer::Interrupt).await
}

async fn steer_run(app: AppState, folder: String, run: String, steer: Steer) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    if !valid_run_id(&run) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "run must be 1-128 letters, digits, '-' or '_'",
        );
    }
    let (path, _) = match adopted_folder(&app, &monitor, folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let provider = Arc::clone(monitor.provider());
    let folder = path.clone();
    let steered =
        tokio::task::spawn_blocking(move || provider.steer_run(&folder, &run, &steer)).await;
    match steered {
        Ok(Ok(done)) => {
            monitor.refresh(&path);
            (StatusCode::CREATED, Json(done)).into_response()
        }
        Ok(Err(SteerRefused::UnknownRun(m))) => error_response(StatusCode::NOT_FOUND, &m),
        Ok(Err(SteerRefused::NotLive(m))) => error_response(StatusCode::CONFLICT, &m),
        Ok(Err(SteerRefused::Store(m))) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &m),
        Err(join) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("steering the run failed: {join}"),
        ),
    }
}

pub(super) enum Relay {
    Event(FlywheelEvent),
    Reset,
}

pub(super) async fn next_event(events: &mut Option<broadcast::Receiver<FlywheelEvent>>) -> Relay {
    loop {
        let Some(receiver) = events.as_mut() else {
            return std::future::pending().await;
        };
        match receiver.recv().await {
            Ok(event) => return Relay::Event(event),
            Err(broadcast::error::RecvError::Lagged(_)) => return Relay::Reset,
            Err(broadcast::error::RecvError::Closed) => *events = None,
        }
    }
}

pub(super) fn event_message(relay: Relay) -> Message {
    let value = match relay {
        Relay::Event(FlywheelEvent::Changed(summary)) => {
            let summary: &FlywheelSummary = &summary;
            json!({ "type": "flywheel", "folder": summary.folder, "summary": summary })
        }
        Relay::Event(FlywheelEvent::Removed(folder)) => {
            json!({ "type": "flywheel", "folder": folder, "summary": null })
        }
        Relay::Reset => json!({ "type": "flywheel_reset" }),
    };
    Message::Text(value.to_string().into())
}

#[derive(Deserialize)]
pub(super) struct EvalQuery {
    folder: String,
    run: String,
    #[serde(default)]
    trial: Option<String>,
}

fn eval_id_ok(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

pub(super) async fn eval(
    State(app): State<AppState>,
    ApiQuery(query): ApiQuery<EvalQuery>,
) -> Response {
    let monitor = match monitor(&app) {
        Ok(m) => m,
        Err(refusal) => return refusal.into_response(),
    };
    let run = query.run.trim().to_owned();
    let trial = query.trial.as_deref().map(str::trim).map(str::to_owned);
    if !eval_id_ok(&run) || trial.as_deref().is_some_and(|t| !eval_id_ok(t)) {
        return error_response(StatusCode::BAD_REQUEST, "run and trial are eval ids");
    }
    let (path, _) = match adopted_folder(&app, &monitor, query.folder).await {
        Ok(found) => found,
        Err(refusal) => return refusal.into_response(),
    };
    let Some(guard) = monitor.begin_read(format!(
        "eval\0{}\0{run}\0{}",
        path.display(),
        trial.as_deref().unwrap_or("")
    )) else {
        return still_reading("read of this eval run");
    };
    let provider = Arc::clone(monitor.provider());
    let read = off_runtime(RUN_OUTPUT_TIMEOUT, "reading the eval run", move || {
        let value = match &trial {
            Some(trial) => provider.eval_trial(&path, &run, trial),
            None => provider.eval_report(&path, &run),
        };
        drop(guard);
        value
    })
    .await;
    match read {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(message)) => error_response(StatusCode::NOT_FOUND, &message),
        Err(refusal) => refusal.into_response(),
    }
}
