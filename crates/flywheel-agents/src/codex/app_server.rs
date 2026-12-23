use crate::BoxFuture;
use crate::adapter::{
    AdapterServices, AgentControl, AgentOptions, ApprovalDecision, ApprovalResolver, ModelOption,
    ReasoningOption, RunningAgent,
};
use crate::approvals::{requested_event, resolve_approval, resolved_event};
use crate::codex::approval::ApprovalKind;
use crate::codex::commit_access::PROFILE;
use crate::codex::options::{CodexOptions, Transport, command, denied_environment};
use crate::codex::thread::{Outcome, Params, ThreadNormalizer};
use crate::config::{AgentConfiguration, PermissionPolicy};
use crate::errors::AgentError;
use crate::events::{AgentEvent, EventType, NullSink, RunRecorder};
use crate::hosts::{DEFAULT_KILL_GRACE, ExecutionHost, ProcessPlan, RunningProcess, StdinPlan};
use crate::jsonl::{parse_object_line, raw_line_event, raw_object_event};
use crate::jsonrpc::{
    DEFAULT_HANDSHAKE_TIMEOUT, Incoming, RpcChannel, RpcError, RpcProcess, frame_id, no_result,
    parse_incoming,
};
use crate::models::{AgentExit, RunRequest};
use serde_json::{Map, Value, json};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_EXIT_GRACE: Duration = Duration::from_secs(30);
const RATE_LIMITS_READ: &str = "account/rateLimits/read";
const LIMIT_RESET_TIMEOUT: Duration = Duration::from_secs(20);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);

const DELTA_NOTIFICATIONS: [&str; 6] = [
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
    "item/commandExecution/outputDelta",
    "item/fileChange/outputDelta",
];

pub fn build_app_server_plan(request: &RunRequest) -> Result<ProcessPlan, AgentError> {
    let options = CodexOptions::parse(request, Transport::AppServer)?;
    Ok(app_server_plan(request, &options))
}

fn app_server_plan(request: &RunRequest, options: &CodexOptions) -> ProcessPlan {
    let cfg = &request.configuration;
    let mut argv = command(cfg);
    argv.push("app-server".to_string());
    argv.extend(options.commit_profile_args());
    argv.extend(options.extra_cli_args.iter().cloned());
    ProcessPlan {
        argv,
        cwd: Some(request.working_directory.clone()),
        environment: cfg.environment.clone(),
        stdin: StdinPlan::Open,
        denied_environment: denied_environment(cfg),
    }
}

pub fn initialize_params(partial_messages: bool) -> Value {
    let muted: &[&str] = if partial_messages {
        &DELTA_NOTIFICATIONS[4..]
    } else {
        &DELTA_NOTIFICATIONS
    };
    json!({
        "clientInfo": {"name": "flywheel", "title": null, "version": env!("CARGO_PKG_VERSION")},
        "capabilities": {
            "experimentalApi": true,
            "requestAttestation": false,
            "optOutNotificationMethods": muted,
        },
    })
}

pub fn open_thread_request(
    request: &RunRequest,
    options: &CodexOptions,
    configured_mcp: &[String],
) -> (&'static str, Value) {
    let mut config = Map::new();
    config.insert("features.step_model_switching".into(), json!(true));
    config.insert("suppress_unstable_features_warning".into(), json!(true));
    let mut servers = options.mcp_servers.clone();
    if options.mcp_strict {
        config.insert("features.apps".into(), json!(false));
        config.insert("features.plugins".into(), json!(false));
        for name in configured_mcp {
            servers
                .entry(name.clone())
                .or_insert_with(|| json!({"enabled": false}));
        }
    }
    if !servers.is_empty() {
        config.insert("mcp_servers".into(), Value::Object(servers));
    }
    let mut params = json!({"cwd": request.working_directory, "config": config});
    let optional = [
        ("model", model_of(&request.configuration)),
        (
            "developerInstructions",
            options.developer_instructions.clone(),
        ),
        ("baseInstructions", options.base_instructions.clone()),
    ];
    for (key, value) in optional {
        if let Some(value) = value {
            params[key] = json!(value);
        }
    }
    let Some(thread) = &options.resume else {
        return ("thread/start", params);
    };
    params["threadId"] = json!(thread);
    params["excludeTurns"] = json!(true);
    let method = if options.fork {
        "thread/fork"
    } else {
        "thread/resume"
    };
    (method, params)
}

