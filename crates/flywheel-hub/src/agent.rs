pub mod claude;
pub mod codex;
pub mod crossing;
pub mod gemini;

use crate::status::Signal;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, clap::ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    Shell,
    Claude,
    Codex,
    Gemini,
}

#[derive(Debug)]
pub struct Traits {
    pub name: &'static str,
    pub label: &'static str,
    pub launch_fields: &'static [&'static str],
    pub env_markers: &'static [&'static str],
    pub conversation_keys: &'static [&'static str],
    pub preassigned_conversation: bool,
    pub takes_account: bool,
    pub hooks_cover_turns: bool,
    pub hooks_ask_permission: bool,
    pub hooks_precede_dialogs: bool,
    pub no_ends_turn: bool,
    pub hides_hub_calls: bool,
    pub cost_from_prices: bool,
    pub defers_tools: bool,
    pub ctrl_j_newline: bool,
    pub types_only_at_prompt: bool,
    pub screen_file: &'static str,
    pub screen_rules: &'static str,
    pub install: &'static str,
    pub models: &'static str,
    pub expected: bool,
    pub update_args: Option<&'static [&'static str]>,
}

const SHELL: Traits = Traits {
    name: "shell",
    label: "shell",
    launch_fields: &[],
    env_markers: &[],
    conversation_keys: &[],
    preassigned_conversation: false,
    takes_account: false,
    hooks_cover_turns: false,
    hooks_ask_permission: false,
    hooks_precede_dialogs: false,
    no_ends_turn: false,
    hides_hub_calls: false,
    cost_from_prices: false,
    defers_tools: false,
    ctrl_j_newline: false,
    types_only_at_prompt: false,
    screen_file: "shell.toml",
    screen_rules: include_str!("../detect/shell.toml"),
    install: "",
    models: "",
    expected: false,
    update_args: None,
};

impl SessionKind {
    pub const DEFAULT_AGENT: Self = Self::Claude;

    pub fn all() -> &'static [Self] {
        clap::ValueEnum::value_variants()
    }

    pub fn agents() -> impl Iterator<Item = Self> {
        Self::all().iter().copied().filter(|kind| kind.is_agent())
    }

    pub fn traits(self) -> &'static Traits {
        match self {
            Self::Shell => &SHELL,
            Self::Claude => &claude::TRAITS,
            Self::Codex => &codex::TRAITS,
            Self::Gemini => &gemini::TRAITS,
        }
    }

    pub fn as_str(self) -> &'static str {
        self.traits().name
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::all().iter().copied().find(|k| k.as_str() == name)
    }

    pub fn is_agent(self) -> bool {
        !matches!(self, Self::Shell)
    }

    pub fn new_conversation(self) -> Option<String> {
        self.traits()
            .preassigned_conversation
            .then(|| uuid::Uuid::new_v4().hyphenated().to_string())
    }
}

pub fn agent_names() -> impl Iterator<Item = &'static str> {
    SessionKind::agents().map(SessionKind::as_str)
}

pub fn kind_names(separator: &str) -> String {
    let names: Vec<&str> = SessionKind::all().iter().map(|k| k.as_str()).collect();
    names.join(separator)
}

pub fn agent_parser() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(agent_names())
}

pub fn kind_parser() -> clap::builder::PossibleValuesParser {
    clap::builder::PossibleValuesParser::new(SessionKind::all().iter().map(|k| k.as_str()))
}

pub fn is_agent_name(name: &str) -> bool {
    SessionKind::parse(name).is_some_and(SessionKind::is_agent)
}

pub fn agents_or() -> String {
    listed(&agent_names().map(str::to_owned).collect::<Vec<_>>(), "or")
}

