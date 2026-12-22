use super::AGENT_ID;
use super::probe::{AGY_ADC_AUTH, EXECUTABLE, GEMINI_API_KEY};
use crate::adapter::{AgentOptions, ModelOption, ReasoningOption};
use crate::config::{AgentConfiguration, AuthenticationPolicy, PermissionPolicy};
use crate::errors::AgentError;
use crate::hosts::{DEFAULT_KILL_GRACE, ExecutionHost, ProcessPlan, StdinPlan};
use crate::mcp::{declared_mcp_servers, has_placeholder};
use crate::models::RunRequest;
use crate::options::{is_unset, non_empty};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{PathBuf, absolute};
use std::time::Duration;

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(20);
const NO_AUTO_UPDATE: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";
const EFFORT_SUFFIXES: [&str; 4] = ["low", "medium", "high", "xhigh"];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GeminiOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub appended_instructions: Option<String>,
    pub resume: Option<String>,
    pub fork: bool,
    pub mcp_servers: Vec<Value>,
    pub add_dirs: Vec<String>,
    pub partial_messages: bool,
    pub extra_cli_args: Vec<String>,
    pub warnings: Vec<String>,
}

fn refuse(key: &str, why: &str) -> AgentError {
    crate::options::refuse(AGENT_ID, key, why)
}

fn refusal(key: &str) -> Option<&'static str> {
    Some(match key {
        "agents" => "agy acp accepts no inline subagent definitions",
        "tools" | "disallowed_tools" => "agy acp has no per-session tool restriction",
        "sandbox_exec" => "it configures claude-code's bash sandbox, which agy does not have",
        "hooks" | "settings" => "it carries claude-code settings",
        "session_id" => "agy assigns its own conversation ids",
        "continue_conversation" => "resume a conversation by id instead",
        "max_budget_usd" => "agy acp reports no cost",
        "system_prompt" => "agy acp can only append to its system prompt; use append_system_prompt",
        "mcp_strict" => "agy acp always loads the MCP servers in its own config and plugins",
        _ => return None,
    })
}

fn option_warning(key: &str, value: &Value) -> Option<String> {
    let why = match key {
        "transport"
        | "effort"
        | "append_system_prompt"
        | "resume"
        | "fork_session"
        | "mcp_servers"
        | "add_dirs"
        | "include_partial_messages"
        | "skip_git_repo_check"
        | "extra_cli_args"
        | "approval_timeout_seconds"
        | "exit_grace_seconds"
        | "control_timeout_seconds"
        | "handshake_timeout_seconds" => return None,
        "skills" if value.as_str() == Some("all") => return None,
        "skills" => "agy loads every skill it finds; the selection is not applied",
        _ if is_unset(value) => return None,
        "allowed_tools" => "agy acp takes no pre-approvals; the permission policy decides",
        "setting_sources" => "agy always loads its own user and project settings",
        "suppress_coauthor" => "agy has no commit attribution setting",
        "include_hook_events" => "agy acp reports no hook events",
        "fallback_model" => "agy has no fallback model",
        "max_thinking_tokens" => "agy selects reasoning by effort, not tokens",
        _ => "the gemini adapter does not recognise it",
    };
    Some(format!("adapter option {key} ignored: {why}"))
}

impl GeminiOptions {
    pub fn parse(request: &RunRequest) -> Result<Self, AgentError> {
        let cfg = &request.configuration;
        match cfg.option("transport") {
            None | Some(Value::Null) => {}
            Some(Value::String(name)) if name == "acp" => {}
            Some(other) => {
                return Err(AgentError::UnsupportedCapability(format!(
                    "unknown gemini transport {other} (expected acp)"
                )));
            }
        }
        match cfg.permission_policy {
            PermissionPolicy::Auto | PermissionPolicy::Supervised => {}
            PermissionPolicy::Plan => {
                return Err(refuse(
                    "the plan permission policy",
                    "agy's plan mode is an instruction to the model; it does not block edits or commands",
                ));
            }
            PermissionPolicy::ReadOnly => {
                return Err(refuse(
                    "the read-only permission policy",
                    "agy has no read-only mode",
                ));
            }
        }
        let mut options = GeminiOptions {
            model: cfg.model_id.clone().filter(|model| !model.is_empty()),
            effort: cfg
                .reasoning_id
                .clone()
                .filter(|effort| !effort.is_empty())
                .or_else(|| non_empty(cfg, "effort")),
            appended_instructions: non_empty(cfg, "append_system_prompt"),
            resume: non_empty(cfg, "resume"),
            fork: cfg.option_bool("fork_session", false),
            add_dirs: cfg.option_string_list("add_dirs").unwrap_or_default(),
            partial_messages: cfg.option_bool("include_partial_messages", false),
            extra_cli_args: cfg.option_string_list("extra_cli_args").unwrap_or_default(),
            ..GeminiOptions::default()
        };
        for (key, value) in &cfg.adapter_options {
            if !is_unset(value)
                && let Some(why) = refusal(key)
            {
                return Err(refuse(key, why));
            }
            options.warnings.extend(option_warning(key, value));
        }
        if options.fork && options.resume.is_none() {
            return Err(refuse(
                "fork_session",
                "it needs resume to name the conversation",
            ));
        }
        for dir in &mut options.add_dirs {
            let resolved = absolute(request.working_directory.join(dir.as_str()))
                .map_err(|err| refuse("add_dirs", &format!("{dir:?} has no path: {err}")))?;
            *dir = resolved.to_string_lossy().into_owned();
        }
        if let Some(mode) = &cfg.mode_id {
            options.warnings.push(format!(
                "mode {mode:?} ignored: the permission policy selects agy's mode"
            ));
        }
        if let Some(value) = cfg.option("mcp_servers") {
            for (name, server) in declared_mcp_servers(AGENT_ID, value, &request.working_directory)?
            {
                let server = acp_mcp_server(&name, &server, &mut options.warnings)?;
                options.mcp_servers.push(server);
            }
        }
        Ok(options)
    }

