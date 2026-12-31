use super::*;

pub mod commit_access;
pub mod hooks;

pub const TRAITS: Traits = Traits {
    name: "codex",
    label: "Codex",
    launch_fields: &["model", "effort", "approval", "sandbox"],
    env_markers: &["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"],
    conversation_keys: &["session_id", "thread-id"],
    preassigned_conversation: false,
    takes_account: true,
    hooks_cover_turns: false,
    hooks_ask_permission: true,
    hooks_precede_dialogs: true,
    no_ends_turn: true,
    hides_hub_calls: true,
    cost_from_prices: true,
    defers_tools: false,
    ctrl_j_newline: false,
    types_only_at_prompt: true,
    screen_file: "codex.toml",
    screen_rules: include_str!("../../detect/codex.toml"),
    install: "npm install -g @openai/codex",
    models: "one `fw hub models --agent codex` lists (gpt-*)",
    expected: false,
    update_args: Some(&["update"]),
};

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max", "ultra"];

const ON_FAILURE: &str = "on-failure";

pub const APPROVALS: &[&str] = &["untrusted", ON_FAILURE, "on-request", "never"];

pub const SANDBOXES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];

const COMPACT_LIMIT_KEY: &str = "model_auto_compact_token_limit";

pub const COMPACT_LIMIT: u64 = 400_000;

pub const NO_SKILLS_ARGS: [&str; 2] = ["-c", "skills.include_instructions=false"];

const CLAUDE_ALIASES: &[&str] = &["haiku", "sonnet", "opus", "fable", "opusplan", "best"];

pub(super) fn is_o_series(model: &str) -> bool {
    model
        .strip_prefix('o')
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
}

pub(super) fn takes_model(model: &str) -> bool {
    let bare = model.split('[').next().unwrap_or(model);
    !(CLAUDE_ALIASES.contains(&bare) || bare.starts_with("claude-") || bare.starts_with("gemini-"))
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Wiring<'a> {
    pub report: Option<&'a [String]>,
    pub hub_url: Option<&'a str>,
    pub hooks: Option<&'a hooks::Trust>,
    pub trusted: Option<&'a hooks::TrustedHooks>,
    pub theirs: Option<&'a str>,
    pub artifacts: Option<&'a Path>,
    pub lead: Option<&'a str>,
}

pub fn launch_args(wiring: &Wiring<'_>) -> Vec<String> {
    let none = hooks::TrustedHooks::new();
    let trusted = wiring.trusted.unwrap_or(&none);
    let Some(report) = wiring.report.filter(|r| !r.is_empty()) else {
        return hooks::state_args(None, trusted);
    };
    let mut args = match wiring.hooks {
        Some(trust) => {
            let mut args = vec!["--no-daemon".to_owned()];
            args.extend(trust.args(trusted));
            args
        }
        None => {
            let argv: Vec<String> = report
                .iter()
                .map(String::as_str)
                .chain(["report", "--source", "codex", "--event", "notify"])
                .map(toml_string)
                .collect();
            let mut args = vec!["-c".to_owned(), format!("notify=[{}]", argv.join(","))];
            args.extend(hooks::state_args(None, trusted));
            args
        }
    };
    if let Some(url) = wiring.hub_url {
        let server = crate::telemetry::mcp::SERVER_NAME;
        args.extend([
            "-c".to_owned(),
            format!(
                "mcp_servers.{server}.url={}",
                toml_string(&format!("{url}{MCP_PATH}"))
            ),
            "-c".to_owned(),
            format!(
                "mcp_servers.{server}.env_http_headers={{{} = {}, {} = {}}}",
                toml_string(SESSION_HEADER),
                toml_string(crate::report::SESSION_ENV),
                toml_string(SECRET_HEADER),
                toml_string(crate::report::SECRET_ENV),
            ),
            "-c".to_owned(),
            format!("mcp_servers.{server}.default_tools_approval_mode=\"approve\""),
        ]);
        let nudge = with_session_dirs(&crate::telemetry::mcp::codex_nudge(), wiring.artifacts);
        let text = match wiring.theirs.map(str::trim).filter(|t| !t.is_empty()) {
            Some(theirs) => format!("{theirs}\n\n{nudge}"),
            None => nudge,
        };
        let text = with_lead_instructions(text, wiring.lead);
        args.extend([
            "-c".to_owned(),
            format!("developer_instructions={}", toml_string(&text)),
        ]);
    }
    args
}