pub fn listed(names: &[String], word: &str) -> String {
    match names.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} {word} {last}", rest.join(", ")),
        None => String::new(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPrograms {
    pub claude: String,
    pub codex: String,
    pub gemini: String,
}

impl Default for AgentPrograms {
    fn default() -> Self {
        Self {
            claude: "claude".into(),
            codex: "codex".into(),
            gemini: gemini::PROGRAM.into(),
        }
    }
}

impl AgentPrograms {
    pub fn program(&self, kind: SessionKind) -> Option<&str> {
        match kind {
            SessionKind::Shell => None,
            SessionKind::Claude => Some(&self.claude),
            SessionKind::Codex => Some(&self.codex),
            SessionKind::Gemini => Some(&self.gemini),
        }
    }
}

pub fn resolve_program(program: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    if program.is_empty() {
        return None;
    }
    if program.contains('/') {
        let candidate = PathBuf::from(program);
        return is_executable(&candidate).then_some(candidate);
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(program))
        .find(|candidate| is_executable(candidate))
}

pub fn which(program: &str) -> Option<PathBuf> {
    resolve_program(program, std::env::var_os("PATH").as_deref())
}

const USER_BIN_DIRS: [&str; 2] = [".local/bin", ".claude/local"];

pub fn resolve_agent_program(
    program: &str,
    path: Option<&OsStr>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    resolve_program(program, path).or_else(|| {
        if program.is_empty() || program.contains('/') {
            return None;
        }
        let home = home?;
        USER_BIN_DIRS
            .iter()
            .map(|dir| home.join(dir).join(program))
            .find(|candidate| is_executable(candidate))
    })
}

pub fn which_agent(program: &str) -> Option<PathBuf> {
    resolve_agent_program(
        program,
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

const SHARED_ENV_MARKER: &str = "AI_AGENT";

pub fn inherited_agent_env() -> impl Iterator<Item = &'static str> {
    SessionKind::all()
        .iter()
        .flat_map(|kind| kind.traits().env_markers.iter().copied())
        .chain([SHARED_ENV_MARKER])
}

pub const HOOK_PATH: &str = "/api/telemetry/hook";

pub const MCP_PATH: &str = "/api/telemetry/mcp";

pub const SESSION_HEADER: &str = "x-flywheel-session";

pub const SECRET_HEADER: &str = "x-flywheel-secret";

pub const CAPTURE_PATH: &str = "/api/telemetry/capture";

pub const CAPTURE_HEADER: &str = "x-flywheel-capture";

pub const BATCH_HEADER: &str = "x-flywheel-batch";

pub const BUDGET_HEADER: &str = "x-flywheel-budget";

pub const BATCH_ENV: &str = "FLYWHEEL_BATCH";

pub const BUDGET_ENV: &str = "FLYWHEEL_BATCH_BUDGET";

pub fn sh_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

pub fn with_session_dirs(text: &str, artifacts: Option<&Path>) -> String {
    match artifacts {
        Some(dir) => format!(
            "{text} Your artifacts dir is {}; your scratch dir is {}.",
            dir.display(),
            crate::artifacts::scratch_dir(dir).display()
        ),
        None => text.to_owned(),
    }
}

pub fn with_lead_instructions(text: String, lead: Option<&str>) -> String {
    match lead.map(str::trim).filter(|l| !l.is_empty()) {
        Some(lead) => format!("{text}\n\n{lead}"),
        None => text,
    }
}

pub const MAX_MODEL_CHARS: usize = 100;

pub const MAX_PROMPT_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AgentLaunch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<String>,
}

impl AgentLaunch {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn validated(&self, kind: SessionKind) -> Result<Self, String> {
        let clean = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        };
        let launch = Self {
            model: clean(&self.model),
            effort: clean(&self.effort),
            permission_mode: clean(&self.permission_mode),
            approval: clean(&self.approval),
            sandbox: clean(&self.sandbox),
        };
        if launch.is_empty() {
            return Ok(launch);
        }
        if let Some(model) = launch.model.as_deref().filter(|_| kind.is_agent()) {
            validate_model(model)?;
        }
        match kind {
            SessionKind::Claude => claude::check_launch(&launch)?,
            SessionKind::Codex => codex::check_launch(&launch)?,
            SessionKind::Gemini => gemini::check_launch(&launch)?,
            SessionKind::Shell => {
                return Err("a shell session takes no model, effort or permission mode".into());
            }
        }
        Ok(launch)
    }

    pub fn set_model(&mut self, model: String) {
        if self.model.as_ref() != Some(&model) {
            self.effort = None;
        }
        self.model = Some(model);
    }

    pub fn args(&self, kind: SessionKind) -> Vec<String> {
        match kind {
            SessionKind::Claude => claude::option_args(self),
            SessionKind::Codex => codex::option_args(self),
            SessionKind::Gemini => gemini::option_args(self),
            SessionKind::Shell => Vec::new(),
        }
    }

    pub fn read_only(kind: SessionKind) -> Self {
        match kind {
            SessionKind::Claude => claude::read_only_launch(),
            SessionKind::Codex => codex::read_only_launch(),
            SessionKind::Gemini => gemini::read_only_launch(),
            SessionKind::Shell => Self::default(),
        }
    }

    pub fn reviewer(kind: SessionKind) -> Self {
        match kind {
            SessionKind::Claude => claude::reviewer_launch(),
            SessionKind::Codex | SessionKind::Gemini | SessionKind::Shell => Self::read_only(kind),
        }
    }

    pub fn same_permissions(&self, other: &Self) -> bool {
        self.permission_mode == other.permission_mode
            && self.approval == other.approval
            && self.sandbox == other.sandbox
    }

    pub fn bypasses_permissions(&self) -> bool {
        SessionKind::all().iter().any(|kind| match kind {
            SessionKind::Claude => claude::bypasses(self),
            SessionKind::Codex => codex::bypasses(self),
            SessionKind::Gemini => gemini::bypasses(self),
            SessionKind::Shell => false,
        })
    }
}

