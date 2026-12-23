use super::*;

pub const TRAITS: Traits = Traits {
    name: "claude",
    label: "Claude Code",
    launch_fields: &["model", "effort", "permission_mode"],
    env_markers: &[
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_SSE_PORT",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_PID",
        "CLAUDE_EFFORT",
    ],
    conversation_keys: &["session_id"],
    preassigned_conversation: true,
    takes_account: true,
    hooks_cover_turns: true,
    hooks_ask_permission: true,
    hooks_precede_dialogs: false,
    no_ends_turn: false,
    hides_hub_calls: false,
    cost_from_prices: false,
    defers_tools: true,
    ctrl_j_newline: true,
    types_only_at_prompt: false,
    screen_file: "claude.toml",
    screen_rules: include_str!("../../detect/claude.toml"),
    install: "install Claude Code (https://docs.claude.com/en/docs/claude-code)",
    models: "an alias (haiku, sonnet, opus, fable) or a full claude-* id",
    expected: true,
    update_args: Some(&["update"]),
};

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

const HOOKS: &[(&str, Option<&str>)] = &[
    ("SessionStart", None),
    ("UserPromptSubmit", None),
    ("PreToolUse", None),
    ("PostToolUse", None),
    ("PostToolUseFailure", None),
    ("PermissionRequest", None),
    ("Notification", Some("permission_prompt")),
    ("Notification", Some("elicitation_dialog")),
    ("Notification", Some("elicitation_url_dialog")),
    ("Notification", Some("agent_needs_input")),
    ("Notification", Some("idle_prompt")),
    ("Stop", None),
    ("StopFailure", None),
    ("SessionEnd", None),
];

pub const HOOK_TIMEOUT_SECS: u64 = 10;

pub const HTTP_HOOKS_SINCE: (u32, u32, u32) = (2, 1, 322);

pub const SEND_NOW_SINCE: (u32, u32, u32) = (2, 1, 281);

pub const AUTOCOMPACT_SINCE: (u32, u32, u32) = (2, 1, 330);

pub const SAFE_AUTH_STATUS_SINCE: (u32, u32, u32) = (2, 1, 317);

pub const AUTOCOMPACT_WINDOW: &str = "400k";

const CAPTURE_TIMEOUT_SECS: u64 = 3;

pub const NO_SKILLS_FLAG: &str = "--disable-slash-commands";

pub const NO_AUTO_MEMORY_ENV: &str = "CLAUDE_CODE_DISABLE_AUTO_MEMORY";

#[derive(Debug, Clone, Copy, Default)]
pub struct Wiring<'a> {
    pub report: Option<&'a [String]>,
    pub hub_url: Option<&'a str>,
    pub http_hooks: bool,
    pub status_line: Option<&'a serde_json::Value>,
    pub autocompact: Option<&'a str>,
    pub artifacts: Option<&'a Path>,
    pub lead_instructions: Option<&'a str>,
    pub read_only: Option<&'a Path>,
}

pub(super) fn takes_model(model: &str) -> bool {
    let bare = model.split('[').next().unwrap_or(model);
    let theirs = ["gpt", "gemini", "codex"]
        .iter()
        .any(|family| bare.starts_with(family))
        || codex::is_o_series(bare);
    !theirs && !gemini::has_effort(bare)
}

fn hook(wiring: &Wiring<'_>, event: &str, detail: Option<&str>) -> Option<serde_json::Value> {
    let judged = wiring.read_only.filter(|_| event == "PreToolUse");
    if let Some(url) = wiring
        .hub_url
        .filter(|_| wiring.http_hooks && event != "SessionStart" && judged.is_none())
    {
        return Some(serde_json::json!({
            "type": "http",
            "url": format!("{url}{HOOK_PATH}"),
            "timeout": HOOK_TIMEOUT_SECS,
            "headers": {
                SESSION_HEADER: format!("${}", crate::report::SESSION_ENV),
                SECRET_HEADER: format!("${}", crate::report::SECRET_ENV),
            },
            "allowedEnvVars": [crate::report::SESSION_ENV, crate::report::SECRET_ENV],
        }));
    }
    let report = wiring.report.filter(|r| !r.is_empty())?;
    let mut args: Vec<String> = report[1..].to_vec();
    args.extend(["report", "--source", "claude", "--event", event].map(str::to_owned));
    if let Some(detail) = detail {
        args.extend(["--detail".to_owned(), detail.to_owned()]);
    }
    args.push("--stdin".to_owned());
    if let Some(cwd) = judged {
        args.extend(["--read-only".to_owned(), cwd.to_string_lossy().into_owned()]);
    }
    Some(serde_json::json!({
        "type": "command",
        "command": report[0],
        "args": args,
        "timeout": HOOK_TIMEOUT_SECS,
    }))
}