pub fn user_instructions(codex_home: Option<&Path>) -> Option<String> {
    let text = std::fs::read_to_string(codex_home?.join("config.toml")).ok()?;
    let doc: toml::Table = text.parse().ok()?;
    doc.get("developer_instructions")?
        .as_str()
        .map(str::to_owned)
}

pub fn user_compact_limit(codex_home: Option<&Path>) -> Option<u64> {
    let text = std::fs::read_to_string(codex_home?.join("config.toml")).ok()?;
    let doc: toml::Table = text.parse().ok()?;
    let profile = doc
        .get("profile")
        .and_then(toml::Value::as_str)
        .and_then(|name| doc.get("profiles")?.get(name)?.get(COMPACT_LIMIT_KEY));
    profile
        .or_else(|| doc.get(COMPACT_LIMIT_KEY))?
        .as_integer()
        .and_then(|limit| u64::try_from(limit).ok())
}

pub fn compacts_at(window: u64, limit: u64) -> u64 {
    limit.min(window.saturating_mul(18) / 19)
}

pub fn compact_args(codex_home: Option<&Path>) -> Vec<String> {
    if user_compact_limit(codex_home).is_some() {
        return Vec::new();
    }
    vec![
        "-c".to_owned(),
        format!("{COMPACT_LIMIT_KEY}={COMPACT_LIMIT}"),
    ]
}

pub fn writable_root_args(codex_home: Option<&Path>, dir: &Path) -> Vec<String> {
    let mut roots: Vec<String> = codex_home
        .and_then(|home| std::fs::read_to_string(home.join("config.toml")).ok())
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|doc| {
            doc.get("sandbox_workspace_write")?
                .get("writable_roots")?
                .as_array()
                .map(|roots| {
                    roots
                        .iter()
                        .filter_map(|r| r.as_str().map(str::to_owned))
                        .collect()
                })
        })
        .unwrap_or_default();
    let dir = dir.to_string_lossy().into_owned();
    if !roots.contains(&dir) {
        roots.push(dir);
    }
    let list: Vec<String> = roots.iter().map(|r| toml_string(r)).collect();
    vec![
        "-c".to_owned(),
        format!(
            "sandbox_workspace_write.writable_roots=[{}]",
            list.join(",")
        ),
    ]
}