    pub fn open_session_request(&self, cwd: &std::path::Path) -> (&'static str, Value) {
        let mut params = json!({"cwd": cwd, "mcpServers": self.mcp_servers});
        if !self.add_dirs.is_empty() {
            params["additionalDirectories"] = json!(self.add_dirs);
        }
        if let Some(text) = &self.appended_instructions {
            params["_meta"] = json!({"antigravity": {"systemPrompt": {"append": text}}});
        }
        let Some(session) = &self.resume else {
            return ("session/new", params);
        };
        params["sessionId"] = json!(session);
        let method = if self.fork {
            "session/fork"
        } else {
            "session/resume"
        };
        (method, params)
    }

    pub fn missing_capability(&self, initialized: &Value) -> Option<&'static str> {
        let has = |pointer: &str| {
            initialized
                .pointer("/agentCapabilities")
                .and_then(|capabilities| capabilities.pointer(pointer))
                .is_some_and(|value| *value != Value::Bool(false))
        };
        let http = self
            .mcp_servers
            .iter()
            .any(|server| server["type"] == "http");
        [
            (
                self.appended_instructions.is_some(),
                "/_meta/antigravity/systemPrompt/append",
                "appended instructions",
            ),
            (
                !self.add_dirs.is_empty(),
                "/sessionCapabilities/additionalDirectories",
                "added directories",
            ),
            (
                self.resume.is_some() && !self.fork,
                "/sessionCapabilities/resume",
                "session resume",
            ),
            (self.fork, "/sessionCapabilities/fork", "session fork"),
            (http, "/mcpCapabilities/http", "HTTP MCP servers"),
        ]
        .into_iter()
        .find(|(wanted, pointer, _)| *wanted && !has(pointer))
        .map(|(_, _, name)| name)
    }
}

pub fn without_mcp_secrets(params: &Value) -> Value {
    let mut shown = params.clone();
    let servers = shown.get_mut("mcpServers").and_then(Value::as_array_mut);
    for server in servers.into_iter().flatten() {
        for key in ["env", "headers"] {
            let pairs = server.get_mut(key).and_then(Value::as_array_mut);
            for pair in pairs.into_iter().flatten() {
                pair["value"] = json!("[REDACTED]");
            }
        }
    }
    shown
}

fn name_value_pairs(subject: &str, key: &str, value: &Value) -> Result<Value, AgentError> {
    let Value::Object(map) = value else {
        return Err(refuse(subject, &format!("{key} is not an object")));
    };
    let pairs: Vec<Value> = map
        .iter()
        .map(|(name, value)| json!({"name": name, "value": value}))
        .collect();
    Ok(Value::Array(pairs))
}