fn model_of(cfg: &AgentConfiguration) -> Option<String> {
    cfg.model_id.clone().filter(|model| !model.is_empty())
}

pub fn start_turn_params(
    request: &RunRequest,
    options: &CodexOptions,
    thread_id: &str,
    model: Option<&str>,
) -> Value {
    let read_only = json!({"type": "readOnly", "networkAccess": false});
    let policy = request.configuration.permission_policy;
    let (approval, sandbox) = match policy {
        PermissionPolicy::Auto => ("never", json!({"type": "dangerFullAccess"})),
        PermissionPolicy::Supervised => (
            "on-request",
            json!({
                "type": "workspaceWrite",
                "writableRoots": options.add_dirs,
                "networkAccess": false,
                "excludeTmpdirEnvVar": false,
                "excludeSlashTmp": false,
            }),
        ),
        PermissionPolicy::ReadOnly | PermissionPolicy::Plan => ("never", read_only),
    };
    let mut params = json!({
        "threadId": thread_id,
        "input": [{"type": "text", "text": request.prompt}],
        "approvalPolicy": approval,
        "approvalsReviewer": "user",
    });
    if options.commit_profile.is_some() {
        params["permissions"] = json!(PROFILE);
    } else {
        params["sandboxPolicy"] = sandbox;
    }
    if let Some(effort) = &options.effort {
        params["effort"] = json!(effort);
    }
    let mode = match policy {
        PermissionPolicy::Plan => Some("plan"),
        PermissionPolicy::Auto | PermissionPolicy::Supervised | PermissionPolicy::ReadOnly => {
            options.resume.is_some().then_some("default")
        }
    };
    if let (Some(mode), Some(model)) = (mode, model) {
        params["collaborationMode"] = json!({
            "mode": mode,
            "settings": {
                "model": model,
                "reasoning_effort": options.effort,
                "developer_instructions": null,
            },
        });
    }
    params
}

#[derive(Debug, Clone, Default)]
struct LiveTurn {
    thread_id: Option<String>,
    turn_id: Option<String>,
    model: Option<String>,
    context: Option<Value>,
    changed_model: Option<String>,
}

#[derive(Debug)]
pub struct CodexControl {
    rpc: Arc<RpcChannel>,
    live: Arc<Mutex<LiveTurn>>,
}

fn locked(live: &Mutex<LiveTurn>) -> MutexGuard<'_, LiveTurn> {
    live.lock().unwrap_or_else(|e| e.into_inner())
}

impl CodexControl {
    fn target(&self) -> Result<(String, String), AgentError> {
        let live = locked(&self.live).clone();
        live.thread_id
            .zip(live.turn_id)
            .ok_or_else(|| AgentError::ControlRequest("the codex turn has not started yet".into()))
    }
}

