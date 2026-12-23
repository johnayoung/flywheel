pub mod question;

use super::*;
use crate::util::Canonical;
use serde_json::{Value, json};

pub const TRAITS: Traits = Traits {
    name: "gemini",
    label: "Gemini",
    launch_fields: &["model", "permission_mode"],
    env_markers: &["ANTIGRAVITY_CONVERSATION_ID"],
    conversation_keys: &["session_id"],
    preassigned_conversation: false,
    takes_account: false,
    hooks_cover_turns: true,
    hooks_ask_permission: true,
    hooks_precede_dialogs: false,
    no_ends_turn: true,
    hides_hub_calls: false,
    cost_from_prices: true,
    defers_tools: false,
    ctrl_j_newline: false,
    types_only_at_prompt: true,
    screen_file: "gemini.toml",
    screen_rules: include_str!("../../detect/gemini.toml"),
    install: "install Google's Antigravity CLI (https://antigravity.google)",
    models: "one `agy models` lists (gemini-4-hydrogen-low, gemini-4-carbon-high, gemini-4-neon-high, ...)",
    expected: false,
    update_args: Some(&["update"]),
};

pub const PROGRAM: &str = "agy";

pub const ASK_MODE: &str = "default";

pub const BYPASS_MODE: &str = "dangerously-skip-permissions";

pub const READ_ONLY_MODE: &str = "read-only";

pub const PERMISSION_MODES: &[&str] = &[
    ASK_MODE,
    "accept-edits",
    "auto",
    "plan",
    READ_ONLY_MODE,
    BYPASS_MODE,
];

pub const NO_AUTO_UPDATE_ENV: &str = "AGY_CLI_DISABLE_AUTO_UPDATE";

pub const COMPACT_ENV: &str = "AGY_CLI_AUTO_COMPACT_OVERRIDE";

pub const COMPACT_LIMIT: &str = "400K";

pub const TESTED_SINCE: (u32, u32, u32) = (1, 6, 2);

pub const TOOLS_SCREEN: &str = "MCP Servers";

const INTERRUPTED: &str = "Interrupted ·";

const INTERRUPTED_ROWS: usize = 4;

const TOOLS_FOOTER: &str = "esc exit";

const TOOLS_FOOTER_ROWS: usize = 4;

const HOOK_TIMEOUT_SECS: u32 = 30;

const FLAT_HOOKS: [&str; 3] = ["SessionStart", "PreInvocation", "Stop"];

const TOOL_HOOKS: [&str; 2] = ["PreToolUse", "PostToolUse"];

const TOOLS_WAIT_SECS: u64 = 30;

#[derive(Debug, Clone, Default)]
pub struct Wiring<'a> {
    pub report: Option<&'a [String]>,
    pub hub_url: Option<&'a str>,
    pub session: &'a str,
    pub secret: &'a str,
    pub lead: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub trust: Option<&'a str>,
    pub theirs: Option<&'a Value>,
}

impl<'a> Wiring<'a> {
    fn read_only(&self) -> Option<&'a Path> {
        self.cwd.filter(|_| self.mode == Some(READ_ONLY_MODE))
    }
}

pub fn home_dir(home: Option<&OsStr>) -> Option<PathBuf> {
    home.filter(|h| !h.is_empty())
        .map(|h| Path::new(h).join(".gemini/antigravity-cli"))
}

pub fn user_settings(home: Option<&Path>) -> Option<Value> {
    let bytes = std::fs::read(home?.join("settings.json")).ok()?;
    serde_json::from_slice::<Value>(&bytes)
        .ok()
        .filter(Value::is_object)
}

pub fn trusts(settings: &Value, folder: &Path) -> bool {
    settings["trustedWorkspaces"]
        .as_array()
        .is_some_and(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .any(|dir| Path::new(dir) == folder)
        })
}

