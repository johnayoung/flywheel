use super::AGENT_ID;
use super::commit_access::{self, PROFILE};
use crate::config::{AgentConfiguration, AuthenticationPolicy, PermissionPolicy};
use crate::errors::AgentError;
use crate::events::AgentEvent;
use crate::mcp::{PROJECT_MCP_CONFIG, declared_mcp_servers, has_placeholder};
use crate::models::RunRequest;
use crate::options::{is_unset, non_empty, warning_events};
use serde_json::{Map, Value, json};
use std::path::{Path, absolute};

pub const OPENAI_API_KEY: &str = "OPENAI_API_KEY";
pub const CODEX_API_KEY: &str = "CODEX_API_KEY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    AppServer,
    Exec,
}

impl Transport {
    pub fn from_configuration(cfg: &AgentConfiguration) -> Result<Self, AgentError> {
        match cfg.option("transport") {
            None | Some(Value::Null) => Ok(Transport::AppServer),
            Some(Value::String(name)) if name == "app-server" => Ok(Transport::AppServer),
            Some(Value::String(name)) if name == "exec" || name == "cli" => Ok(Transport::Exec),
            Some(other) => Err(AgentError::UnsupportedCapability(format!(
                "unknown codex transport {other} (expected app-server or exec)"
            ))),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodexOptions {
    pub effort: Option<String>,
    pub developer_instructions: Option<String>,
    pub base_instructions: Option<String>,
    pub resume: Option<String>,
    pub fork: bool,
    pub mcp_servers: Map<String, Value>,
    pub mcp_strict: bool,
    pub add_dirs: Vec<String>,
    pub partial_messages: bool,
    pub skip_git_repo_check: bool,
    pub extra_cli_args: Vec<String>,
    pub commit_profile: Option<Value>,
    pub warnings: Vec<String>,
}

fn refusal(key: &str) -> Option<&'static str> {
    Some(match key {
        "agents" => "the CLI accepts no inline subagent definitions",
        "tools" | "disallowed_tools" => "the CLI has no per-tool restriction",
        "sandbox_exec" => {
            "it configures claude-code's bash sandbox; use the supervised or read-only permission policy"
        }
        "hooks" | "settings" => "it carries claude-code settings",
        "session_id" => "the CLI assigns its own thread ids",
        "continue_conversation" => "resume a thread by id instead",
        "max_budget_usd" => "the CLI reports no cost",
        _ => return None,
    })
}

fn refuse(key: &str, why: &str) -> AgentError {
    crate::options::refuse(AGENT_ID, key, why)
}

impl CodexOptions {
    pub fn parse(request: &RunRequest, transport: Transport) -> Result<Self, AgentError> {
        let cfg = &request.configuration;
        let mut options = CodexOptions {
            effort: cfg
                .reasoning_id
                .clone()
                .filter(|effort| !effort.is_empty())
                .or_else(|| non_empty(cfg, "effort")),
            developer_instructions: non_empty(cfg, "append_system_prompt"),
            base_instructions: non_empty(cfg, "system_prompt"),
            resume: non_empty(cfg, "resume"),
            fork: cfg.option_bool("fork_session", false),
            mcp_strict: cfg.option_bool("mcp_strict", false),
            add_dirs: cfg.option_string_list("add_dirs").unwrap_or_default(),
            partial_messages: cfg.option_bool("include_partial_messages", false),
            skip_git_repo_check: cfg.option_bool("skip_git_repo_check", false),
            extra_cli_args: cfg.option_string_list("extra_cli_args").unwrap_or_default(),
            ..CodexOptions::default()
        };
        for (key, value) in &cfg.adapter_options {
            if !is_unset(value)
                && let Some(why) = refusal(key)
            {
                return Err(refuse(key, why));
            }
            if let Some(warning) = option_warning(key, value) {
                options.warnings.push(warning);
            }
        }
        if options.fork && options.resume.is_none() {
            return Err(refuse("fork_session", "it needs resume to name the thread"));
        }
        options.resolve_add_dirs(cfg.permission_policy, &request.working_directory)?;
        if cfg.permission_policy == PermissionPolicy::Supervised
            && let Some(branch) = &cfg.commit_branch
        {
            options.commit_profile =
                commit_access::profile(&request.working_directory, branch, &options.add_dirs)?;
        }
        if let Some(value) = cfg.option("mcp_servers") {
            options.load_mcp_servers(value, &request.working_directory)?;
        }
        if transport == Transport::Exec {
            options.check_exec(cfg)?;
        }
        Ok(options)
    }

    fn resolve_add_dirs(&mut self, policy: PermissionPolicy, cwd: &Path) -> Result<(), AgentError> {
        let writable = matches!(
            policy,
            PermissionPolicy::Auto | PermissionPolicy::Supervised
        );
        if !writable && !self.add_dirs.is_empty() {
            self.add_dirs.clear();
            self.warnings.push(format!(
                "adapter option add_dirs ignored: the {policy} permission policy writes nowhere"
            ));
        }
        for dir in &mut self.add_dirs {
            let resolved = absolute(cwd.join(dir.as_str()))
                .map_err(|err| refuse("add_dirs", &format!("{dir:?} has no path: {err}")))?;
            *dir = resolved.to_string_lossy().into_owned();
        }
        Ok(())
    }

    fn check_exec(&mut self, cfg: &AgentConfiguration) -> Result<(), AgentError> {
        let app_server_only = "only the app-server transport supports it";
        if self.base_instructions.is_some() {
            return Err(refuse("system_prompt", app_server_only));
        }
        if self.mcp_strict {
            return Err(refuse("mcp_strict", app_server_only));
        }
        if cfg.permission_policy == PermissionPolicy::Plan {
            return Err(refuse("the plan permission policy", app_server_only));
        }
        if let Some(max_turns) = cfg.max_turns {
            self.warnings.push(format!(
                "max_turns {max_turns} is not enforced: codex exec has no turn limit"
            ));
        }
        if self.partial_messages {
            self.warnings.push(
                "include_partial_messages has no effect: codex exec streams whole messages".into(),
            );
        }
        if self.resume.is_some() {
            self.warnings.push(
                "token usage is omitted: codex exec reports whole-thread totals on resume".into(),
            );
        }
        Ok(())
    }

    fn load_mcp_servers(&mut self, value: &Value, cwd: &Path) -> Result<(), AgentError> {
        let declared = declared_mcp_servers(AGENT_ID, value, cwd)?;
        for (name, server) in &declared {
            let server = codex_mcp_server(name, server, &mut self.warnings)?;
            self.mcp_servers.insert(name.clone(), server);
        }
        Ok(())
    }

    pub fn commit_profile_args(&self) -> Vec<String> {
        let Some(profile) = &self.commit_profile else {
            return Vec::new();
        };
        [
            format!("permissions.{PROFILE}={}", toml_inline(profile)),
            format!("default_permissions={}", json!(PROFILE)),
        ]
        .into_iter()
        .flat_map(|setting| ["-c".to_string(), setting])
        .collect()
    }

    pub fn warning_events(&self) -> Vec<AgentEvent> {
        warning_events(&self.warnings)
    }
}

fn option_warning(key: &str, value: &Value) -> Option<String> {
    let why = match key {
        "transport"
        | "effort"
        | "append_system_prompt"
        | "system_prompt"
        | "resume"
        | "fork_session"
        | "mcp_servers"
        | "mcp_strict"
        | "add_dirs"
        | "include_partial_messages"
        | "include_hook_events"
        | "skip_git_repo_check"
        | "extra_cli_args"
        | "approval_timeout_seconds"
        | "exit_grace_seconds"
        | "control_timeout_seconds"
        | "handshake_timeout_seconds" => return None,
        "skills" if value.as_str() == Some("all") => return None,
        "skills" => "codex loads every skill it finds; the selection is not applied",
        _ if is_unset(value) => return None,
        "allowed_tools" => "codex has no per-tool pre-approval; the permission policy decides",
        "setting_sources" => "codex always loads its own user and trusted project config",
        "suppress_coauthor" => "codex has no commit attribution setting",
        "fallback_model" => "codex has no fallback model",
        "max_thinking_tokens" => "codex selects reasoning by effort, not tokens",
        _ => "the codex adapter does not recognise it",
    };
    Some(format!("adapter option {key} ignored: {why}"))
}

fn codex_mcp_server(
    name: &str,
    server: &Value,
    warnings: &mut Vec<String>,
) -> Result<Value, AgentError> {
    let subject = format!("MCP server {name:?}");
    let Value::Object(declared) = server else {
        return Err(refuse(&subject, "its definition is not an object"));
    };
    let mut out = Map::new();
    for (key, value) in declared {
        match key.as_str() {
            "type" => match value.as_str() {
                Some("stdio" | "http" | "streamable-http" | "streamable_http") => {}
                _ => {
                    return Err(refuse(
                        &subject,
                        &format!("codex has no {value} MCP transport"),
                    ));
                }
            },
            "env" => {
                let Value::Object(env) = value else {
                    return Err(refuse(&subject, "env is not an object"));
                };
                let (inherited, literal): (Vec<_>, Vec<_>) =
                    env.iter().partition(|(variable, setting)| {
                        setting.as_str() == Some(&format!("${{{variable}}}"))
                    });
                if !inherited.is_empty() {
                    let names: Vec<&String> = inherited.iter().map(|(name, _)| *name).collect();
                    out.insert("env_vars".into(), json!(names));
                }
                if !literal.is_empty() {
                    let literal: Map<String, Value> = literal
                        .into_iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect();
                    out.insert("env".into(), Value::Object(literal));
                }
            }
            "headers" | "http_headers" => {
                out.insert("http_headers".into(), value.clone());
            }
            "command"
            | "args"
            | "cwd"
            | "url"
            | "enabled"
            | "env_vars"
            | "env_http_headers"
            | "bearer_token_env_var"
            | "enabled_tools"
            | "disabled_tools"
            | "startup_timeout_sec"
            | "tool_timeout_sec" => {
                out.insert(key.clone(), value.clone());
            }
            _ => warnings.push(format!(
                "{subject}: field {key} ignored; codex has no equivalent"
            )),
        }
    }
    let out = Value::Object(out);
    if has_placeholder(&out) {
        return Err(refuse(
            &subject,
            &format!("codex does not expand ${{VAR}} in {PROJECT_MCP_CONFIG}"),
        ));
    }
    Ok(out)
}

pub fn denied_environment(cfg: &AgentConfiguration) -> Vec<String> {
    let mut denied = if cfg.authentication_policy == AuthenticationPolicy::AccountOnly {
        vec![OPENAI_API_KEY.to_string(), CODEX_API_KEY.to_string()]
    } else {
        Vec::new()
    };
    for name in &cfg.denied_environment {
        if !denied.contains(name) {
            denied.push(name.clone());
        }
    }
    denied
}

pub fn command(cfg: &AgentConfiguration) -> Vec<String> {
    cfg.command_override
        .clone()
        .unwrap_or_else(|| vec!["codex".to_string()])
}

pub fn toml_inline(value: &Value) -> String {
    match value {
        Value::Null => "\"\"".to_string(),
        Value::Bool(_) | Value::Number(_) | Value::String(_) => value.to_string(),
        Value::Array(items) => {
            let items: Vec<String> = items.iter().map(toml_inline).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let entries: Vec<String> = map
                .iter()
                .filter(|(_, value)| !value.is_null())
                .map(|(key, value)| format!("{}={}", json!(key), toml_inline(value)))
                .collect();
            format!("{{{}}}", entries.join(","))
        }
    }
}