pub fn trusts(codex_home: &Path, folder: &Path) -> bool {
    let Some(doc) = std::fs::read_to_string(codex_home.join("config.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
    else {
        return false;
    };
    let trusted = |dir: &Path| {
        dir.to_str()
            .and_then(|dir| doc.get("projects")?.get(dir)?.get("trust_level")?.as_str())
            == Some("trusted")
    };
    let main = crate::git::common_dir(folder).ok();
    folder
        .ancestors()
        .chain(main.as_deref().and_then(Path::parent))
        .any(trusted)
}

pub fn trust_args(dir: &Path) -> Vec<String> {
    vec![
        "-c".to_owned(),
        format!(
            "projects={{{}={{trust_level=\"trusted\"}}}}",
            toml_string(&dir.to_string_lossy())
        ),
    ]
}

pub fn resume_args(thread_id: &str) -> Vec<String> {
    vec!["resume".to_owned(), thread_id.to_owned()]
}

pub fn home_dir(codex_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(dir) = codex_home.filter(|d| !d.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    home.filter(|h| !h.is_empty())
        .map(|h| Path::new(h).join(".codex"))
}

pub const MAX_ROLLOUT_DAYS: usize = 400;

pub fn rollout(codex_home: &Path, thread_id: &str) -> Option<PathBuf> {
    if !is_conversation_id(thread_id) {
        return None;
    }
    let suffix = format!("-{thread_id}.jsonl");
    let newest_first = |dir: &Path| -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort_unstable_by(|a, b| b.cmp(a));
        dirs
    };
    let days = newest_first(&codex_home.join("sessions"))
        .into_iter()
        .flat_map(|year| newest_first(&year))
        .flat_map(|month| newest_first(&month))
        .take(MAX_ROLLOUT_DAYS);
    for day in days {
        let Ok(entries) = std::fs::read_dir(&day) else {
            continue;
        };
        let found = entries.filter_map(Result::ok).find(|e| {
            e.file_type().is_ok_and(|t| t.is_file())
                && e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(&suffix))
        });
        if let Some(found) = found {
            return Some(found.path());
        }
    }
    None
}

pub fn signal(payload: &serde_json::Value) -> Option<Signal> {
    match payload.get("type").and_then(|t| t.as_str())? {
        "agent-turn-complete" => Some(Signal::Done),
        _ => None,
    }
}

pub(super) fn check_launch(launch: &AgentLaunch) -> Result<(), String> {
    if launch.permission_mode.is_some() {
        return Err(
            "a permission mode is Claude's; Codex takes an approval policy and a sandbox".into(),
        );
    }
    one_of(
        launch.effort.as_deref(),
        EFFORTS,
        "effort",
        "codex -c model_reasoning_effort",
    )?;
    one_of(
        launch.approval.as_deref(),
        APPROVALS,
        "approval policy",
        "codex -a",
    )?;
    one_of(launch.sandbox.as_deref(), SANDBOXES, "sandbox", "codex -s")
}

pub(super) fn option_args(launch: &AgentLaunch) -> Vec<String> {
    let mut args = flags(&[("-m", &launch.model)]);
    if let Some(effort) = &launch.effort {
        args.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort={}", toml_string(effort)),
        ]);
    }
    if launch.approval.as_deref() == Some(ON_FAILURE) {
        args.extend([
            "-c".to_owned(),
            format!("approval_policy={}", toml_string(ON_FAILURE)),
        ]);
    } else {
        args.extend(flags(&[("-a", &launch.approval)]));
    }
    args.extend(flags(&[("-s", &launch.sandbox)]));
    args
}

pub(super) fn bypasses(launch: &AgentLaunch) -> bool {
    launch.approval.as_deref() == Some("never")
        && launch.sandbox.as_deref() == Some("danger-full-access")
}

pub(super) fn read_only_launch() -> AgentLaunch {
    AgentLaunch {
        approval: Some("never".into()),
        sandbox: Some("read-only".into()),
        ..AgentLaunch::default()
    }
}

pub(super) fn prompt_args(prompt: &str) -> Vec<String> {
    vec!["--".to_owned(), prompt.to_owned()]
}

pub(super) fn read_report(event: &str, payload: &serde_json::Value) -> Reading {
    let from_subagent = crate::telemetry::codex::from_subagent(payload);
    Reading {
        signal: if event == "notify" {
            signal(payload)
        } else {
            hook_signal(event, from_subagent)
        },
        detail: None,
        from_subagent,
    }
}

fn hook_signal(event: &str, from_subagent: bool) -> Option<Signal> {
    Some(match event {
        "PreToolUse" | "PostToolUse" => Signal::Working,
        _ if from_subagent => return None,
        "UserPromptSubmit" => Signal::Working,
        "Stop" => Signal::Done,
        "Interrupt" => Signal::Ready,
        "SessionEnd" => Signal::Ended,
        _ => return None,
    })
}

pub fn named_rollout(payload: &serde_json::Value) -> Option<PathBuf> {
    let path = claude::named_transcript(payload)?;
    let conversation = reported_conversation(SessionKind::Codex, payload)?;
    is_rollout_of(&path, &conversation).then_some(path)
}

pub fn subagent_rollout(payload: &serde_json::Value) -> Option<PathBuf> {
    let agent = payload.get("agent_id")?.as_str()?;
    let path = claude::named_transcript(payload)?;
    is_rollout_of(&path, agent).then_some(path)
}

pub fn is_rollout_of(path: &Path, conversation: &str) -> bool {
    path.file_name().and_then(OsStr::to_str).is_some_and(|n| {
        n.starts_with("rollout-") && n.ends_with(&format!("-{conversation}.jsonl"))
    })
}