impl AgentControl for CodexControl {
    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let (thread, turn) = self.target()?;
            self.rpc
                .request(
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                )
                .await
                .map(|_| ())
        })
    }

    fn set_model(&self, model: Option<String>) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let (thread, turn) = self.target()?;
            let Some(model) = model.or_else(|| locked(&self.live).model.clone()) else {
                return Err(AgentError::ControlRequest(
                    "codex did not report the thread's default model".into(),
                ));
            };
            let answer = self
                .rpc
                .request(
                    "turn/settings/update",
                    json!({"threadId": thread, "turnId": turn, "model": model}),
                )
                .await?;
            match answer.get("status").and_then(Value::as_str) {
                Some("applied") => {
                    locked(&self.live).changed_model = Some(model);
                    Ok(())
                }
                _ => Err(AgentError::ControlRequest(format!(
                    "codex did not apply the model change: {answer}"
                ))),
            }
        })
    }

    fn set_permission_policy(
        &self,
        policy: PermissionPolicy,
    ) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            Err(AgentError::UnsupportedCapability(format!(
                "codex cannot switch a running turn to the {policy} permission policy"
            )))
        })
    }

    fn inject_message(&self, text: String) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let (thread, turn) = self.target()?;
            self.rpc
                .request(
                    "turn/steer",
                    json!({
                        "threadId": thread,
                        "expectedTurnId": turn,
                        "input": [{"type": "text", "text": text}],
                    }),
                )
                .await
                .map(|_| ())
        })
    }

    fn context_usage(&self) -> BoxFuture<'_, Result<Value, AgentError>> {
        Box::pin(async move {
            locked(&self.live).context.clone().ok_or_else(|| {
                AgentError::ControlRequest("codex has not reported token usage yet".into())
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing(u64),
    ReadingConfig(u64),
    OpeningThread(u64),
    StartingTurn(u64),
    Running,
}

impl Phase {
    fn awaited(self) -> Option<(&'static str, u64)> {
        match self {
            Phase::Initializing(id) => Some(("initialize", id)),
            Phase::ReadingConfig(id) => Some(("config/read", id)),
            Phase::OpeningThread(id) => Some(("thread", id)),
            Phase::StartingTurn(id) => Some(("turn/start", id)),
            Phase::Running => None,
        }
    }
}

pub struct AppServerAgent {
    wire: RpcProcess,
    rpc: Arc<RpcChannel>,
    control: Arc<CodexControl>,
    live: Arc<Mutex<LiveTurn>>,
    request: RunRequest,
    options: CodexOptions,
    phase: Phase,
    rate_limits_id: Option<u64>,
    unanswered: HashSet<u64>,
    normalizer: ThreadNormalizer,
    queue: VecDeque<AgentEvent>,
    held_lines: VecDeque<String>,
    failure: Option<AgentError>,
    approval_resolver: ApprovalResolver,
    approval_timeout: Duration,
    limit_enforced: bool,
}

pub async fn start_app_server_agent(
    request: &RunRequest,
    services: &AdapterServices,
) -> Result<Box<dyn RunningAgent>, AgentError> {
    let options = CodexOptions::parse(request, Transport::AppServer)?;
    let cfg = &request.configuration;
    let process = services
        .host
        .spawn(app_server_plan(request, &options))
        .await?;
    let control_timeout = cfg.option_duration("control_timeout_seconds", DEFAULT_CONTROL_TIMEOUT);
    let rpc = Arc::new(RpcChannel::new(
        stdin_of(process.as_ref())?,
        services.recorder.clone(),
        control_timeout,
    ));
    let handshake_timeout =
        cfg.option_duration("handshake_timeout_seconds", DEFAULT_HANDSHAKE_TIMEOUT);
    let initialize = rpc.send("initialize", initialize_params(options.partial_messages))?;
    let live = Arc::new(Mutex::new(LiveTurn::default()));
    let exit_grace = cfg.option_duration("exit_grace_seconds", DEFAULT_EXIT_GRACE);
    Ok(Box::new(AppServerAgent {
        wire: RpcProcess::new(process, services.recorder.clone(), rpc.clone(), exit_grace)
            .with_handshake_timeout(super::AGENT_ID, handshake_timeout),
        control: Arc::new(CodexControl {
            rpc: rpc.clone(),
            live: live.clone(),
        }),
        rpc,
        live,
        phase: Phase::Initializing(initialize),
        rate_limits_id: None,
        unanswered: HashSet::new(),
        normalizer: ThreadNormalizer::new(cfg.max_turns, options.partial_messages)
            .with_prices(services.prices.clone()),
        queue: options.warning_events().into(),
        held_lines: VecDeque::new(),
        failure: None,
        approval_resolver: services.approval_resolver.clone(),
        approval_timeout: cfg.option_duration("approval_timeout_seconds", DEFAULT_APPROVAL_TIMEOUT),
        request: request.clone(),
        options,
        limit_enforced: false,
    }))
}

fn stdin_of(process: &dyn RunningProcess) -> Result<crate::hosts::StdinWriter, AgentError> {
    process.stdin().ok_or_else(|| {
        AgentError::AgentStartup("host did not expose the codex app-server's stdin".into())
    })
}

fn startup_error(step: &str, error: &RpcError) -> AgentError {
    AgentError::AgentStartup(format!("codex {step} failed: {}", error.message))
}

fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

impl AppServerAgent {
    async fn pull(&mut self) -> Result<Option<AgentEvent>, AgentError> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Ok(Some(event));
            }
            if let Some(failure) = self.failure.take() {
                self.wire.fail();
                return Err(failure);
            }
            let awaited = self.handshake_step().map(|(step, _)| step);
            let line = match self.held_lines.pop_front() {
                Some(line) => line,
                None => match self.wire.next_frame(awaited).await? {
                    Some(line) => line,
                    None => return Ok(None),
                },
            };
            if let Err(err) = self.feed_line(&line).await {
                self.rpc.close("agent stream failed");
                self.failure = Some(err);
            }
        }
    }

    fn handshake_step(&self) -> Option<(&'static str, u64)> {
        self.phase
            .awaited()
            .filter(|_| self.normalizer.turn_id().is_none())
    }

    fn lost_turn_end(&self, line: &str) -> bool {
        let named = line
            .split_once(r#""threadId":""#)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(thread, _)| thread);
        !self.wire.is_finished()
            && line.contains(r#""method":"turn/completed""#)
            && (named.is_none() || named == self.normalizer.thread_id())
    }

    async fn feed_line(&mut self, line: &str) -> Result<(), AgentError> {
        let Ok(Some(obj)) = parse_object_line(line) else {
            self.wire.record(line, None);
            self.queue.push_back(raw_line_event(line));
            if self.lost_turn_end(line) {
                return Err(AgentError::AgentProtocol(
                    "codex sent a turn/completed that cannot be read".into(),
                ));
            }
            return Ok(());
        };
        let incoming = parse_incoming(&obj);
        let native_type = obj.get("method").and_then(Value::as_str);
        self.wire.record(line, native_type);
        match incoming {
            None => {
                self.queue.push_back(raw_object_event(&obj, native_type));
                if let Some((step, _)) = self
                    .phase
                    .awaited()
                    .filter(|(_, want)| frame_id(&obj) == Some(*want))
                {
                    return Err(no_result(super::AGENT_ID, step));
                }
            }
            Some(Incoming::Response { id, result }) => {
                if !self.response(id, result)? {
                    self.queue.push_back(raw_object_event(&obj, None));
                }
            }
            Some(Incoming::Request { id, method, params }) => {
                self.server_request(&id, &method, &params).await?;
            }
            Some(Incoming::Notification { method, params }) => {
                if self.normalizer.needs_limit_reset(&method, &params) {
                    self.ask_for_limit_reset().await?;
                }
                let changed = locked(&self.live).changed_model.take();
                if let Some(model) = changed {
                    self.normalizer.model_changed(&model);
                }
                let outcome = self.normalizer.notification(&method, &params);
                self.settle(outcome)?;
            }
        }
        Ok(())
    }

    async fn ask_for_limit_reset(&mut self) -> Result<(), AgentError> {
        let asked = self.rpc.send(RATE_LIMITS_READ, Value::Null)?;
        self.rate_limits_id = Some(asked);
        let deadline = Instant::now() + LIMIT_RESET_TIMEOUT;
        while self.rate_limits_id == Some(asked) {
            let Ok(read) = tokio::time::timeout_at(deadline, self.wire.next_frame(None)).await
            else {
                self.rate_limits_id = None;
                self.unanswered.insert(asked);
                break;
            };
            let Some(line) = read? else {
                break;
            };
            let answer = parse_object_line(&line).ok().flatten();
            match answer.as_ref().and_then(parse_incoming) {
                Some(Incoming::Response { id, result }) if id == asked => {
                    self.wire.record(&line, None);
                    self.response(id, result)?;
                }
                _ => self.held_lines.push_back(line),
            }
        }
        Ok(())
    }

    fn settle(&mut self, outcome: Outcome) -> Result<(), AgentError> {
        self.queue.extend(outcome.events);
        {
            let mut live = locked(&self.live);
            live.turn_id = self.normalizer.turn_id().map(str::to_string);
            live.context = self.normalizer.context().cloned();
        }
        if outcome.finished && !self.wire.is_finished() {
            self.wire.finish("the codex turn has finished");
        } else if self.normalizer.over_limit() && !self.limit_enforced && !self.wire.is_finished() {
            self.limit_enforced = true;
            let interrupt = self.rpc.send(
                "turn/interrupt",
                json!({
                    "threadId": self.normalizer.thread_id(),
                    "turnId": self.normalizer.turn_id(),
                }),
            )?;
            self.unanswered.insert(interrupt);
        }
        Ok(())
    }

    fn response(&mut self, id: u64, result: Result<Value, RpcError>) -> Result<bool, AgentError> {
        if self.rate_limits_id == Some(id) {
            self.rate_limits_id = None;
            if let Ok(answer) = result {
                let snapshot = answer.get("rateLimits").unwrap_or(&Value::Null);
                let events = self.normalizer.rate_limits(snapshot, RATE_LIMITS_READ);
                self.queue.extend(events);
                let others = answer.get("rateLimitsByLimitId").and_then(Value::as_object);
                for snapshot in others.into_iter().flat_map(|map| map.values()) {
                    if self.phase != Phase::Running {
                        self.normalizer.remember_limits(snapshot);
                    } else {
                        let events = self.normalizer.rate_limits(snapshot, RATE_LIMITS_READ);
                        self.queue.extend(events);
                    }
                }
            }
            return Ok(true);
        }
        if self.unanswered.remove(&id) {
            return Ok(true);
        }
        match self.phase {
            Phase::Initializing(expected) if expected == id => {
                result.map_err(|e| startup_error("initialize", &e))?;
                self.rpc.notify("initialized", None)?;
                self.rate_limits_id = Some(self.rpc.send(RATE_LIMITS_READ, Value::Null)?);
                if self.options.mcp_strict {
                    let params =
                        json!({"includeLayers": false, "cwd": self.request.working_directory});
                    self.phase = Phase::ReadingConfig(self.rpc.send("config/read", params)?);
                } else {
                    self.open_thread(&[])?;
                }
            }
            Phase::ReadingConfig(expected) if expected == id => {
                let answer = result.map_err(|e| startup_error("config/read", &e))?;
                let configured: Vec<String> = answer
                    .pointer("/config/mcp_servers")
                    .and_then(Value::as_object)
                    .map(|servers| servers.keys().cloned().collect())
                    .unwrap_or_default();
                self.open_thread(&configured)?;
            }
            Phase::OpeningThread(expected) if expected == id => {
                let answer = result.map_err(|e| startup_error("thread", &e))?;
                self.thread_opened(&answer)?;
            }
            Phase::StartingTurn(expected) if expected == id => {
                let answer = result.map_err(|e| startup_error("turn/start", &e))?;
                if let Some(turn) = text_at(&answer, "/turn/id") {
                    self.normalizer.turn_opened(turn);
                }
                self.phase = Phase::Running;
                self.settle(Outcome::default())?;
            }
            Phase::Initializing(_)
            | Phase::ReadingConfig(_)
            | Phase::OpeningThread(_)
            | Phase::StartingTurn(_)
            | Phase::Running => return Ok(self.rpc.resolve(id, result)),
        }
        Ok(true)
    }

    fn open_thread(&mut self, configured_mcp: &[String]) -> Result<(), AgentError> {
        let (method, params) = open_thread_request(&self.request, &self.options, configured_mcp);
        self.phase = Phase::OpeningThread(self.rpc.send(method, params)?);
        Ok(())
    }

    fn thread_opened(&mut self, answer: &Value) -> Result<(), AgentError> {
        let Some(thread) = text_at(answer, "/thread/id") else {
            return Err(AgentError::AgentProtocol(
                "codex opened a thread without an id".into(),
            ));
        };
        let model = text_at(answer, "/model").map(str::to_string);
        self.normalizer.thread_opened(thread, model.as_deref());
        {
            let mut live = locked(&self.live);
            live.thread_id = Some(thread.to_string());
            live.model.clone_from(&model);
        }
        self.queue.push_back(AgentEvent::with_native(
            EventType::SessionStarted,
            "thread/started",
            json!({"session_id": thread, "model": model}),
        ));
        let params = start_turn_params(&self.request, &self.options, thread, model.as_deref());
        self.phase = Phase::StartingTurn(self.rpc.send("turn/start", params)?);
        Ok(())
    }

    async fn server_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Params,
    ) -> Result<(), AgentError> {
        if let Some(kind) = ApprovalKind::of(method) {
            return self.approval(kind, id, method, params).await;
        }
        let (answer, message) = if method == "item/tool/requestUserInput" {
            (
                Ok(json!({"answers": {}})),
                "codex asked the user a question; answered with no input".to_string(),
            )
        } else {
            let message = format!("codex request {method} is not supported by this host");
            (Err(RpcError::method_not_found(message.clone())), message)
        };
        self.queue.push_back(AgentEvent::with_native(
            EventType::Warning,
            method,
            json!({"message": message, "detail": params}),
        ));
        self.answer(id, method, answer);
        Ok(())
    }

    fn answer(&mut self, id: &Value, method: &str, answer: Result<Value, RpcError>) {
        if let Err(err) = self.rpc.respond(id, answer) {
            self.queue.push_back(AgentEvent::with_native(
                EventType::Warning,
                method,
                json!({"message": format!("response for {id} not delivered: {err}")}),
            ));
        }
    }

    async fn approval(
        &mut self,
        kind: ApprovalKind,
        id: &Value,
        method: &str,
        params: &Params,
    ) -> Result<(), AgentError> {
        let approval = kind.request(id, params);
        let (request_id, tool_input) = (approval.request_id.clone(), approval.tool_input.clone());
        self.queue.push_back(requested_event(method, &approval));
        let mut resolved =
            resolve_approval(&self.approval_resolver, self.approval_timeout, approval).await;
        resolved.decision = kind.enforceable(resolved.decision, &tool_input);
        self.queue.push_back(resolved_event(
            method,
            &request_id,
            kind.tool_name(),
            &resolved,
        ));
        self.answer(id, method, Ok(kind.response(&resolved.decision, params)));
        if let ApprovalDecision::Deny { message, interrupt } = &resolved.decision {
            self.queue.push_back(AgentEvent::with_native(
                EventType::PermissionDenied,
                method,
                json!({
                    "tool_name": kind.tool_name(),
                    "denial": {
                        "tool_name": kind.tool_name(),
                        "tool_input": tool_input,
                        "message": message,
                    },
                }),
            ));
            if *interrupt && kind == ApprovalKind::Permissions {
                let interrupt = self.rpc.send(
                    "turn/interrupt",
                    json!({"threadId": params.get("threadId"), "turnId": params.get("turnId")}),
                )?;
                self.unanswered.insert(interrupt);
            }
        }
        Ok(())
    }
}

impl RunningAgent for AppServerAgent {
    fn native_session_id(&self) -> Option<String> {
        self.normalizer.thread_id().map(str::to_string)
    }

    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<AgentEvent>, AgentError>> {
        Box::pin(self.pull())
    }

    fn control(&self) -> Option<Arc<dyn AgentControl>> {
        Some(self.control.clone())
    }

    fn cancel(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(self.wire.cancel())
    }

    fn wait(&mut self) -> BoxFuture<'_, AgentExit> {
        Box::pin(self.wire.wait())
    }

    fn estimated_cost_usd(&self) -> Option<f64> {
        self.normalizer.estimated_cost_usd()
    }
}