fn one_of(value: Option<&str>, allowed: &[&str], what: &str, option: &str) -> Result<(), String> {
    match value {
        Some(v) if !allowed.contains(&v) => Err(format!(
            "{what} {v:?} is not one of {} ({option})",
            allowed.join(", ")
        )),
        _ => Ok(()),
    }
}

fn flags(given: &[(&str, &Option<String>)]) -> Vec<String> {
    given
        .iter()
        .filter_map(|(flag, value)| Some([(*flag).to_owned(), (*value).clone()?]))
        .flatten()
        .collect()
}

pub fn validate_model(model: &str) -> Result<(), String> {
    if model.chars().count() > MAX_MODEL_CHARS {
        return Err(format!("model is longer than {MAX_MODEL_CHARS} characters"));
    }
    let ok = model.starts_with(|c: char| c.is_ascii_alphanumeric())
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_:/@[]".contains(c));
    if !ok {
        return Err(format!(
            "model {model:?} may only hold letters, digits and . - _ : / @ [ ] (and starts with a letter or digit)"
        ));
    }
    Ok(())
}

pub fn validate_prompt(prompt: Option<&str>) -> Result<Option<String>, String> {
    let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) else {
        return Ok(None);
    };
    if prompt.len() > MAX_PROMPT_BYTES {
        return Err(format!(
            "the initial prompt is larger than {MAX_PROMPT_BYTES} bytes"
        ));
    }
    if prompt.contains('\0') {
        return Err("the initial prompt holds a NUL byte".into());
    }
    Ok(Some(prompt.trim_end().to_owned()))
}

pub fn prompt_args(kind: SessionKind, prompt: &str) -> Vec<String> {
    match kind {
        SessionKind::Claude => claude::prompt_args(prompt),
        SessionKind::Codex => codex::prompt_args(prompt),
        SessionKind::Gemini | SessionKind::Shell => Vec::new(),
    }
}

pub fn prompt_waits(kind: SessionKind) -> bool {
    match kind {
        SessionKind::Gemini => true,
        SessionKind::Claude | SessionKind::Codex | SessionKind::Shell => false,
    }
}

pub fn toml_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for c in raw.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Reading {
    pub signal: Option<Signal>,
    pub detail: Option<String>,
    pub from_subagent: bool,
}

pub fn read_report(
    kind: SessionKind,
    event: &str,
    qualifier: Option<&str>,
    payload: &serde_json::Value,
) -> Reading {
    match kind {
        SessionKind::Claude => claude::read_report(event, qualifier, payload),
        SessionKind::Codex => codex::read_report(event, payload),
        SessionKind::Gemini => gemini::read_report(event, payload),
        SessionKind::Shell => Reading::default(),
    }
}

