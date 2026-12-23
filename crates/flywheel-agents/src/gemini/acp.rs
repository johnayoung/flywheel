use super::approval::{REQUEST_PERMISSION, approval_request, enforceable, response};
use super::faults::{NO_MODELS, RATE_LIMITED, USAGE_LIMIT, error_status, fault_kind};
use super::options::{GeminiOptions, agy_plan, without_mcp_secrets};
use super::quota::{Quota, quota_of, read_usage, rejected_event};
use super::session::{EMPTY_RESPONSE, Ending, Params, SessionNormalizer};
use crate::BoxFuture;
use crate::adapter::{
    AdapterServices, AgentControl, ApprovalDecision, ApprovalResolver, RunningAgent,
};
use crate::approvals::{requested_event, resolve_approval, resolved_event};
use crate::config::PermissionPolicy;
use crate::errors::AgentError;
use crate::events::{AgentEvent, EventType};
use crate::faults::{QUOTA, SESSION_LIMIT};
use crate::hosts::{ExecutionHost, ProcessPlan, StdinPlan};
use crate::jsonl::{parse_object_line, raw_line_event, raw_object_event};
use crate::jsonrpc::{
    DEFAULT_HANDSHAKE_TIMEOUT, Incoming, RpcChannel, RpcError, RpcProcess, frame_id, no_result,
    parse_incoming,
};
use crate::models::{AgentExit, RunRequest, StopReason};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

const DEFAULT_CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
const DEFAULT_EXIT_GRACE: Duration = Duration::from_secs(30);
const AUTHENTICATION_REQUIRED: i64 = -32000;
const SESSION_NOT_FOUND: i64 = -32002;
const LOAD: &str = "session/load";
const PROMPT: &str = "session/prompt";
const CANCEL: &str = "session/cancel";
const DEFAULT_MODE: &str = "default";
const SUPERVISED_SETTINGS_DIR: &str = "flywheel-supervised";
const TURN_FAILED: &str = "turn_failed";

pub fn build_acp_plan(request: &RunRequest) -> Result<ProcessPlan, AgentError> {
    let options = GeminiOptions::parse(request)?;
    Ok(acp_plan(request, &options))
}

fn acp_plan(request: &RunRequest, options: &GeminiOptions) -> ProcessPlan {
    let cfg = &request.configuration;
    let mut args = vec!["acp"];
    if cfg.permission_policy == PermissionPolicy::Auto {
        args.push("--dangerously-skip-permissions");
    } else {
        args.extend(["--cli_dir_name", SUPERVISED_SETTINGS_DIR]);
    }
    args.extend(options.extra_cli_args.iter().map(String::as_str));
    let mut plan = agy_plan(cfg, request.working_directory.clone(), &args);
    plan.stdin = StdinPlan::Open;
    plan
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Models {
    variants: Vec<String>,
    families: Vec<String>,
    default: Option<String>,
}

fn strings(list: Option<&Value>, key: &str) -> Vec<String> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get(key)?.as_str().map(str::to_string))
        .collect()
}

impl Models {
    fn read(answer: &Value) -> Self {
        let options = answer.get("configOptions").and_then(Value::as_array);
        let model = options
            .into_iter()
            .flatten()
            .find(|option| option.get("id").and_then(Value::as_str) == Some("model"));
        Self {
            variants: strings(answer.pointer("/models/availableModels"), "modelId"),
            families: strings(model.and_then(|model| model.get("options")), "value"),
            default: text_at(answer, "/models/currentModelId").map(str::to_string),
        }
    }

    fn is_family(&self, model: &str) -> bool {
        let named = |list: &[String]| list.iter().any(|known| known == model);
        named(&self.families) && !named(&self.variants)
    }

    fn select(&self, session: &str, model: &str) -> (&'static str, Value) {
        if self.is_family(model) {
            return config_option(session, "model", model);
        }
        (
            "session/set_model",
            json!({"sessionId": session, "modelId": model}),
        )
    }
}

