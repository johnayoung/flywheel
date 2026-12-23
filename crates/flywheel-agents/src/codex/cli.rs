use crate::adapter::{AdapterServices, RunningAgent};
use crate::codex::faults::{status_in_message, text_only_rejection};
use crate::codex::items::{ItemNormalizer, ItemPhase};
use crate::codex::options::{CodexOptions, Transport, command, denied_environment, toml_inline};
use crate::config::PermissionPolicy;
use crate::errors::AgentError;
use crate::events::{AgentEvent, EventType};
use crate::hosts::{ProcessPlan, StdinPlan};
use crate::jsonl::{
    JsonLinesAgent, JsonLinesSettings, LineNormalizer, LineOutcome, parse_object_line,
    raw_object_event,
};
use crate::models::{RunRequest, StopReason, Usage};
use crate::usage::TokenCounts;
use serde_json::{Map, Value, json};

pub fn build_cli_plan(request: &RunRequest) -> Result<ProcessPlan, AgentError> {
    build_exec_plan(request, &CodexOptions::parse(request, Transport::Exec)?)
}

fn build_exec_plan(
    request: &RunRequest,
    options: &CodexOptions,
) -> Result<ProcessPlan, AgentError> {
    let cfg = &request.configuration;
    let mut argv = command(cfg);
    argv.extend(["exec", "--json"].map(String::from));
    if let Some(model) = cfg.model_id.as_deref().filter(|m| !m.is_empty()) {
        argv.extend(["--model".to_string(), model.to_string()]);
    }
    match cfg.permission_policy {
        PermissionPolicy::Auto => {
            argv.push("--dangerously-bypass-approvals-and-sandbox".to_string())
        }
        PermissionPolicy::Supervised if options.commit_profile.is_some() => {
            argv.extend(options.commit_profile_args())
        }
        PermissionPolicy::Supervised => {
            argv.extend(["--sandbox", "workspace-write"].map(String::from))
        }
        PermissionPolicy::ReadOnly => argv.extend(["--sandbox", "read-only"].map(String::from)),
        PermissionPolicy::Plan => {
            return Err(AgentError::UnsupportedCapability(
                "codex exec has no plan mode; use the app-server transport or read-only".into(),
            ));
        }
    }
    let mut overrides = Vec::new();
    if let Some(effort) = &options.effort {
        overrides.push(("model_reasoning_effort", json!(effort)));
    }
    if let Some(instructions) = &options.developer_instructions {
        overrides.push(("developer_instructions", json!(instructions)));
    }
    if !options.mcp_servers.is_empty() {
        overrides.push(("mcp_servers", json!(options.mcp_servers)));
    }
    for (key, value) in overrides {
        argv.extend(["-c".to_string(), format!("{key}={}", toml_inline(&value))]);
    }
    let profiled = options.commit_profile.is_some();
    for dir in options.add_dirs.iter().filter(|_| !profiled) {
        argv.extend(["--add-dir".to_string(), dir.clone()]);
    }
    argv.extend(options.extra_cli_args.iter().cloned());
    if options.skip_git_repo_check {
        argv.push("--skip-git-repo-check".to_string());
    }
    if let Some(thread) = &options.resume {
        let verb = if options.fork { "fork" } else { "resume" };
        argv.extend([verb.to_string(), thread.clone()]);
    }
    argv.push("-".to_string());
    Ok(ProcessPlan {
        argv,
        cwd: Some(request.working_directory.clone()),
        environment: cfg.environment.clone(),
        stdin: StdinPlan::Payload(request.prompt.clone()),
        denied_environment: denied_environment(cfg),
    })
}

fn coerce_usage(raw: Option<&Value>) -> Option<Usage> {
    let raw = raw.filter(|raw| raw.is_object())?;
    let keys = [
        "input_tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "output_tokens",
    ];
    Some(TokenCounts::read(raw, keys).usage())
}

#[derive(Debug, Default)]
pub struct CodexStreamNormalizer {
    session_id: Option<String>,
    turns: i64,
    items: ItemNormalizer,
    omit_usage: bool,
}