fn status_line_setting(wiring: &Wiring<'_>) -> Option<serde_json::Value> {
    let report = wiring.report.filter(|r| !r.is_empty())?;
    let mut words: Vec<String> = report.iter().map(|w| sh_quote(w)).collect();
    words.extend(
        [
            "report",
            "--source",
            "claude",
            "--event",
            crate::telemetry::claude::STATUS_LINE_EVENT,
            "--stdin",
        ]
        .map(str::to_owned),
    );
    let theirs = wiring
        .status_line
        .filter(|s| s.get("type").and_then(serde_json::Value::as_str) == Some("command"));
    if let Some(command) = theirs
        .and_then(|s| s.get("command"))
        .and_then(serde_json::Value::as_str)
        .filter(|c| !c.trim().is_empty())
    {
        words.push("--chain".to_owned());
        words.push(sh_quote(command));
    }
    let mut line = match theirs {
        Some(serde_json::Value::Object(theirs)) => theirs.clone(),
        _ => serde_json::Map::new(),
    };
    line.insert("type".to_owned(), "command".into());
    line.insert("command".to_owned(), words.join(" ").into());
    Some(serde_json::Value::Object(line))
}

pub fn hub_settings(wiring: &Wiring<'_>) -> serde_json::Value {
    let mut hooks = serde_json::Map::new();
    let extra = crate::telemetry::claude::EXTRA_HOOKS
        .iter()
        .map(|event| (*event, None));
    for (event, detail) in HOOKS.iter().copied().chain(extra) {
        let Some(handler) = hook(wiring, event, detail) else {
            continue;
        };
        let mut group = serde_json::json!({ "hooks": [handler] });
        if let Some(detail) = detail {
            group["matcher"] = serde_json::Value::String(detail.to_owned());
        }
        hooks
            .entry(event.to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()))
            .as_array_mut()
            .expect("hook groups are arrays")
            .push(group);
    }
    let mut settings = serde_json::json!({ "hooks": hooks });
    if let Some(line) = status_line_setting(wiring) {
        settings["statusLine"] = line;
    }
    if wiring.hub_url.is_some() {
        settings["permissions"] =
            serde_json::json!({ "allow": crate::telemetry::mcp::qualified_tools() });
    }
    if let Some(dir) = wiring.artifacts {
        settings["permissions"]["additionalDirectories"] =
            serde_json::json!([dir.to_string_lossy()]);
    }
    settings
}

pub fn capture_settings(hub_url: &str, token: &str) -> serde_json::Value {
    let handler = serde_json::json!({
        "type": "http",
        "url": format!("{hub_url}{CAPTURE_PATH}"),
        "timeout": CAPTURE_TIMEOUT_SECS,
        "headers": {
            CAPTURE_HEADER: token,
            SESSION_HEADER: format!("${}", crate::report::SESSION_ENV),
            BATCH_HEADER: format!("${BATCH_ENV}"),
            BUDGET_HEADER: format!("${BUDGET_ENV}"),
        },
        "allowedEnvVars": [
            crate::report::SESSION_ENV,
            BATCH_ENV,
            BUDGET_ENV,
        ],
    });
    let mut hooks = serde_json::Map::new();
    let extra = crate::telemetry::claude::EXTRA_HOOKS
        .iter()
        .map(|event| (*event, None));
    for (event, detail) in HOOKS.iter().copied().chain(extra) {
        if event == "SessionStart" {
            continue;
        }
        let mut group = serde_json::json!({ "hooks": [handler.clone()] });
        if let Some(detail) = detail {
            group["matcher"] = serde_json::Value::String(detail.to_owned());
        }
        hooks
            .entry(event.to_string())
            .or_insert_with(|| serde_json::Value::Array(Vec::new()))
            .as_array_mut()
            .expect("hook groups are arrays")
            .push(group);
    }
    serde_json::json!({ "hooks": hooks })
}