fn acp_mcp_server(
    name: &str,
    server: &Value,
    warnings: &mut Vec<String>,
) -> Result<Value, AgentError> {
    let subject = format!("MCP server {name:?}");
    let Value::Object(declared) = server else {
        return Err(refuse(&subject, "its definition is not an object"));
    };
    if has_placeholder(server) {
        return Err(refuse(
            &subject,
            "agy acp takes MCP values literally and does not expand ${VAR}",
        ));
    }
    let mut out = Map::from_iter([("name".to_string(), json!(name))]);
    let http = declared.contains_key("url");
    if http {
        out.insert("type".into(), json!("http"));
        out.insert("headers".into(), json!([]));
    } else {
        out.insert("args".into(), json!([]));
        out.insert("env".into(), json!([]));
    }
    for (key, value) in declared {
        match key.as_str() {
            "type" => match value.as_str() {
                Some("stdio") if !http => {}
                Some("http" | "streamable-http" | "streamable_http") if http => {}
                _ => {
                    return Err(refuse(
                        &subject,
                        &format!("agy acp has no {value} MCP transport for it"),
                    ));
                }
            },
            "url" => {
                out.insert(key.clone(), value.clone());
            }
            "headers" if http => {
                out.insert(key.clone(), name_value_pairs(&subject, key, value)?);
            }
            "command" | "args" if !http => {
                out.insert(key.clone(), value.clone());
            }
            "env" if !http => {
                out.insert(key.clone(), name_value_pairs(&subject, key, value)?);
            }
            _ => warnings.push(format!(
                "{subject}: field {key} ignored; agy acp has no equivalent"
            )),
        }
    }
    if !http && !out.contains_key("command") {
        return Err(refuse(&subject, "it has neither a command nor a url"));
    }
    Ok(Value::Object(out))
}

pub fn agy_plan(cfg: &AgentConfiguration, cwd: PathBuf, args: &[&str]) -> ProcessPlan {
    let mut argv = cfg
        .command_override
        .clone()
        .unwrap_or_else(|| vec![EXECUTABLE.to_string()]);
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    let mut denied = if cfg.authentication_policy == AuthenticationPolicy::AccountOnly {
        vec![GEMINI_API_KEY.to_string(), AGY_ADC_AUTH.to_string()]
    } else {
        Vec::new()
    };
    for name in &cfg.denied_environment {
        if !denied.contains(name) {
            denied.push(name.clone());
        }
    }
    let mut environment = cfg.environment.clone();
    environment.insert(NO_AUTO_UPDATE.into(), "true".into());
    ProcessPlan {
        argv,
        cwd: Some(cwd),
        environment,
        stdin: StdinPlan::Closed,
        denied_environment: denied,
    }
}

pub async fn read_output(
    host: &dyn ExecutionHost,
    plan: ProcessPlan,
    timeout: Duration,
) -> Result<Vec<String>, AgentError> {
    let mut process = host.spawn(plan).await?;
    let read = async {
        let mut lines = Vec::new();
        while let Some(line) = process.next_line().await? {
            lines.push(line);
        }
        Ok(lines)
    };
    let Ok(lines) = tokio::time::timeout(timeout, read).await else {
        process.kill(DEFAULT_KILL_GRACE).await;
        process.wait().await;
        return Err(AgentError::AgentProcessExited(format!(
            "no answer within {}s",
            timeout.as_secs()
        )));
    };
    let exit = process.wait().await;
    match exit.returncode {
        Some(0) => lines,
        code => Err(AgentError::AgentProcessExited(format!(
            "agy exited {code:?}: {}",
            exit.stderr_tail.unwrap_or_default().trim()
        ))),
    }
}

fn model_options(lines: &[String]) -> Vec<ModelOption> {
    let mut order: Vec<String> = Vec::new();
    let mut models: BTreeMap<String, ModelOption> = BTreeMap::new();
    for (id, name) in lines.iter().filter_map(|line| line.split_once('\t')) {
        let (id, name) = (id.trim(), name.trim());
        let effort = id
            .rsplit_once('-')
            .filter(|(_, suffix)| EFFORT_SUFFIXES.contains(suffix));
        let family = effort.map_or(id, |(family, _)| family);
        let model = models.entry(family.to_string()).or_insert_with(|| {
            order.push(family.to_string());
            let shown = effort
                .and_then(|_| name.rsplit_once(" ("))
                .map_or(name, |(shown, _)| shown);
            ModelOption {
                id: family.to_string(),
                display_name: shown.to_string(),
                reasoning_options: Vec::new(),
            }
        });
        if let Some((_, effort)) = effort {
            model.reasoning_options.push(ReasoningOption {
                id: effort.to_string(),
                display_name: effort.to_string(),
            });
        }
    }
    order.iter().filter_map(|id| models.remove(id)).collect()
}

pub async fn discover_models(
    host: &dyn ExecutionHost,
    command: Vec<String>,
    cwd: Option<PathBuf>,
) -> AgentOptions {
    let mut cfg = AgentConfiguration::new(AGENT_ID);
    cfg.command_override = Some(command);
    let mut plan = agy_plan(&cfg, PathBuf::new(), &["models"]);
    plan.cwd = cwd;
    let (models, problem) = match read_output(host, plan, DISCOVERY_TIMEOUT).await {
        Ok(lines) => (model_options(&lines), "agy listed no models".to_string()),
        Err(err) => (Vec::new(), err.to_string()),
    };
    let warnings = if models.is_empty() {
        vec![format!("gemini model discovery failed: {problem}")]
    } else {
        Vec::new()
    };
    AgentOptions {
        models,
        warnings,
        ..AgentOptions::default()
    }
}