fn model_option(model: &Value) -> Option<ModelOption> {
    if model.get("hidden").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = text_at(model, "/model").or_else(|| text_at(model, "/id"))?;
    let efforts = model
        .get("supportedReasoningEfforts")
        .and_then(Value::as_array);
    Some(ModelOption {
        id: id.to_string(),
        display_name: text_at(model, "/displayName").unwrap_or(id).to_string(),
        reasoning_options: efforts
            .into_iter()
            .flatten()
            .filter_map(|effort| text_at(effort, "/reasoningEffort"))
            .map(|effort| ReasoningOption {
                id: effort.to_string(),
                display_name: effort.to_string(),
            })
            .collect(),
    })
}

async fn list_models(
    process: &mut dyn RunningProcess,
    rpc: &RpcChannel,
) -> Result<Vec<ModelOption>, AgentError> {
    let mut expected = rpc.send("initialize", initialize_params(false))?;
    let mut initialized = false;
    let mut models = Vec::new();
    while let Some(line) = process.next_line().await? {
        let Ok(Some(obj)) = parse_object_line(&line) else {
            continue;
        };
        let Some(Incoming::Response { id, result }) = parse_incoming(&obj) else {
            continue;
        };
        if id != expected {
            continue;
        }
        let answer = result.map_err(|e| startup_error("model discovery", &e))?;
        let cursor = if initialized {
            let page = answer.get("data").and_then(Value::as_array);
            models.extend(page.into_iter().flatten().filter_map(model_option));
            match text_at(&answer, "/nextCursor") {
                Some(cursor) => Some(cursor.to_string()),
                None => return Ok(models),
            }
        } else {
            rpc.notify("initialized", None)?;
            initialized = true;
            None
        };
        expected = rpc.send("model/list", json!({"cursor": cursor}))?;
    }
    Err(AgentError::AgentProcessExited(
        "codex app-server exited during model discovery".into(),
    ))
}