pub fn trusts_checkout(settings: &Value, checkout: &Path) -> bool {
    settings["trustedWorkspaces"]
        .as_array()
        .and_then(|list| list.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
        .is_some_and(|dirs| {
            dirs.into_iter()
                .map(Path::new)
                .filter(|dir| dir.is_absolute())
                .any(|dir| dir.canonical().is_ok_and(|dir| dir == checkout))
        })
}

pub fn transcript(home: &Path, conversation: &str) -> Option<PathBuf> {
    if !is_conversation_id(conversation) {
        return None;
    }
    let path = home
        .join("brain")
        .join(conversation)
        .join(".system_generated/logs/transcript_full.jsonl");
    path.is_file().then_some(path)
}

fn command_line(report: &[String], event: &str) -> String {
    report
        .iter()
        .map(|word| sh_quote(word))
        .chain([
            "report --source gemini --event".to_owned(),
            event.to_owned(),
        ])
        .chain(["--stdin".to_owned()])
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn hooks(report: &[String], read_only: Option<&Path>) -> Value {
    let handler = |event: &str| {
        let mut command = command_line(report, event);
        if let Some(cwd) = read_only.filter(|_| event == "PreToolUse") {
            command = format!("{command} --read-only {}", sh_quote(&cwd.to_string_lossy()));
        }
        json!({
            "type": "command",
            "command": command,
            "timeout": HOOK_TIMEOUT_SECS,
        })
    };
    let mut events = serde_json::Map::new();
    for event in FLAT_HOOKS {
        events.insert(event.to_owned(), json!([handler(event)]));
    }
    for event in TOOL_HOOKS {
        events.insert(
            event.to_owned(),
            json!([{ "matcher": "*", "hooks": [handler(event)] }]),
        );
    }
    json!({ crate::telemetry::mcp::SERVER_NAME: events })
}

pub fn mcp_config(url: &str, session: &str, secret: &str) -> Value {
    json!({
        "mcpServers": {
            crate::telemetry::mcp::SERVER_NAME: {
                "serverUrl": format!("{url}{MCP_PATH}"),
                "headers": { SESSION_HEADER: session, SECRET_HEADER: secret },
            }
        }
    })
}

pub fn rule(lead: Option<&str>) -> String {
    let text = with_lead_instructions(crate::telemetry::mcp::codex_nudge(), lead);
    format!("---\ntrigger: always_on\n---\n{text}\n")
}

pub fn settings(wiring: &Wiring<'_>) -> Value {
    let mut out = serde_json::Map::new();
    out.insert("showFeedbackSurvey".into(), json!(false));
    out.insert("queuedMessages".into(), json!("send-immediately"));
    if matches!(wiring.mode, Some(ASK_MODE | READ_ONLY_MODE)) {
        out.insert("agentMode".into(), json!(""));
    }
    let null = Value::Null;
    let theirs = wiring.theirs.unwrap_or(&null);
    if let Some(dir) = wiring.trust {
        let mut trusted: Vec<Value> = theirs["trustedWorkspaces"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        trusted.push(json!(dir));
        out.insert("trustedWorkspaces".into(), Value::Array(trusted));
    }
    if wiring.hub_url.is_some() {
        let mut permissions = theirs["permissions"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let mut allow = permissions
            .get("allow")
            .filter(|_| wiring.mode != Some(READ_ONLY_MODE))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        allow.push(json!(format!(
            "mcp({}/*)",
            crate::telemetry::mcp::SERVER_NAME
        )));
        permissions.insert("allow".into(), Value::Array(allow));
        out.insert("permissions".into(), Value::Object(permissions));
    }
    if let Some(report) = wiring.report.filter(|r| !r.is_empty()) {
        let mut command = command_line(report, crate::telemetry::claude::STATUS_LINE_EVENT);
        let line = &theirs["statusLine"];
        if line["enabled"].as_bool() != Some(false)
            && let Some(chained) = line["command"].as_str().filter(|c| !c.trim().is_empty())
        {
            command = format!("{command} --chain {}", sh_quote(chained));
        }
        out.insert(
            "statusLine".into(),
            json!({ "type": "command", "command": command, "enabled": true }),
        );
    }
    Value::Object(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeDir {
    root: PathBuf,
}

impl RuntimeDir {
    pub fn new(state_dir: &Path, session: &str) -> Self {
        Self {
            root: state_dir.join("gemini").join(session),
        }
    }

    pub fn of_conversation(state_dir: &Path, conversation: &str) -> Option<Self> {
        std::fs::read_dir(state_dir.join("gemini"))
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| Self { root: entry.path() })
            .find(|dir| dir.conversations().iter().any(|c| c == conversation))
    }

    pub fn unused(state_dir: &Path, session: &str, used: &dyn Fn(&str) -> bool) -> Vec<Self> {
        let mut dirs: Vec<Self> = std::fs::read_dir(state_dir.join("gemini"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| Self { root: entry.path() })
            .filter(|dir| {
                let name = dir.root.file_name().and_then(OsStr::to_str);
                let known = dir.conversations();
                (name == Some(session) || !known.is_empty())
                    && !name.is_some_and(|name| name != session && used(name))
                    && !known.iter().any(|conversation| used(conversation))
            })
            .collect();
        dirs.sort_by(|a, b| a.root.cmp(&b.root));
        dirs
    }

    pub fn added(&self) -> PathBuf {
        self.root.join("hub")
    }

    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }

    fn conversations(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("conversations"))
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    pub fn note_conversation(&self, conversation: &str) -> std::io::Result<()> {
        let mut known = self.conversations();
        if known.iter().any(|c| c == conversation) {
            return Ok(());
        }
        known.push(conversation.to_owned());
        crate::auth::write_private(
            &self.root.join("conversations"),
            format!("{}\n", known.join("\n")).as_bytes(),
        )
    }

    pub fn remove(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(&self.root) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    pub fn write(&self, wiring: &Wiring<'_>) -> std::io::Result<()> {
        let agents = self.added().join(".agents");
        let rules = agents.join("rules");
        std::fs::create_dir_all(&rules)?;
        for dir in [&self.root, &self.added(), &agents, &rules] {
            private_dir(dir)?;
        }
        let put = |path: PathBuf, value: Option<String>| match value {
            Some(text) => crate::auth::write_private(&path, text.as_bytes()),
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        };
        let report = wiring.report.filter(|r| !r.is_empty());
        put(
            agents.join("hooks.json"),
            report.map(|r| hooks(r, wiring.read_only()).to_string()),
        )?;
        put(
            agents.join("mcp_config.json"),
            wiring
                .hub_url
                .map(|url| mcp_config(url, wiring.session, wiring.secret).to_string()),
        )?;
        put(
            rules.join("flywheel.md"),
            wiring.hub_url.map(|_| rule(wiring.lead)),
        )?;
        put(self.settings(), Some(settings(wiring).to_string()))
    }
}

#[cfg(unix)]
fn private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn private_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

pub fn launch_args(
    dir: &RuntimeDir,
    artifacts: Option<&Path>,
    resume: Option<&str>,
) -> Vec<String> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut args = vec![
        "--no-server".to_owned(),
        "--add-dir".to_owned(),
        text(&dir.added()),
    ];
    if let Some(artifacts) = artifacts {
        args.extend(["--add-dir".to_owned(), text(artifacts)]);
    }
    args.extend(["--settings".to_owned(), text(&dir.settings())]);
    if let Some(conversation) = resume {
        args.extend(["--conversation".to_owned(), conversation.to_owned()]);
    }
    args
}

pub fn interrupted(rows: &[String]) -> bool {
    let rule = |row: &&String| {
        let row = row.trim();
        row.chars().count() >= 10 && row.chars().all(|c| c == '─')
    };
    let above: Vec<&String> = rows
        .iter()
        .rev()
        .skip_while(|row| !rule(row))
        .skip(1)
        .skip_while(|row| !rule(row))
        .skip(1)
        .take_while(|row| !rule(row))
        .filter(|row| !row.trim().is_empty())
        .take(INTERRUPTED_ROWS)
        .collect();
    above.iter().any(|row| {
        let row = row.trim_start().trim_start_matches('⎿').trim_start();
        row.starts_with(INTERRUPTED)
    })
}

pub fn tools_wait() -> std::time::Duration {
    std::time::Duration::from_secs(TOOLS_WAIT_SECS)
}

pub fn tools_connected(rows: &[String]) -> bool {
    let server = crate::telemetry::mcp::SERVER_NAME;
    rows.iter().any(|row| {
        row.split_whitespace()
            .skip_while(|word| *word != "✓")
            .nth(1)
            == Some(server)
    })
}

pub fn tools_screen(rows: &[String]) -> bool {
    let mut foot: Vec<&str> = rows
        .iter()
        .rev()
        .map(|row| row.trim())
        .filter(|row| !row.is_empty())
        .take(TOOLS_FOOTER_ROWS)
        .collect();
    foot.reverse();
    foot.join(" ").to_lowercase().contains(TOOLS_FOOTER)
        && rows.iter().any(|row| row.trim() == TOOLS_SCREEN)
}

pub(super) fn check_launch(launch: &AgentLaunch) -> Result<(), String> {
    if launch.effort.is_some() {
        return Err(
            "Gemini's effort is the end of its model's name (gemini-4-hydrogen-high): pick that model"
                .into(),
        );
    }
    if launch.approval.is_some() || launch.sandbox.is_some() {
        return Err(
            "an approval policy and a sandbox are Codex's; Gemini takes a permission mode".into(),
        );
    }
    one_of(
        launch.permission_mode.as_deref(),
        PERMISSION_MODES,
        "permission mode",
        "agy --mode",
    )
}

pub(super) fn option_args(launch: &AgentLaunch) -> Vec<String> {
    let mut args = flags(&[("--model", &launch.model)]);
    match launch.permission_mode.as_deref() {
        None | Some(ASK_MODE | READ_ONLY_MODE) => {}
        Some(BYPASS_MODE) => args.push(format!("--{BYPASS_MODE}")),
        Some(mode) => args.extend(["--mode".to_owned(), mode.to_owned()]),
    }
    args
}

pub(super) fn bypasses(launch: &AgentLaunch) -> bool {
    launch.permission_mode.as_deref() == Some(BYPASS_MODE)
}

pub(super) fn read_only_launch() -> AgentLaunch {
    AgentLaunch {
        permission_mode: Some(READ_ONLY_MODE.into()),
        ..AgentLaunch::default()
    }
}

pub(super) fn takes_model(model: &str) -> bool {
    model.starts_with("gemini-")
        || model.starts_with("gpt-oss")
        || (model.starts_with("claude-") && has_effort(model))
}

pub(super) fn has_effort(model: &str) -> bool {
    ["-low", "-medium", "-high", "-xhigh"]
        .iter()
        .any(|effort| model.ends_with(effort))
}

pub(super) fn read_report(event: &str, payload: &Value) -> Reading {
    let from_subagent = payload["agent_id"].is_string();
    let signal = match event {
        "SessionStart" if !from_subagent => Some(Signal::Ready),
        "UserPromptSubmit"
        | "PreToolUse"
        | "PostToolUse"
        | "PostToolUseFailure"
        | "PermissionDenied"
        | crate::telemetry::gemini::RESUMED => Some(Signal::Working),
        "PermissionRequest" => Some(Signal::Blocked),
        crate::telemetry::gemini::INTERRUPT => Some(Signal::Ready),
        "Stop" | "StopFailure" => Some(Signal::Done),
        _ => None,
    };
    let detail = (event == "PermissionRequest")
        .then(|| claude::read_report(event, None, payload).detail)
        .flatten();
    Reading {
        signal,
        detail,
        from_subagent,
    }
}

pub(super) fn is_tool_shell(command: &str) -> bool {
    codex::is_tool_shell(command)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> Vec<String> {
        vec!["/opt/my fw".into(), "hub".into()]
    }

    #[test]
    fn hooks_run_the_report_command_in_agys_shape() {
        let hooks = hooks(&report(), None);
        let flywheel = &hooks["flywheel"];
        assert_eq!(
            flywheel["Stop"][0]["command"],
            "'/opt/my fw' 'hub' report --source gemini --event Stop --stdin"
        );
        assert_eq!(flywheel["PreToolUse"][0]["matcher"], "*");
        assert_eq!(
            flywheel["PostToolUse"][0]["hooks"][0]["command"],
            "'/opt/my fw' 'hub' report --source gemini --event PostToolUse --stdin"
        );
    }

    #[test]
    fn a_read_only_session_judges_each_call_and_drops_the_operators_grants() {
        let report = report();
        let made = hooks(&report, Some(Path::new("/my repo")));
        let command = |event: &str| {
            made["flywheel"][event][0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(command("PreToolUse").ends_with("--stdin --read-only '/my repo'"));
        assert!(!command("PostToolUse").contains("--read-only"));
        let theirs = json!({ "permissions": { "allow": ["command(*)"], "deny": ["command(rm)"] } });
        let made = settings(&Wiring {
            hub_url: Some("http://127.0.0.1:7420"),
            mode: Some(READ_ONLY_MODE),
            theirs: Some(&theirs),
            ..Wiring::default()
        });
        assert_eq!(
            made["permissions"],
            json!({ "allow": ["mcp(flywheel/*)"], "deny": ["command(rm)"] })
        );
        assert_eq!(made["agentMode"], "");
        assert!(option_args(&read_only_launch()).is_empty());
    }

    #[test]
    fn settings_add_to_the_operators_and_ask_only_when_told() {
        let report = report();
        let theirs = json!({
            "trustedWorkspaces": ["/repo"],
            "permissions": { "allow": ["command(ls)"], "deny": ["command(rm)"] },
            "statusLine": { "type": "command", "command": "my line", "enabled": true },
        });
        let wiring = Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:7420"),
            theirs: Some(&theirs),
            mode: Some(ASK_MODE),
            trust: Some("/repo.worktrees/a"),
            ..Wiring::default()
        };
        let made = settings(&wiring);
        assert_eq!(
            made["permissions"],
            json!({ "allow": ["command(ls)", "mcp(flywheel/*)"], "deny": ["command(rm)"] })
        );
        assert_eq!(
            made["trustedWorkspaces"],
            json!(["/repo", "/repo.worktrees/a"])
        );
        assert_eq!(made["agentMode"], "");
        assert!(
            made["statusLine"]["command"]
                .as_str()
                .unwrap()
                .ends_with("--event statusline --stdin --chain 'my line'")
        );
        let plain = settings(&Wiring::default());
        assert!(plain.get("agentMode").is_none());
        assert!(plain.get("trustedWorkspaces").is_none());
        assert!(trusts(&theirs, Path::new("/repo")));
        assert!(!trusts(&theirs, Path::new("/repo/sub")));
    }

    #[cfg(unix)]
    #[test]
    fn a_checkout_is_trusted_only_by_its_own_entry_in_a_list_of_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        std::os::unix::fs::symlink(&repo, root.join("link")).unwrap();
        let listed = |list: Value| trusts_checkout(&json!({ "trustedWorkspaces": list }), &repo);
        assert!(listed(json!(["/gone", repo])));
        assert!(listed(json!([root.join("link")])));
        assert!(!listed(json!([root])));
        assert!(!listed(json!([repo, 7])));
        assert!(!listed(json!({ "path": repo })));
        assert!(!listed(json!("repo")));
        assert!(!trusts_checkout(&json!({}), &repo));
    }

    #[cfg(unix)]
    #[test]
    fn the_runtime_dir_is_private_and_found_again_by_its_conversation() {
        use std::os::unix::fs::PermissionsExt;
        let state = tempfile::tempdir().unwrap();
        let report = report();
        let dir = RuntimeDir::new(state.path(), "s1");
        let wiring = |secret: &'static str| Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:7420"),
            session: "s1",
            secret,
            lead: Some("Land through the queue."),
            ..Wiring::default()
        };
        dir.write(&wiring("one")).unwrap();
        dir.write(&wiring("two")).unwrap();
        let mcp = dir.added().join(".agents/mcp_config.json");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&mcp), 0o600);
        assert_eq!(mode(&dir.settings()), 0o600);
        assert_eq!(mode(&dir.added()), 0o700);
        let config: Value = serde_json::from_slice(&std::fs::read(&mcp).unwrap()).unwrap();
        let server = &config["mcpServers"]["flywheel"];
        assert_eq!(server["headers"][SECRET_HEADER], "two");
        assert_eq!(
            server["serverUrl"],
            "http://127.0.0.1:7420/api/telemetry/mcp"
        );
        let rule = std::fs::read_to_string(dir.added().join(".agents/rules/flywheel.md")).unwrap();
        assert!(rule.starts_with("---\ntrigger: always_on\n---\n"), "{rule}");
        assert!(rule.contains("report_progress") && rule.contains("Land through the queue."));

        assert_eq!(RuntimeDir::of_conversation(state.path(), "c1"), None);
        dir.note_conversation("c1").unwrap();
        dir.note_conversation("c2").unwrap();
        for id in ["c1", "c2"] {
            assert_eq!(
                RuntimeDir::of_conversation(state.path(), id),
                Some(dir.clone())
            );
        }
        let args = launch_args(&dir, None, Some("c1"));
        assert_eq!(args[0], "--no-server");
        assert_eq!(args[args.len() - 2..], ["--conversation", "c1"]);
        std::fs::write(state.path().join("gemini/trusted"), "/repo\n").unwrap();
        let unused = |session: &str, used: &[&str]| {
            RuntimeDir::unused(state.path(), session, &|id| used.contains(&id))
        };
        assert!(
            unused("s1", &["s2", "c2"]).is_empty(),
            "s2 resumed s1's conversation and runs from its dir"
        );
        assert!(unused("s2", &["s1"]).is_empty(), "s1 is still there");
        assert_eq!(unused("s2", &["s3"]), std::slice::from_ref(&dir));
        assert_eq!(unused("s1", &[]), std::slice::from_ref(&dir));
        dir.remove().unwrap();
        dir.remove().unwrap();
        assert_eq!(RuntimeDir::of_conversation(state.path(), "c1"), None);
    }

    #[test]
    fn modes_are_agys_own_and_only_the_bypass_bypasses() {
        let launch = |mode: Option<&str>| AgentLaunch {
            model: Some("gemini-4-hydrogen-low".into()),
            permission_mode: mode.map(str::to_owned),
            ..AgentLaunch::default()
        };
        let args = |mode| launch(mode).args(SessionKind::Gemini);
        assert_eq!(args(None), ["--model", "gemini-4-hydrogen-low"]);
        assert_eq!(args(Some(ASK_MODE)), args(None));
        assert_eq!(args(Some("plan"))[2..], ["--mode", "plan"]);
        assert_eq!(
            args(Some(BYPASS_MODE))[2..],
            ["--dangerously-skip-permissions"]
        );
        assert!(launch(Some(BYPASS_MODE)).bypasses_permissions());
        assert!(!launch(Some("auto")).bypasses_permissions());
        assert!(
            launch(Some("acceptEdits"))
                .validated(SessionKind::Gemini)
                .is_err()
        );
        let codex = AgentLaunch {
            sandbox: Some("read-only".into()),
            ..AgentLaunch::default()
        };
        assert!(codex.validated(SessionKind::Gemini).is_err());
    }

    #[test]
    fn an_interrupt_is_the_last_thing_above_the_input_line() {
        let screen = |name: &str| -> Vec<String> {
            let path = format!(
                "{}/detect/fixtures/gemini-{name}.txt",
                env!("CARGO_MANIFEST_DIR")
            );
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        };
        let mut rows = screen("interrupted");
        assert!(interrupted(&rows));
        assert!(!interrupted(&screen("idle")) && !interrupted(&screen("working")));
        let at = rows.iter().position(|r| r.contains("Interrupted")).unwrap();
        let after = [&"─".repeat(60), "> go on", "", "  Done."].map(str::to_owned);
        rows.splice(at + 1..at + 1, after);
        assert!(!interrupted(&rows), "a later turn finished");
    }

    #[test]
    fn the_tools_are_connected_once_the_mcp_screen_ticks_the_server() {
        let rows = |line: &str| vec!["MCP Servers".to_owned(), line.to_owned()];
        assert!(tools_connected(&rows(">  ✓ flywheel  Tools: watch")));
        assert!(!tools_connected(&rows(">  ⣯ flywheel  connecting")));
        assert!(!tools_connected(&rows(">  ✓ other  Tools: flywheel")));
        let screen = |foot: &str| {
            let mut rows = rows("");
            rows.extend(foot.lines().map(str::to_owned));
            rows
        };
        assert!(tools_screen(&screen("Keyboard: enter Actions  esc Exit")));
        assert!(tools_screen(&screen("Keyboard: enter Actions  esc\nExit")));
        assert!(!tools_screen(&screen(">")), "closed, its title scrolled up");
    }
}