fn config_option(session: &str, id: &str, value: &str) -> (&'static str, Value) {
    (
        "session/set_config_option",
        json!({"sessionId": session, "configId": id, "value": value}),
    )
}

fn select_effort(session: &str, effort: &str) -> (&'static str, Value) {
    config_option(session, "thought_level", effort)
}

fn prompt_params(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

fn text_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

#[derive(Debug, Default)]
struct Live {
    session_id: Option<String>,
    model: Option<String>,
    context: Option<Value>,
    prompts: HashSet<u64>,
}

#[derive(Debug)]
pub struct GeminiControl {
    rpc: Arc<RpcChannel>,
    live: Arc<Mutex<Live>>,
}

fn locked(live: &Mutex<Live>) -> MutexGuard<'_, Live> {
    live.lock().unwrap_or_else(|e| e.into_inner())
}

impl Live {
    fn running_session(&self) -> Result<String, AgentError> {
        self.session_id
            .clone()
            .filter(|_| !self.prompts.is_empty())
            .ok_or_else(|| AgentError::ControlRequest("no agy turn is running".into()))
    }
}

impl AgentControl for GeminiControl {
    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let session = locked(&self.live).running_session()?;
            self.rpc
                .notify(CANCEL, Some(json!({"sessionId": session})))
                .map_err(|err| AgentError::ControlRequest(format!("could not interrupt: {err}")))
        })
    }

    fn set_model(&self, _model: Option<String>) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            Err(AgentError::UnsupportedCapability(
                "agy finishes a running turn on the model it started with; choose the model when \
                 the run starts"
                    .into(),
            ))
        })
    }

    fn set_permission_policy(
        &self,
        policy: PermissionPolicy,
    ) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            Err(AgentError::UnsupportedCapability(format!(
                "gemini cannot switch a running conversation to the {policy} permission policy"
            )))
        })
    }

    fn inject_message(&self, text: String) -> BoxFuture<'_, Result<(), AgentError>> {
        Box::pin(async move {
            let mut live = locked(&self.live);
            let session = live.running_session()?;
            let id = self
                .rpc
                .send(PROMPT, prompt_params(&session, &text))
                .map_err(|err| AgentError::ControlRequest(format!("could not inject: {err}")))?;
            live.prompts.insert(id);
            Ok(())
        })
    }

    fn context_usage(&self) -> BoxFuture<'_, Result<Value, AgentError>> {
        Box::pin(async move {
            locked(&self.live).context.clone().ok_or_else(|| {
                AgentError::ControlRequest("agy has not reported token usage yet".into())
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initializing(u64),
    Opening(u64),
    Confirming(u64),
    Configuring(u64),
    Running,
}

impl Phase {
    fn awaited(self) -> Option<(&'static str, u64)> {
        match self {
            Phase::Initializing(id) => Some(("initialize", id)),
            Phase::Opening(id) => Some(("the session request", id)),
            Phase::Confirming(id) => Some(("the session lookup", id)),
            Phase::Configuring(id) => Some(("the session settings", id)),
            Phase::Running => None,
        }
    }
}

pub struct AcpAgent {
    wire: RpcProcess,
    rpc: Arc<RpcChannel>,
    control: Arc<GeminiControl>,
    live: Arc<Mutex<Live>>,
    host: Arc<dyn ExecutionHost>,
    request: RunRequest,
    options: GeminiOptions,
    phase: Phase,
    unopened: Option<AgentError>,
    settings: VecDeque<(&'static str, Value)>,
    normalizer: SessionNormalizer,
    queue: VecDeque<AgentEvent>,
    failure: Option<AgentError>,
    approval_resolver: ApprovalResolver,
    approval_timeout: Duration,
    limit_enforced: bool,
}

pub async fn start_acp_agent(
    request: &RunRequest,
    services: &AdapterServices,
) -> Result<Box<dyn RunningAgent>, AgentError> {
    let options = GeminiOptions::parse(request)?;
    let cfg = &request.configuration;
    let process = services.host.spawn(acp_plan(request, &options)).await?;
    let stdin = process.stdin().ok_or_else(|| {
        AgentError::AgentStartup("host did not expose the stdin of agy acp".into())
    })?;
    let control_timeout = cfg.option_duration("control_timeout_seconds", DEFAULT_CONTROL_TIMEOUT);
    let rpc = Arc::new(
        RpcChannel::new(stdin, services.recorder.clone(), control_timeout).with_version_field(),
    );
    let initialize = rpc.send(
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "flywheel", "version": env!("CARGO_PKG_VERSION")},
        }),
    )?;
    let live = Arc::new(Mutex::new(Live::default()));
    let exit_grace = cfg.option_duration("exit_grace_seconds", DEFAULT_EXIT_GRACE);
    let handshake_timeout =
        cfg.option_duration("handshake_timeout_seconds", DEFAULT_HANDSHAKE_TIMEOUT);
    Ok(Box::new(AcpAgent {
        wire: RpcProcess::new(process, services.recorder.clone(), rpc.clone(), exit_grace)
            .with_handshake_timeout(super::AGENT_ID, handshake_timeout),
        control: Arc::new(GeminiControl {
            rpc: rpc.clone(),
            live: live.clone(),
        }),
        rpc,
        live,
        host: services.host.clone(),
        phase: Phase::Initializing(initialize),
        unopened: None,
        settings: VecDeque::new(),
        normalizer: SessionNormalizer::new(cfg.max_turns, options.partial_messages)
            .with_prices(services.prices.clone()),
        queue: crate::options::warning_events(&options.warnings).into(),
        failure: None,
        approval_resolver: services.approval_resolver.clone(),
        approval_timeout: cfg.option_duration("approval_timeout_seconds", DEFAULT_APPROVAL_TIMEOUT),
        request: request.clone(),
        options,
        limit_enforced: false,
    }))
}

fn startup_error(step: &str, error: &RpcError) -> AgentError {
    let message = format!("gemini {step} failed: {}", error.message);
    if error.code == AUTHENTICATION_REQUIRED {
        AgentError::AgentAuthentication(message)
    } else {
        AgentError::AgentStartup(message)
    }
}

fn is_lost_answer(line: &str) -> bool {
    let answer = line
        .strip_prefix(r#"{"jsonrpc":"2.0","#)
        .is_some_and(|rest| rest.starts_with(r#""result""#) || rest.starts_with(r#""error""#));
    answer || line.contains(r#""stopReason":"#)
}

impl AcpAgent {
    async fn pull(&mut self) -> Result<Option<AgentEvent>, AgentError> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Ok(Some(event));
            }
            if let Some(failure) = self.failure.take() {
                self.wire.fail();
                return Err(failure);
            }
            let awaited = self.phase.awaited().map(|(step, _)| step);
            let line = match self.wire.next_frame(awaited).await {
                Ok(Some(line)) => line,
                Ok(None) => {
                    self.queue.extend(self.normalizer.cut_off());
                    if self.queue.is_empty() {
                        return Ok(None);
                    }
                    continue;
                }
                Err(err) => {
                    self.queue.extend(self.normalizer.cut_off());
                    self.failure = Some(err);
                    continue;
                }
            };
            if let Err(err) = self.feed_line(&line).await {
                self.rpc.close("agent stream failed");
                self.queue.extend(self.normalizer.cut_off());
                self.failure = Some(err);
            }
        }
    }

    async fn feed_line(&mut self, line: &str) -> Result<(), AgentError> {
        let Ok(Some(obj)) = parse_object_line(line) else {
            self.wire.record(line, None);
            self.queue.push_back(raw_line_event(line));
            if !self.wire.is_finished() && is_lost_answer(line) {
                return Err(AgentError::AgentProtocol(
                    "agy sent an answer that cannot be read".into(),
                ));
            }
            return Ok(());
        };
        let native_type = obj.get("method").and_then(Value::as_str);
        self.wire.record(line, native_type);
        match parse_incoming(&obj) {
            None => {
                self.queue.push_back(raw_object_event(&obj, native_type));
                if let Some(step) = frame_id(&obj).and_then(|id| self.awaiting(id)) {
                    return Err(no_result(super::AGENT_ID, step));
                }
            }
            Some(Incoming::Response { id, result }) => {
                if !self.answered(id, result).await? {
                    self.queue.push_back(raw_object_event(&obj, None));
                }
            }
            Some(Incoming::Request { id, method, params }) => {
                self.client_request(&id, &method, &params).await?;
            }
            Some(Incoming::Notification { method, .. })
                if matches!(self.phase, Phase::Confirming(_)) =>
            {
                self.queue.push_back(raw_object_event(&obj, Some(&method)));
            }
            Some(Incoming::Notification { method, params }) if method == "session/update" => {
                let events = self.normalizer.update(&params);
                self.queue.extend(events);
                locked(&self.live).context = self.normalizer.context().cloned();
                self.enforce_limit()?;
            }
            Some(Incoming::Notification { method, .. }) => {
                self.queue.push_back(raw_object_event(&obj, Some(&method)));
            }
        }
        Ok(())
    }

    fn awaiting(&self, id: u64) -> Option<&'static str> {
        match self.phase.awaited() {
            Some((step, expected)) => (expected == id).then_some(step),
            None => locked(&self.live).prompts.contains(&id).then_some(PROMPT),
        }
    }

    fn enforce_limit(&mut self) -> Result<(), AgentError> {
        if !self.normalizer.over_limit() || self.limit_enforced || self.wire.is_finished() {
            return Ok(());
        }
        self.limit_enforced = true;
        self.rpc.notify(
            CANCEL,
            Some(json!({"sessionId": self.normalizer.session_id()})),
        )
    }

    async fn answered(
        &mut self,
        id: u64,
        result: Result<Value, RpcError>,
    ) -> Result<bool, AgentError> {
        match self.phase {
            Phase::Initializing(expected) if expected == id => {
                let answer = result.map_err(|e| startup_error("initialize", &e))?;
                if let Some(missing) = self.options.missing_capability(&answer) {
                    return Err(AgentError::AgentStartup(format!(
                        "the installed agy does not support {missing} over ACP"
                    )));
                }
                let (method, params) = self
                    .options
                    .open_session_request(&self.request.working_directory);
                let shown = without_mcp_secrets(&params);
                self.phase = Phase::Opening(self.rpc.send_recorded(method, params, Some(shown))?);
            }
            Phase::Opening(expected) if expected == id => match result {
                Ok(answer) => self.opened(&answer)?,
                Err(error) => self.not_opened(error)?,
            },
            Phase::Confirming(expected) if expected == id => {
                let refused = self.unopened.take();
                return Err(match (result, refused) {
                    (Err(error), _) if error.code == SESSION_NOT_FOUND => {
                        startup_error("session", &error)
                    }
                    (_, Some(refused)) => refused,
                    (_, None) => {
                        AgentError::AgentStartup("agy did not open the conversation".into())
                    }
                });
            }
            Phase::Configuring(expected) if expected == id => {
                result.map_err(|e| startup_error("session settings", &e))?;
                self.configure()?;
            }
            Phase::Initializing(_)
            | Phase::Opening(_)
            | Phase::Confirming(_)
            | Phase::Configuring(_)
            | Phase::Running => {
                let (ours, last) = {
                    let mut live = locked(&self.live);
                    (live.prompts.remove(&id), live.prompts.is_empty())
                };
                if !ours {
                    return Ok(self.rpc.resolve(id, result));
                }
                self.prompt_ended(result, last).await;
            }
        }
        Ok(true)
    }

    fn not_opened(&mut self, error: RpcError) -> Result<(), AgentError> {
        let settled = matches!(error.code, AUTHENTICATION_REQUIRED | SESSION_NOT_FOUND);
        if self.options.resume.is_none() || settled {
            return Err(startup_error("session", &error));
        }
        let (_, params) = self
            .options
            .open_session_request(&self.request.working_directory);
        let shown = without_mcp_secrets(&params);
        self.unopened = Some(startup_error("session", &error));
        self.phase = Phase::Confirming(self.rpc.send_recorded(LOAD, params, Some(shown))?);
        Ok(())
    }

    fn opened(&mut self, answer: &Value) -> Result<(), AgentError> {
        let Some(session) = text_at(answer, "/sessionId").or(self
            .options
            .resume
            .as_deref()
            .filter(|_| !self.options.fork))
        else {
            return Err(AgentError::AgentProtocol(
                "agy opened a conversation without an id".into(),
            ));
        };
        let session = session.to_string();
        let models = Models::read(answer);
        if models.variants.is_empty() {
            return Err(AgentError::AgentStartup(NO_MODELS.into()));
        }
        self.normalizer.session_opened(&session);
        if let Some(model) = &self.options.model {
            self.settings.push_back(models.select(&session, model));
        }
        if let Some(effort) = &self.options.effort {
            self.settings.push_back(select_effort(&session, effort));
        }
        if text_at(answer, "/modes/currentModeId").is_some_and(|mode| mode != DEFAULT_MODE) {
            self.settings.push_back((
                "session/set_mode",
                json!({"sessionId": session, "modeId": DEFAULT_MODE}),
            ));
        }
        let model = self.options.model.clone().or(models.default.clone());
        self.normalizer.set_model(model.as_deref());
        self.queue.push_back(AgentEvent::with_native(
            EventType::SessionStarted,
            "session/new",
            json!({"session_id": session, "model": model}),
        ));
        let mut live = locked(&self.live);
        live.session_id = Some(session);
        live.model = model;
        drop(live);
        self.configure()
    }

    fn configure(&mut self) -> Result<(), AgentError> {
        if let Some((method, params)) = self.settings.pop_front() {
            self.phase = Phase::Configuring(self.rpc.send(method, params)?);
            return Ok(());
        }
        let session = self.normalizer.session_id().unwrap_or_default();
        let params = prompt_params(session, &self.request.prompt);
        let mut live = locked(&self.live);
        live.prompts.insert(self.rpc.send(PROMPT, params)?);
        self.phase = Phase::Running;
        Ok(())
    }

    async fn prompt_ended(&mut self, result: Result<Value, RpcError>, last: bool) {
        self.queue
            .extend(self.normalizer.prompt_answered(result.as_ref().ok()));
        if !last {
            return;
        }
        let ending = match &result {
            Ok(answer) => {
                let reason = text_at(answer, "/stopReason").unwrap_or("unknown");
                self.normalizer.ending(reason)
            }
            Err(error) => Ending::Failed(error.message.clone()),
        };
        self.wire.finish("the agy turn has finished");
        let mut payload = json!({
            "num_turns": self.normalizer.responses(),
            "total_cost_usd": Value::Null,
            "result_text": Value::Null,
            "session_id": self.normalizer.session_id(),
        });
        let used = self.normalizer.total();
        if used != Default::default() {
            payload["usage"] = json!(used.usage());
        }
        let (reason, native, subtype, message) = match ending {
            Ending::Failed(message) => {
                let subtype = self.limit_hit(&message).await.unwrap_or(TURN_FAILED);
                (
                    StopReason::Error,
                    TURN_FAILED.to_string(),
                    Some(subtype),
                    Some(message),
                )
            }
            Ending::Stopped {
                reason,
                native,
                subtype,
                message,
            } => {
                let limit = if subtype == Some(EMPTY_RESPONSE) {
                    self.limit_hit(message.as_deref().unwrap_or_default()).await
                } else {
                    None
                };
                let subtype = limit.or(subtype);
                (reason, native, subtype, message)
            }
        };
        if let Some(message) = message {
            let status = if matches!(subtype, Some(USAGE_LIMIT | RATE_LIMITED)) {
                Some(429)
            } else {
                error_status(&message).filter(|_| subtype == Some(TURN_FAILED))
            };
            if let Some(status) = status {
                payload["api_error_status"] = json!(status);
            }
            payload["error_message"] = json!(message);
            self.queue.push_back(AgentEvent::with_native(
                EventType::Error,
                PROMPT,
                json!({"message": message}),
            ));
        }
        payload["normalized_stop"] = json!(reason.as_str());
        payload["stop_reason"] = json!(native);
        payload["subtype"] = json!(subtype);
        payload["is_error"] = json!(reason != StopReason::Completed);
        self.queue.push_back(AgentEvent::with_native(
            EventType::SessionFinished,
            PROMPT,
            payload,
        ));
    }

    async fn limit_hit(&mut self, message: &str) -> Option<&'static str> {
        let named = match fault_kind(message) {
            Some(SESSION_LIMIT) => true,
            Some(QUOTA) => {
                self.queue.push_back(rejected_event(None, message));
                return None;
            }
            Some(_) => return None,
            None => false,
        };
        let usage = match read_usage(self.host.as_ref(), &self.request).await {
            Ok(usage) => usage,
            Err(err) => {
                self.usage_warning(format!("could not read agy usage: {err}"));
                Value::Null
            }
        };
        let model = locked(&self.live).model.clone();
        match quota_of(&usage, model.as_deref()) {
            Quota::Empty(bucket) => self.queue.push_back(rejected_event(Some(bucket), message)),
            Quota::Left if named => {
                self.usage_warning(
                    "agy refused the turn with a rate limit while its usage shows quota left"
                        .to_string(),
                );
                return Some(RATE_LIMITED);
            }
            Quota::Unknown if named => self.queue.push_back(rejected_event(None, message)),
            Quota::Left | Quota::Unknown => return None,
        }
        Some(USAGE_LIMIT)
    }

    fn usage_warning(&mut self, message: String) {
        self.queue.push_back(AgentEvent::with_native(
            EventType::Warning,
            "agy usage",
            json!({"message": message}),
        ));
    }

    async fn client_request(
        &mut self,
        id: &Value,
        method: &str,
        params: &Params,
    ) -> Result<(), AgentError> {
        if method == REQUEST_PERMISSION {
            self.approval(id, method, params).await;
            return Ok(());
        }
        let message = format!("agy request {method} is not supported by this host");
        self.queue.push_back(AgentEvent::with_native(
            EventType::Warning,
            method,
            json!({"message": message}),
        ));
        self.answer(id, method, Err(RpcError::method_not_found(message)));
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

    async fn approval(&mut self, id: &Value, method: &str, params: &Params) {
        let approval = approval_request(id, params);
        self.queue.push_back(requested_event(method, &approval));
        let mut resolved = resolve_approval(
            &self.approval_resolver,
            self.approval_timeout,
            approval.clone(),
        )
        .await;
        resolved.decision = enforceable(resolved.decision, &approval, params);
        self.queue.push_back(resolved_event(
            method,
            &approval.request_id,
            &approval.tool_name,
            &resolved,
        ));
        if let ApprovalDecision::Deny { message, .. } = &resolved.decision {
            self.normalizer.denied(&approval.tool_name);
            self.queue.push_back(AgentEvent::with_native(
                EventType::PermissionDenied,
                method,
                json!({
                    "tool_name": approval.tool_name,
                    "tool_use_id": approval.tool_use_id,
                    "tool_input": approval.tool_input,
                    "message": message,
                }),
            ));
        }
        self.answer(id, method, Ok(response(&resolved.decision, params)));
    }
}

impl RunningAgent for AcpAgent {
    fn native_session_id(&self) -> Option<String> {
        self.normalizer.session_id().map(str::to_string)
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