pub async fn discover_models(
    host: &dyn ExecutionHost,
    command: Vec<String>,
    cwd: Option<PathBuf>,
) -> AgentOptions {
    let mut plan = ProcessPlan::new(command);
    plan.argv.push("app-server".into());
    plan.cwd = cwd;
    plan.stdin = StdinPlan::Open;
    let warn = |message: String| AgentOptions {
        warnings: vec![format!("codex model discovery failed: {message}")],
        ..AgentOptions::default()
    };
    let mut process = match host.spawn(plan).await {
        Ok(process) => process,
        Err(err) => return warn(err.to_string()),
    };
    let recorder = Arc::new(RunRecorder::new(Arc::new(NullSink), super::AGENT_ID));
    let rpc = match stdin_of(process.as_ref()) {
        Ok(stdin) => RpcChannel::new(stdin, recorder, DISCOVERY_TIMEOUT),
        Err(err) => return warn(err.to_string()),
    };
    let listed = tokio::time::timeout(DISCOVERY_TIMEOUT, list_models(process.as_mut(), &rpc)).await;
    rpc.close("model discovery finished");
    process.kill(DEFAULT_KILL_GRACE).await;
    process.wait().await;
    match listed {
        Ok(Ok(models)) => AgentOptions {
            models,
            ..AgentOptions::default()
        },
        Ok(Err(err)) => warn(err.to_string()),
        Err(_) => warn(format!("no answer within {}s", DISCOVERY_TIMEOUT.as_secs())),
    }
}