pub fn mcp_config(hub_url: &str) -> serde_json::Value {
    serde_json::json!({
        "mcpServers": {
            crate::telemetry::mcp::SERVER_NAME: {
                "type": "http",
                "url": format!("{hub_url}{MCP_PATH}"),
                "headers": {
                    SESSION_HEADER: format!("${{{}}}", crate::report::SESSION_ENV),
                    SECRET_HEADER: format!("${{{}}}", crate::report::SECRET_ENV),
                },
            }
        }
    })
}

pub fn launch_args(session_id: &str, resume: bool, wiring: &Wiring<'_>) -> Vec<String> {
    let flag = if resume { "--resume" } else { "--session-id" };
    let mut args = vec![flag.to_owned(), session_id.to_owned()];
    if let Some(window) = wiring.autocompact {
        args.extend(["--autocompact".to_owned(), window.to_owned()]);
    }
    if wiring.report.is_some_and(|r| !r.is_empty()) {
        args.push("--settings".to_owned());
        args.push(hub_settings(wiring).to_string());
        if let Some(url) = wiring.hub_url {
            args.push("--mcp-config".to_owned());
            args.push(mcp_config(url).to_string());
            let system = with_session_dirs(crate::telemetry::mcp::NUDGE, wiring.artifacts);
            args.push("--append-system-prompt".to_owned());
            args.push(with_lead_instructions(system, wiring.lead_instructions));
        }
    }
    args
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UserSettings {
    pub status_line: Option<serde_json::Value>,
    pub restricts_http_hooks: bool,
}

pub fn user_settings(config_dir: Option<&Path>, cwd: &Path) -> UserSettings {
    let mut found = UserSettings::default();
    let files = [
        Some(PathBuf::from("/etc/claude-code/managed-settings.json")),
        config_dir.map(|dir| dir.join("settings.json")),
        Some(cwd.join(".claude").join("settings.json")),
        Some(cwd.join(".claude").join("settings.local.json")),
    ];
    for file in files.into_iter().flatten() {
        let Some(settings) = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            continue;
        };
        if settings.get("allowedHttpHookUrls").is_some() {
            found.restricts_http_hooks = true;
        }
        if let Some(line) = settings.get("statusLine").filter(|l| l.is_object()) {
            found.status_line = Some(line.clone());
        }
    }
    found
}

pub fn installed_version(program: &Path) -> Option<(u32, u32, u32)> {
    let real = crate::util::canonical(program).ok()?;
    if real.parent().and_then(Path::file_name) == Some(OsStr::new("versions")) {
        return parse_version(real.file_name()?.to_str()?);
    }
    real.ancestors().skip(1).take(3).find_map(|dir| {
        let text = std::fs::read_to_string(dir.join("package.json")).ok()?;
        let package: serde_json::Value = serde_json::from_str(&text).ok()?;
        (package.get("name")?.as_str()? == "@anthropic-ai/claude-code")
            .then(|| parse_version(package.get("version")?.as_str()?))
            .flatten()
    })
}

pub const PERMISSION_MODES: &[&str] = &[
    "manual",
    "acceptEdits",
    "plan",
    "auto",
    "dontAsk",
    "bypassPermissions",
];

pub const BYPASS_MODE: &str = "bypassPermissions";

pub const READ_ONLY_MODE: &str = "read-only";

const READ_ONLY_BASE: &str = "dontAsk";

const EDIT_TOOLS: &str = "Edit,Write,NotebookEdit";

pub fn config_dir(config_dir: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = config_dir.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| Path::new(h).join(".claude"))
}

pub fn project_dir_name(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

pub fn transcript(config_dir: &Path, cwd: &Path, session_id: &str) -> Option<PathBuf> {
    let file = format!("{session_id}.jsonl");
    let projects = config_dir.join("projects");
    let direct = projects.join(project_dir_name(cwd)).join(&file);
    if direct.is_file() {
        return Some(direct);
    }
    std::fs::read_dir(&projects)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(&file))
        .find(|candidate| candidate.is_file())
}