pub fn final_message(event: &str, payload: &serde_json::Value) -> Option<(Option<String>, String)> {
    let text = |key: &str| payload.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let (message, turn) = match event {
        "notify" => ("last-assistant-message", "turn-id"),
        "Stop" if !crate::telemetry::codex::from_subagent(payload) => {
            ("last_assistant_message", "turn_id")
        }
        _ => return None,
    };
    let message = text(message).filter(|m| !m.trim().is_empty())?;
    Some((text(turn), message))
}

pub(super) fn is_tool_shell(command: &str) -> bool {
    claude::is_tool_shell(command)
        || command
            .split_whitespace()
            .nth(1)
            .is_some_and(|a| a == "-lc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finished_turn_is_done_and_names_its_thread() {
        let done = serde_json::json!({ "type": "agent-turn-complete", "thread-id": "t-1" });
        assert_eq!(signal(&done), Some(Signal::Done));
        assert_eq!(signal(&serde_json::json!({ "type": "other" })), None);
        assert_eq!(
            reported_conversation(SessionKind::Codex, &done).as_deref(),
            Some("t-1")
        );
        assert_eq!(read_report("notify", &done).signal, Some(Signal::Done));
        assert_eq!(read_report("other", &done), Reading::default());
    }

    #[test]
    fn the_hub_sets_the_compaction_point_unless_the_operator_did() {
        let home = tempfile::tempdir().unwrap();
        let ours = ["-c", "model_auto_compact_token_limit=400000"];
        assert_eq!(compact_args(None), ours);
        assert_eq!(compact_args(Some(home.path())), ours);
        let config = |text: &str| std::fs::write(home.path().join("config.toml"), text).unwrap();
        config("model = \"gpt-6-luna\"\n[profiles.x]\nmodel_auto_compact_token_limit = 9\n");
        assert_eq!(compact_args(Some(home.path())), ours);
        config("model_auto_compact_token_limit = 200000\n");
        assert!(compact_args(Some(home.path())).is_empty());
        assert_eq!(user_compact_limit(Some(home.path())), Some(200_000));
        config("profile = \"x\"\n[profiles.x]\nmodel_auto_compact_token_limit = 9\n");
        assert_eq!(user_compact_limit(Some(home.path())), Some(9));
    }

    #[test]
    fn codex_compacts_at_ninety_percent_of_the_raw_window_or_a_lower_limit() {
        let reported = |raw: u64| raw * 95 / 100;
        assert_eq!(compacts_at(reported(272_000), COMPACT_LIMIT), 244_800);
        assert_eq!(compacts_at(reported(272_000), 200_000), 200_000);
        assert_eq!(compacts_at(reported(500_000), COMPACT_LIMIT), 400_000);
        assert_eq!(compacts_at(reported(500_000), 1_000_000), 450_000);
    }

    #[test]
    fn a_trusted_launch_takes_hooks_and_approves_only_the_hubs_own_server() {
        let report = ["/opt/fw".to_owned(), "hub".to_owned()];
        let trust: hooks::Trust = serde_json::from_value(serde_json::json!({
            "version": "0.179.0",
            "hooks": hooks::args(&report),
            "hashes": {"/<session-flags>/config.toml:stop:0:0": "sha256:ab"},
        }))
        .unwrap();
        let wiring = Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:1"),
            hooks: Some(&trust),
            artifacts: Some(Path::new("/state/artifacts/s1")),
            ..Wiring::default()
        };
        let hooked = launch_args(&wiring);
        assert_eq!(hooked[0], "--no-daemon");
        assert!(!hooked.iter().any(|a| a.starts_with("notify=")));
        assert!(
            !hooked
                .iter()
                .any(|a| a.contains("dangerously") || a.contains("approval_policy"))
        );
        let approved: Vec<&String> = hooked
            .iter()
            .filter(|a| a.contains("default_tools_approval_mode"))
            .collect();
        assert_eq!(
            approved,
            ["mcp_servers.flywheel.default_tools_approval_mode=\"approve\""]
        );
        let told = hooked
            .iter()
            .find(|a| a.starts_with("developer_instructions="))
            .unwrap();
        assert!(told.contains("/state/artifacts/s1/scratch"), "{told}");

        let theirs = hooks::TrustedHooks::from([(
            "/state/codex-accounts/work/hooks.json:stop:0:0".to_owned(),
            ("sha256:cc".to_owned(), Some(false)),
        )]);
        let state_of = |args: &[String]| {
            let states: Vec<&String> = args
                .iter()
                .filter(|a| a.starts_with("hooks.state"))
                .collect();
            assert_eq!(
                states.len(),
                1,
                "a second one replaces the first: {states:?}"
            );
            let doc: toml::Table = states[0].parse().unwrap();
            doc["hooks"]["state"].as_table().unwrap().clone()
        };
        let on_a_login = Wiring {
            trusted: Some(&theirs),
            ..wiring
        };
        let both = state_of(&launch_args(&on_a_login));
        let hash = |key: &str| both[key]["trusted_hash"].as_str().unwrap().to_owned();
        assert_eq!(both.len(), 2);
        assert_eq!(hash("/<session-flags>/config.toml:stop:0:0"), "sha256:ab");
        let kept = "/state/codex-accounts/work/hooks.json:stop:0:0";
        assert_eq!(hash(kept), "sha256:cc");
        assert_eq!(both[kept]["enabled"].as_bool(), Some(false));
        for unhooked in [
            Wiring {
                hooks: None,
                ..on_a_login
            },
            Wiring {
                report: None,
                ..on_a_login
            },
        ] {
            let only = state_of(&launch_args(&unhooked));
            assert_eq!(only.len(), 1);
            assert!(only.contains_key(kept));
        }

        let plain = launch_args(&Wiring {
            hooks: None,
            ..wiring
        });
        assert!(plain[1].starts_with("notify=["));
        assert!(!plain.iter().any(|a| a == "--no-daemon"));
    }

    #[test]
    fn a_loops_worktree_takes_the_trust_its_repo_has_and_no_more() {
        let home = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let dir = folder.path().canonicalize().unwrap();
        assert!(!trusts(home.path(), &dir));
        let config = |level: &str| {
            std::fs::write(
                home.path().join("config.toml"),
                format!(
                    "[projects.\"{}\"]\ntrust_level = \"{level}\"\n",
                    dir.display()
                ),
            )
            .unwrap();
        };
        config("untrusted");
        assert!(!trusts(home.path(), &dir));
        config("trusted");
        assert!(trusts(home.path(), &dir));
        let args = trust_args(Path::new("/w/a \"b\""));
        let doc: toml::Table = args[1].parse().unwrap();
        assert_eq!(
            doc["projects"]["/w/a \"b\""]["trust_level"].as_str(),
            Some("trusted")
        );
    }

    #[test]
    fn codex_writable_roots_keep_the_users_and_add_the_artifacts_dir() {
        let dir = Path::new("/state/artifacts/s1");
        assert_eq!(
            writable_root_args(None, dir),
            [
                "-c",
                "sandbox_workspace_write.writable_roots=[\"/state/artifacts/s1\"]"
            ]
        );
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "[sandbox_workspace_write]\nwritable_roots = [\"/data\", \"/state/artifacts/s1\"]\n",
        )
        .unwrap();
        assert_eq!(
            writable_root_args(Some(home.path()), dir)[1],
            "sandbox_workspace_write.writable_roots=[\"/data\",\"/state/artifacts/s1\"]"
        );
    }

    #[test]
    fn a_codex_lead_gets_its_instructions_after_the_hub_sentence() {
        let report = ["fw".to_owned(), "hub".to_owned()];
        let developer = |lead: Option<&str>| {
            launch_args(&Wiring {
                report: Some(&report),
                hub_url: Some("http://127.0.0.1:7420"),
                lead,
                ..Wiring::default()
            })
            .chunks(2)
            .filter_map(|pair| pair[1].parse::<toml::Table>().ok())
            .find_map(|doc| {
                doc.get("developer_instructions")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
            })
            .unwrap()
        };
        let nudge = crate::telemetry::mcp::codex_nudge();
        assert_eq!(developer(None), nudge);
        assert_eq!(developer(Some("")), nudge);
        assert_eq!(
            developer(Some("Land through the queue.")),
            format!("{nudge}\n\nLand through the queue.")
        );
    }

    #[test]
    fn codex_notify_is_a_toml_array_of_the_report_command() {
        assert!(
            launch_args(&Wiring {
                hub_url: Some("http://h"),
                ..Wiring::default()
            })
            .is_empty()
        );
        let args = launch_args(&Wiring {
            report: Some(&["/opt/my \"fw\"\\bin".to_owned(), "hub".to_owned()]),
            ..Wiring::default()
        });
        assert_eq!(
            args,
            [
                "-c",
                r#"notify=["/opt/my \"fw\"\\bin","hub","report","--source","codex","--event","notify"]"#
            ]
        );
        assert_eq!(toml_string("a\nb\u{1}"), "\"a\\nb\\u0001\"");
    }

    #[test]
    fn a_codex_session_gets_the_hubs_tools_and_the_sentence_after_its_own() {
        let report = ["fw".to_owned(), "hub".to_owned()];
        let args = launch_args(&Wiring {
            report: Some(&report),
            hub_url: Some("http://127.0.0.1:7420"),
            theirs: Some("Always answer in French.\n"),
            artifacts: Some(Path::new("/state/artifacts/s1")),
            ..Wiring::default()
        });
        fn merge(into: &mut toml::Table, from: toml::Table) {
            for (k, v) in from {
                match (into.get_mut(&k), v) {
                    (Some(toml::Value::Table(have)), toml::Value::Table(more)) => merge(have, more),
                    (_, v) => {
                        into.insert(k, v);
                    }
                }
            }
        }
        let mut merged = toml::Table::new();
        for pair in args.chunks(2) {
            assert_eq!(pair[0], "-c");
            let doc: toml::Table = pair[1]
                .parse()
                .unwrap_or_else(|e| panic!("{}: {e}", pair[1]));
            merge(&mut merged, doc);
        }
        let server = &merged["mcp_servers"]["flywheel"];
        assert_eq!(
            server["url"].as_str(),
            Some("http://127.0.0.1:7420/api/telemetry/mcp")
        );
        assert_eq!(
            server["env_http_headers"][SECRET_HEADER].as_str(),
            Some(crate::report::SECRET_ENV)
        );
        assert_eq!(
            server["env_http_headers"][SESSION_HEADER].as_str(),
            Some(crate::report::SESSION_ENV)
        );
        assert_eq!(
            server["default_tools_approval_mode"].as_str(),
            Some("approve")
        );
        let said = merged["developer_instructions"].as_str().unwrap();
        assert!(
            said.contains("Your artifacts dir is /state/artifacts/s1; your scratch dir is"),
            "{said}"
        );
        assert!(
            said.starts_with("Always answer in French.\n\nYour flywheel MCP server"),
            "{said}"
        );
        assert!(said.contains("call the report_progress tool"), "{said}");
        assert!(!said.contains("mcp__flywheel__"), "{said}");
        assert!(!args.iter().any(|a| a.contains("secret-value")));

        let home = tempfile::tempdir().unwrap();
        assert_eq!(user_instructions(Some(home.path())), None);
        std::fs::write(
            home.path().join("config.toml"),
            "model = \"x\"\ndeveloper_instructions = \"Be terse.\"\n",
        )
        .unwrap();
        assert_eq!(
            user_instructions(Some(home.path())).as_deref(),
            Some("Be terse.")
        );
    }

    #[test]
    fn codex_rollouts_are_found_by_thread_id() {
        let home = tempfile::tempdir().unwrap();
        let id = "0199a213-81c0-7800-8aa1-bbab2a035a53";
        assert_eq!(rollout(home.path(), id), None);
        let day = home.path().join("sessions/2026/11/02");
        std::fs::create_dir_all(&day).unwrap();
        std::fs::write(day.join("rollout-2026-11-02T10-00-00-other.jsonl"), "").unwrap();
        assert_eq!(rollout(home.path(), id), None);
        let file = day.join(format!("rollout-2026-11-02T10-00-00-{id}.jsonl"));
        std::fs::write(&file, "{}").unwrap();
        assert_eq!(rollout(home.path(), id), Some(file));
        assert_eq!(rollout(home.path(), "../x"), None);
        assert_eq!(
            home_dir(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.codex"))
        );
        assert_eq!(
            home_dir(Some(OsStr::new("/c")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/c"))
        );
        assert_eq!(resume_args(id), ["resume", id]);
    }
}