pub fn reported_conversation(kind: SessionKind, payload: &serde_json::Value) -> Option<String> {
    kind.traits()
        .conversation_keys
        .iter()
        .find_map(|key| payload.get(key))
        .and_then(|v| v.as_str())
        .filter(|id| is_conversation_id(id))
        .map(str::to_owned)
}

pub fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let word = text
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = word.split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
            .ok()
    });
    Some((parts.next()??, parts.next()??, parts.next()??))
}

pub fn is_tool_shell(kind: SessionKind, command: &str) -> bool {
    match kind {
        SessionKind::Claude | SessionKind::Shell => claude::is_tool_shell(command),
        SessionKind::Codex => codex::is_tool_shell(command),
        SessionKind::Gemini => gemini::is_tool_shell(command),
    }
}

pub fn is_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn resolves_bare_names_on_path_in_order_and_skips_non_executables() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        script(&first, "claude", 0o644);
        let found = script(&second, "claude", 0o755);
        script(&first, "codex", 0o755);
        std::fs::create_dir(second.join("codex")).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();

        assert_eq!(resolve_program("claude", Some(&path)), Some(found));
        assert_eq!(
            resolve_program("codex", Some(&path)),
            Some(first.join("codex"))
        );
        assert_eq!(resolve_program("missing", Some(&path)), None);
        assert_eq!(resolve_program("claude", None), None);
        assert_eq!(resolve_program("", Some(&path)), None);
    }

    #[cfg(unix)]
    #[test]
    fn agent_clis_off_path_are_found_in_the_user_install_dirs() {
        let home = tempfile::tempdir().unwrap();
        let on_path = tempfile::tempdir().unwrap();
        let local = home.path().join(".local/bin");
        std::fs::create_dir_all(&local).unwrap();
        let native = script(&local, "claude", 0o755);
        let path = std::env::join_paths([on_path.path()]).unwrap();
        assert_eq!(
            resolve_agent_program("claude", Some(&path), Some(home.path())),
            Some(native)
        );
        let first = script(on_path.path(), "claude", 0o755);
        assert_eq!(
            resolve_agent_program("claude", Some(&path), Some(home.path())),
            Some(first)
        );
        assert_eq!(
            resolve_agent_program("codex", Some(&path), Some(home.path())),
            None
        );
        assert_eq!(
            resolve_agent_program("/nowhere/claude", Some(&path), Some(home.path())),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn paths_with_a_slash_are_used_as_is() {
        let dir = tempfile::tempdir().unwrap();
        let exe = script(dir.path(), "agent", 0o755);
        let plain = script(dir.path(), "notes", 0o600);
        let exe_str = exe.to_str().unwrap();
        assert_eq!(resolve_program(exe_str, None), Some(exe.clone()));
        assert_eq!(resolve_program(plain.to_str().unwrap(), None), None);
        let path = std::env::join_paths([dir.path()]).unwrap();
        assert_eq!(resolve_program("./agent-missing", Some(&path)), None);
    }

    #[test]
    fn kinds_serialize_as_lowercase_names() {
        for &kind in SessionKind::all() {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{}\"", kind.as_str()));
        }
        assert_eq!(SessionKind::default(), SessionKind::Shell);
        assert_eq!(agents_or(), "claude, codex or gemini");
        assert_eq!(SessionKind::parse("codex"), Some(SessionKind::Codex));
        assert_eq!(SessionKind::parse("Codex"), None);
        assert!(SessionKind::Claude.is_agent() && !SessionKind::Shell.is_agent());
    }

    #[test]
    fn launch_options_build_each_clis_flags_and_refuse_the_wrong_kind() {
        let claude = AgentLaunch {
            model: Some(" opus ".into()),
            permission_mode: Some("acceptEdits".into()),
            ..AgentLaunch::default()
        }
        .validated(SessionKind::Claude)
        .unwrap();
        assert_eq!(
            claude.args(SessionKind::Claude),
            ["--model", "opus", "--permission-mode", "acceptEdits"]
        );
        assert!(!claude.bypasses_permissions());
        let codex = AgentLaunch {
            model: Some("gpt-5-codex".into()),
            approval: Some("on-request".into()),
            sandbox: Some("workspace-write".into()),
            ..AgentLaunch::default()
        }
        .validated(SessionKind::Codex)
        .unwrap();
        assert_eq!(
            codex.args(SessionKind::Codex),
            [
                "-m",
                "gpt-5-codex",
                "-a",
                "on-request",
                "-s",
                "workspace-write"
            ]
        );
        let blank = AgentLaunch {
            model: Some("  ".into()),
            ..AgentLaunch::default()
        };
        let blank = blank.validated(SessionKind::Shell).unwrap();
        assert!(blank.is_empty() && blank.args(SessionKind::Claude).is_empty());
        let bypass = AgentLaunch {
            permission_mode: Some(claude::BYPASS_MODE.into()),
            ..AgentLaunch::default()
        };
        assert!(
            bypass
                .validated(SessionKind::Claude)
                .unwrap()
                .bypasses_permissions()
        );
        let refused = |launch: AgentLaunch, kind: SessionKind| launch.validated(kind).unwrap_err();
        let effort = |level: &str| AgentLaunch {
            effort: Some(level.into()),
            ..AgentLaunch::default()
        };
        assert_eq!(
            effort("xhigh").args(SessionKind::Claude),
            ["--effort", "xhigh"]
        );
        assert_eq!(
            effort("ultra").args(SessionKind::Codex),
            ["-c", "model_reasoning_effort=\"ultra\""]
        );
        assert!(effort("xhigh").validated(SessionKind::Claude).is_ok());
        assert!(refused(effort("ultra"), SessionKind::Claude).contains("xhigh"));
        assert!(refused(effort("none\""), SessionKind::Codex).contains("ultra"));
        assert!(refused(effort("high"), SessionKind::Gemini).contains("model"));
        assert!(refused(effort("high"), SessionKind::Shell).contains("shell"));
        let mut own = AgentLaunch {
            model: Some("opus".into()),
            ..effort("max")
        };
        own.set_model("opus".into());
        assert_eq!(own.effort.as_deref(), Some("max"));
        own.set_model("haiku".into());
        assert_eq!(own.effort, None, "an effort goes with its model");
        let model = |m: &str| AgentLaunch {
            model: Some(m.into()),
            ..AgentLaunch::default()
        };
        assert!(refused(model("opus"), SessionKind::Shell).contains("shell"));
        assert!(
            refused(model("--dangerously-skip-permissions"), SessionKind::Claude).contains("model")
        );
        assert!(refused(model("a b"), SessionKind::Claude).contains("model"));
        assert!(
            model("claude-opus-5-5[1m]")
                .validated(SessionKind::Claude)
                .is_ok()
        );
        let mode = |m: &str| AgentLaunch {
            permission_mode: Some(m.into()),
            ..AgentLaunch::default()
        };
        assert!(refused(mode("yolo"), SessionKind::Claude).contains("acceptEdits"));
        assert!(refused(mode("plan"), SessionKind::Codex).contains("Claude"));
        let approval = AgentLaunch {
            approval: Some("never".into()),
            ..AgentLaunch::default()
        };
        assert!(refused(approval.clone(), SessionKind::Claude).contains("Codex"));
        let sandbox = AgentLaunch {
            sandbox: Some("everything".into()),
            ..AgentLaunch::default()
        };
        assert!(refused(sandbox, SessionKind::Codex).contains("read-only"));
    }

    #[test]
    fn prompts_go_last_after_a_double_dash() {
        assert_eq!(
            prompt_args(SessionKind::Claude, "-v means verbose\nfix it"),
            ["--", "-v means verbose\nfix it"]
        );
        assert_eq!(prompt_args(SessionKind::Codex, "review"), ["--", "review"]);
        assert!(prompt_args(SessionKind::Shell, "x").is_empty());
        assert_eq!(validate_prompt(None), Ok(None));
        assert_eq!(validate_prompt(Some(" \n ")), Ok(None));
        assert_eq!(validate_prompt(Some("go\n\n")), Ok(Some("go".into())));
        assert!(validate_prompt(Some("a\0b")).is_err());
        assert!(validate_prompt(Some(&"x".repeat(MAX_PROMPT_BYTES + 1))).is_err());
    }
}