pub fn signal(event: &str, detail: Option<&str>) -> Option<Signal> {
    Some(match event {
        "SessionStart" => Signal::Ready,
        "UserPromptSubmit" | "PreToolUse" | "PostToolUse" | "PostToolUseFailure" => Signal::Working,
        "PermissionRequest" => Signal::Blocked,
        "Notification" => match detail? {
            "permission_prompt"
            | "elicitation_dialog"
            | "elicitation_url_dialog"
            | "agent_needs_input" => Signal::Blocked,
            "idle_prompt" => Signal::AwaitingInput,
            _ => return None,
        },
        "Stop" | "StopFailure" => Signal::Done,
        "SessionEnd" => Signal::Ended,
        _ => return None,
    })
}

pub fn from_subagent(payload: &serde_json::Value) -> bool {
    payload
        .get("agent_id")
        .and_then(|v| v.as_str())
        .is_some_and(|id| !id.is_empty())
}

pub fn detail(event: &str, qualifier: Option<&str>, payload: &serde_json::Value) -> Option<String> {
    let text = |key: &str| {
        payload
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|t| !t.trim().is_empty())
            .map(str::to_owned)
    };
    match event {
        "Notification" => text("message").or_else(|| {
            Some(
                match qualifier? {
                    "permission_prompt" => "Claude needs your permission",
                    "elicitation_dialog" | "elicitation_url_dialog" => {
                        "Claude is asking a question"
                    }
                    "agent_needs_input" => "Claude needs your input",
                    "idle_prompt" => "Claude is waiting for your input",
                    _ => return None,
                }
                .to_owned(),
            )
        }),
        "PermissionRequest" => {
            let tool = text("tool_name")?;
            let question = payload
                .pointer("/tool_input/questions/0/question")
                .and_then(|q| q.as_str())
                .filter(|q| !q.trim().is_empty());
            Some(match question {
                Some(question) => question.to_owned(),
                None => format!("permission to use {tool}"),
            })
        }
        _ => None,
    }
}

pub(super) fn check_launch(launch: &AgentLaunch) -> Result<(), String> {
    one_of(
        launch.effort.as_deref(),
        EFFORTS,
        "effort",
        "claude --effort",
    )?;
    if launch.approval.is_some() || launch.sandbox.is_some() {
        return Err(
            "approval and sandbox are Codex policies; Claude takes a permission mode".into(),
        );
    }
    one_of(
        launch
            .permission_mode
            .as_deref()
            .filter(|mode| *mode != READ_ONLY_MODE),
        PERMISSION_MODES,
        "permission mode",
        "claude --permission-mode",
    )
}

pub(super) fn option_args(launch: &AgentLaunch) -> Vec<String> {
    if launch.permission_mode.as_deref() == Some(READ_ONLY_MODE) {
        return flags(&[
            ("--model", &launch.model),
            ("--effort", &launch.effort),
            ("--permission-mode", &Some(READ_ONLY_BASE.to_owned())),
            ("--disallowedTools", &Some(EDIT_TOOLS.to_owned())),
        ]);
    }
    flags(&[
        ("--model", &launch.model),
        ("--effort", &launch.effort),
        ("--permission-mode", &launch.permission_mode),
    ])
}

pub(super) fn bypasses(launch: &AgentLaunch) -> bool {
    launch.permission_mode.as_deref() == Some(BYPASS_MODE)
}

pub(super) fn read_only_launch() -> AgentLaunch {
    AgentLaunch {
        permission_mode: Some("plan".into()),
        ..AgentLaunch::default()
    }
}

pub(super) fn reviewer_launch() -> AgentLaunch {
    AgentLaunch {
        permission_mode: Some(READ_ONLY_MODE.into()),
        ..AgentLaunch::default()
    }
}

pub(super) fn prompt_args(prompt: &str) -> Vec<String> {
    vec!["--".to_owned(), prompt.to_owned()]
}

pub(super) fn read_report(
    event: &str,
    qualifier: Option<&str>,
    payload: &serde_json::Value,
) -> Reading {
    Reading {
        signal: signal(event, qualifier),
        detail: detail(event, qualifier, payload),
        from_subagent: from_subagent(payload),
    }
}