impl CodexStreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn omitting_usage(mut self, omit: bool) -> Self {
        self.omit_usage = omit;
        self
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn feed_line(&mut self, line: &str) -> LineOutcome {
        let obj = match parse_object_line(line) {
            Ok(None) => return LineOutcome::default(),
            Ok(Some(obj)) => obj,
            Err(()) => return LineOutcome::raw_line(line.trim()),
        };
        let native_type = obj.get("type").and_then(Value::as_str).map(str::to_string);
        match native_type.as_deref() {
            Some("thread.started") => {
                if let Some(sid) = obj.get("thread_id").and_then(Value::as_str) {
                    self.session_id = Some(sid.to_string());
                }
                LineOutcome::events(
                    native_type.clone(),
                    vec![AgentEvent::with_native(
                        EventType::SessionStarted,
                        "thread.started",
                        json!({"session_id": self.session_id}),
                    )],
                )
            }
            Some("turn.started") => LineOutcome::events(native_type, Vec::new()),
            Some("turn.completed") => self.turn_completed(&obj),
            Some("turn.failed") => self.turn_failed(&obj),
            Some("error") => LineOutcome::events(
                native_type.clone(),
                vec![AgentEvent::with_native(
                    EventType::Error,
                    "error",
                    json!({"message": obj.get("message").cloned().unwrap_or(Value::Null)}),
                )],
            ),
            Some("item.started") => self.item(&obj, ItemPhase::Started, "item.started"),
            Some("item.updated") => self.item(&obj, ItemPhase::Updated, "item.updated"),
            Some("item.completed") => self.item(&obj, ItemPhase::Completed, "item.completed"),
            _ => LineOutcome::events(
                native_type.clone(),
                vec![raw_object_event(&obj, native_type.as_deref())],
            ),
        }
    }

    fn item(
        &mut self,
        obj: &Map<String, Value>,
        phase: ItemPhase,
        native_type: &str,
    ) -> LineOutcome {
        let events = obj
            .get("item")
            .and_then(Value::as_object)
            .and_then(|item| self.items.item(item, phase, native_type))
            .unwrap_or_else(|| vec![raw_object_event(obj, Some(native_type))]);
        LineOutcome::events(Some(native_type.to_string()), events)
    }

    fn finished_payload(
        &self,
        stop: StopReason,
        native: &str,
        is_error: bool,
        usage: Option<Usage>,
    ) -> Value {
        let mut payload = json!({
            "normalized_stop": stop.as_str(),
            "stop_reason": native,
            "subtype": Value::Null,
            "is_error": is_error,
            "num_turns": self.turns,
            "total_cost_usd": Value::Null,
            "result_text": Value::Null,
            "session_id": self.session_id,
        });
        if let Some(usage) = usage.filter(|_| !self.omit_usage) {
            payload["usage"] = json!(usage);
        }
        payload
    }

    fn turn_completed(&mut self, obj: &Map<String, Value>) -> LineOutcome {
        self.turns += 1;
        let payload = self.finished_payload(
            StopReason::Completed,
            "turn.completed",
            false,
            coerce_usage(obj.get("usage")),
        );
        LineOutcome {
            native_type: Some("turn.completed".into()),
            events: vec![AgentEvent::with_native(
                EventType::SessionFinished,
                "turn.completed",
                payload,
            )],
            control: None,
            finished: true,
        }
    }

    fn turn_failed(&mut self, obj: &Map<String, Value>) -> LineOutcome {
        self.turns += 1;
        let message = obj
            .get("error")
            .and_then(|e| e.get("message"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut payload = self.finished_payload(
            StopReason::Error,
            "turn.failed",
            true,
            coerce_usage(obj.get("usage")),
        );
        let text = message.as_str().unwrap_or_default();
        if let Some(status) = status_in_message(text) {
            payload["api_error_status"] = json!(status);
        }
        let mut events = vec![AgentEvent::with_native(
            EventType::Error,
            "turn.failed",
            json!({"message": message}),
        )];
        events.extend(text_only_rejection("turn.failed", text));
        events.push(AgentEvent::with_native(
            EventType::SessionFinished,
            "turn.failed",
            payload,
        ));
        LineOutcome {
            native_type: Some("turn.failed".into()),
            events,
            control: None,
            finished: true,
        }
    }
}

impl LineNormalizer for CodexStreamNormalizer {
    fn feed_line(&mut self, line: &str) -> LineOutcome {
        CodexStreamNormalizer::feed_line(self, line)
    }

    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

pub async fn start_cli_agent(
    request: &RunRequest,
    services: &AdapterServices,
) -> Result<Box<dyn RunningAgent>, AgentError> {
    let options = CodexOptions::parse(request, Transport::Exec)?;
    let plan = build_exec_plan(request, &options)?;
    let process = services.host.spawn(plan).await?;
    let agent = JsonLinesAgent::new(
        process,
        services.recorder.clone(),
        CodexStreamNormalizer::new().omitting_usage(options.resume.is_some()),
        services.approval_resolver.clone(),
        JsonLinesSettings::default(),
    );
    Ok(Box::new(
        agent.with_initial_events(options.warning_events()),
    ))
}