pub(super) fn is_tool_shell(command: &str) -> bool {
    command.contains("/shell-snapshots/")
}

pub fn named_transcript(payload: &serde_json::Value) -> Option<PathBuf> {
    payload
        .get("transcript_path")
        .and_then(|p| p.as_str())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.extension().is_some_and(|e| e == "jsonl"))
}

pub fn final_message(payload: &serde_json::Value) -> Option<(Option<String>, String)> {
    let text = |key: &str| payload.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let message = text("last_assistant_message").filter(|m| !m.trim().is_empty())?;
    Some((text("prompt_id"), message))
}

pub fn compacted(event: &str, payload: Option<&serde_json::Value>) -> bool {
    event == "SessionStart"
        && payload
            .and_then(|p| p.get("source"))
            .and_then(serde_json::Value::as_str)
            == Some("compact")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report_prefix() -> Vec<String> {
        vec!["/usr/local/bin/fw".into(), "hub".into()]
    }

    fn wired(report: &[String]) -> Wiring<'_> {
        Wiring {
            report: Some(report),
            ..Wiring::default()
        }
    }

    #[test]
    fn the_artifacts_dir_is_allowed_without_a_hub_address() {
        let report = report_prefix();
        let settings = hub_settings(&Wiring {
            artifacts: Some(Path::new("/state/artifacts/s1")),
            ..wired(&report)
        });
        assert_eq!(
            settings["permissions"],
            serde_json::json!({ "additionalDirectories": ["/state/artifacts/s1"] })
        );
    }

    #[test]
    fn claude_settings_register_every_status_hook_without_a_shell() {
        let report = report_prefix();
        let settings = hub_settings(&wired(&report));
        let hooks = settings["hooks"].as_object().unwrap();
        for event in [
            "SessionStart",
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "PermissionRequest",
            "Notification",
            "Stop",
            "StopFailure",
            "SessionEnd",
        ] {
            assert!(hooks.contains_key(event), "{event} missing");
        }
        let stop = &hooks["Stop"][0];
        assert!(stop.get("matcher").is_none());
        assert_eq!(
            stop["hooks"][0],
            serde_json::json!({
                "type": "command",
                "command": "/usr/local/bin/fw",
                "args": ["hub", "report", "--source", "claude", "--event", "Stop", "--stdin"],
                "timeout": HOOK_TIMEOUT_SECS,
            })
        );
        let matchers: Vec<&str> = hooks["Notification"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["matcher"].as_str().unwrap())
            .collect();
        assert_eq!(
            matchers,
            [
                "permission_prompt",
                "elicitation_dialog",
                "elicitation_url_dialog",
                "agent_needs_input",
                "idle_prompt"
            ]
        );
        assert_eq!(
            hooks["Notification"][0]["hooks"][0]["args"],
            serde_json::json!([
                "hub",
                "report",
                "--source",
                "claude",
                "--event",
                "Notification",
                "--detail",
                "permission_prompt",
                "--stdin"
            ])
        );
        for (event, groups) in hooks {
            if crate::telemetry::claude::EXTRA_HOOKS.contains(&event.as_str()) {
                assert!(signal(event, None).is_none(), "{event}");
                continue;
            }
            for group in groups.as_array().unwrap() {
                let detail = group.get("matcher").and_then(|m| m.as_str());
                assert!(signal(event, detail).is_some(), "{event} {detail:?}");
            }
        }
    }

    #[test]
    fn claude_args_compact_at_the_window_only_when_given_one() {
        let id = "8d2c4f8e-2f4b-4d7e-9a51-0c6f3b0a1e22";
        let wiring = Wiring {
            autocompact: Some(AUTOCOMPACT_WINDOW),
            ..Wiring::default()
        };
        assert_eq!(
            launch_args(id, true, &wiring),
            ["--resume", id, "--autocompact", "400k"]
        );
        let none = launch_args(id, false, &Wiring::default());
        assert!(!none.iter().any(|a| a == "--autocompact"), "{none:?}");
    }

    #[test]
    fn lead_instructions_follow_the_nudge_only_when_given() {
        let id = "8d2c4f8e-2f4b-4d7e-9a51-0c6f3b0a1e22";
        let report = report_prefix();
        let system = |lead: Option<&str>| {
            let args = launch_args(
                id,
                false,
                &Wiring {
                    report: Some(&report),
                    hub_url: Some("http://127.0.0.1:7420"),
                    lead_instructions: lead,
                    ..Wiring::default()
                },
            );
            assert_eq!(
                args.iter()
                    .filter(|a| *a == "--append-system-prompt")
                    .count(),
                1
            );
            let at = args
                .iter()
                .position(|a| a == "--append-system-prompt")
                .unwrap();
            args[at + 1].clone()
        };
        let lead = system(Some("  Run the full gate before landing.\n"));
        assert!(lead.starts_with(crate::telemetry::mcp::NUDGE), "{lead}");
        assert!(
            lead.ends_with("\n\nRun the full gate before landing."),
            "{lead}"
        );
        let worker = system(None);
        assert_eq!(worker, crate::telemetry::mcp::NUDGE);
        assert_eq!(system(Some("  \n")), worker);
        assert!(!worker.contains("full gate"));
    }

    #[test]
    fn claude_args_pick_session_id_or_resume() {
        let id = "8d2c4f8e-2f4b-4d7e-9a51-0c6f3b0a1e22";
        let none = Wiring::default();
        assert_eq!(launch_args(id, false, &none), ["--session-id", id]);
        assert_eq!(launch_args(id, true, &wired(&[])), ["--resume", id]);
        let report = report_prefix();
        let args = launch_args(id, false, &wired(&report));
        assert_eq!(args[..3], ["--session-id", id, "--settings"]);
        assert_eq!(args.len(), 4, "no hub address: no progress tool");
        let settings: serde_json::Value = serde_json::from_str(&args[3]).unwrap();
        assert!(settings["hooks"]["Stop"].is_array());
    }

    #[test]
    fn a_reviewer_has_no_edit_tools_never_asks_and_has_each_call_judged() {
        let launch = AgentLaunch {
            model: Some("haiku".into()),
            ..reviewer_launch()
        };
        check_launch(&launch).unwrap();
        assert_eq!(
            option_args(&launch),
            [
                "--model",
                "haiku",
                "--permission-mode",
                "dontAsk",
                "--disallowedTools",
                "Edit,Write,NotebookEdit"
            ]
        );
        let report = ["/bin/fw".to_owned(), "hub".to_owned()];
        let settings = hub_settings(&Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:7420"),
            http_hooks: true,
            read_only: Some(Path::new("/my repo")),
            ..Wiring::default()
        });
        let judge = &settings["hooks"]["PreToolUse"][0]["hooks"][0];
        assert_eq!(judge["type"], "command");
        let args: Vec<&str> = judge["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a.as_str())
            .collect();
        assert!(
            args.ends_with(&["--stdin", "--read-only", "/my repo"]),
            "{args:?}"
        );
        assert_eq!(
            settings["hooks"]["PostToolUse"][0]["hooks"][0]["type"],
            "http"
        );
    }

    #[test]
    fn a_listening_hub_gets_http_hooks_a_status_line_and_the_progress_tool() {
        let report = report_prefix();
        let theirs = serde_json::json!({
            "type": "command", "command": "~/.claude/line.sh 'x'", "padding": 0
        });
        let wiring = Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:7420"),
            http_hooks: true,
            status_line: Some(&theirs),
            autocompact: None,
            artifacts: Some(Path::new("/state/artifacts/s1")),
            lead_instructions: None,
            read_only: None,
        };
        let settings = hub_settings(&wiring);
        assert_eq!(
            settings["permissions"]["additionalDirectories"],
            serde_json::json!(["/state/artifacts/s1"])
        );
        assert!(settings["permissions"]["allow"].is_array());
        let pre = &settings["hooks"]["PreToolUse"][0]["hooks"][0];
        assert_eq!(pre["type"], "http");
        assert_eq!(pre["url"], "http://127.0.0.1:7420/api/telemetry/hook");
        assert_eq!(pre["headers"][SECRET_HEADER], "$FLYWHEEL_HUB_REPORT_SECRET");
        assert_eq!(pre["headers"][SESSION_HEADER], "$FLYWHEEL_HUB_SESSION");
        assert_eq!(
            pre["allowedEnvVars"],
            serde_json::json!(["FLYWHEEL_HUB_SESSION", "FLYWHEEL_HUB_REPORT_SECRET"])
        );
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["type"],
            "command"
        );
        for event in crate::telemetry::claude::EXTRA_HOOKS {
            assert_eq!(
                settings["hooks"][event][0]["hooks"][0]["type"], "http",
                "{event}"
            );
        }
        assert_eq!(
            settings["hooks"]["Notification"].as_array().unwrap().len(),
            5,
            "the matchers stay"
        );
        let line = &settings["statusLine"];
        assert_eq!(line["padding"], 0);
        assert_eq!(sh_quote("a'b"), r"'a'\''b'");
        assert_eq!(
            line["command"],
            format!(
                "'/usr/local/bin/fw' 'hub' report --source claude --event statusline --stdin \
                 --chain {}",
                sh_quote("~/.claude/line.sh 'x'")
            )
        );
        let args = launch_args("id", false, &wiring);
        assert_eq!(args[4], "--mcp-config");
        let mcp: serde_json::Value = serde_json::from_str(&args[5]).unwrap();
        let server = &mcp["mcpServers"]["flywheel"];
        assert_eq!(server["url"], "http://127.0.0.1:7420/api/telemetry/mcp");
        assert_eq!(
            server["headers"][SECRET_HEADER],
            "${FLYWHEEL_HUB_REPORT_SECRET}"
        );
        assert_eq!(args[6], "--append-system-prompt");
        assert_eq!(
            settings["permissions"]["allow"],
            serde_json::json!(crate::telemetry::mcp::qualified_tools()),
            "the hub's tools never prompt"
        );
        for tool in [
            "mcp__flywheel__record_review",
            "mcp__flywheel__record_ruling",
            "mcp__flywheel__message_session",
            "mcp__flywheel__save_state",
            "mcp__flywheel__watch",
        ] {
            assert!(
                settings["permissions"]["allow"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t == tool),
                "{tool} goes to no classifier"
            );
        }
        let commands = hub_settings(&Wiring {
            http_hooks: false,
            ..wiring
        });
        assert_eq!(
            commands["hooks"]["SubagentStart"][0]["hooks"][0]["type"],
            "command"
        );
    }

    #[test]
    fn the_users_settings_are_read_most_specific_last() {
        let dir = tempfile::tempdir().unwrap();
        let (config, cwd) = (dir.path().join("config"), dir.path().join("repo"));
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(cwd.join(".claude")).unwrap();
        assert_eq!(user_settings(Some(&config), &cwd), UserSettings::default());
        std::fs::write(
            config.join("settings.json"),
            r#"{"statusLine": {"type": "command", "command": "user"}}"#,
        )
        .unwrap();
        std::fs::write(
            cwd.join(".claude/settings.local.json"),
            r#"{"statusLine": {"type": "command", "command": "local"}, "allowedHttpHookUrls": []}"#,
        )
        .unwrap();
        let found = user_settings(Some(&config), &cwd);
        assert_eq!(found.status_line.unwrap()["command"], "local");
        assert!(found.restricts_http_hooks);
        assert_eq!(parse_version("2.1.322 (Claude Code)"), Some((2, 1, 322)));
        assert_eq!(parse_version("claude 2.2.0-beta.1"), Some((2, 2, 0)));
        assert_eq!(parse_version("nope"), None);
    }

    #[test]
    fn the_installed_claude_version_is_read_from_its_install_not_its_run() {
        let dir = tempfile::tempdir().unwrap();
        let native = dir.path().join("share/claude/versions/2.1.330");
        std::fs::create_dir_all(native.parent().unwrap()).unwrap();
        std::fs::write(&native, "").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&native, bin.join("claude")).unwrap();
        #[cfg(unix)]
        assert_eq!(installed_version(&bin.join("claude")), Some((2, 1, 330)));
        let npm = dir
            .path()
            .join("lib/node_modules/@anthropic-ai/claude-code");
        std::fs::create_dir_all(&npm).unwrap();
        std::fs::write(npm.join("cli.js"), "").unwrap();
        std::fs::write(
            npm.join("package.json"),
            r#"{"name": "@anthropic-ai/claude-code", "version": "2.1.329"}"#,
        )
        .unwrap();
        assert_eq!(installed_version(&npm.join("cli.js")), Some((2, 1, 329)));
        std::fs::write(
            npm.join("package.json"),
            r#"{"name": "other", "version": "9.9.9"}"#,
        )
        .unwrap();
        assert_eq!(installed_version(&npm.join("cli.js")), None);
        assert_eq!(installed_version(&dir.path().join("missing")), None);
    }

    #[test]
    fn claude_signals_and_details() {
        assert_eq!(signal("SessionStart", None), Some(Signal::Ready));
        assert_eq!(signal("PreToolUse", None), Some(Signal::Working));
        assert_eq!(signal("PermissionRequest", None), Some(Signal::Blocked));
        assert_eq!(
            signal("Notification", Some("idle_prompt")),
            Some(Signal::AwaitingInput)
        );
        assert_eq!(signal("Notification", Some("auth_success")), None);
        assert_eq!(signal("Notification", None), None);
        assert_eq!(signal("Stop", None), Some(Signal::Done));
        assert_eq!(signal("SessionEnd", None), Some(Signal::Ended));
        assert_eq!(signal("FileChanged", None), None);
        let payload = serde_json::json!({ "message": "needs you", "tool_name": "Bash" });
        assert_eq!(
            detail("Notification", Some("permission_prompt"), &payload).as_deref(),
            Some("needs you")
        );
        assert_eq!(
            detail("PermissionRequest", None, &payload).as_deref(),
            Some("permission to use Bash")
        );
        assert_eq!(detail("Stop", None, &payload), None);
        let bare = serde_json::json!({});
        assert_eq!(
            detail("Notification", Some("permission_prompt"), &bare).as_deref(),
            Some("Claude needs your permission")
        );
        assert_eq!(detail("Notification", Some("auth_success"), &bare), None);
        assert_eq!(detail("Notification", None, &bare), None);
        let question = serde_json::json!({
            "tool_name": "AskUserQuestion",
            "tool_input": { "questions": [{ "question": "Which color do you prefer?" }] },
        });
        assert_eq!(
            detail("PermissionRequest", None, &question).as_deref(),
            Some("Which color do you prefer?")
        );
        for matcher in ["elicitation_url_dialog", "agent_needs_input"] {
            assert_eq!(signal("Notification", Some(matcher)), Some(Signal::Blocked));
        }
        let bad = serde_json::json!({ "session_id": "../../etc" });
        assert_eq!(reported_conversation(SessionKind::Claude, &bad), None);
        let named = serde_json::json!({ "session_id": "s-1", "thread-id": "t-1" });
        assert_eq!(
            reported_conversation(SessionKind::Claude, &named).as_deref(),
            Some("s-1")
        );
        assert_eq!(reported_conversation(SessionKind::Shell, &named), None);
    }

    #[test]
    fn claude_transcripts_are_found_by_project_dir_or_scan() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = Path::new("/home/me/code/my.repo_x");
        assert_eq!(project_dir_name(cwd), "-home-me-code-my-repo-x");
        let id = "abc";
        assert_eq!(transcript(dir.path(), cwd, id), None);
        let direct = dir.path().join("projects/-home-me-code-my-repo-x");
        std::fs::create_dir_all(&direct).unwrap();
        std::fs::write(direct.join("abc.jsonl"), "{}").unwrap();
        assert_eq!(
            transcript(dir.path(), cwd, id),
            Some(direct.join("abc.jsonl"))
        );
        let hashed = dir.path().join("projects/-very-long-name-1a2b3c");
        std::fs::create_dir_all(&hashed).unwrap();
        std::fs::write(hashed.join("def.jsonl"), "{}").unwrap();
        assert_eq!(
            transcript(dir.path(), cwd, "def"),
            Some(hashed.join("def.jsonl"))
        );
        assert_eq!(
            config_dir(Some(OsStr::new("/cfg")), Some(OsStr::new("/h"))),
            Some(PathBuf::from("/cfg"))
        );
        assert_eq!(
            config_dir(Some(OsStr::new("")), Some(OsStr::new("/h"))),
            Some(PathBuf::from("/h/.claude"))
        );
        assert_eq!(config_dir(None, None), None);
    }
}
