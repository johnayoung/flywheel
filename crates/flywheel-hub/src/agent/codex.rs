use super::*;

pub const TRAITS: Traits = Traits {
    name: "codex",
    label: "Codex",
    launch_fields: &["model", "approval", "sandbox"],
    env_markers: &["CODEX_SANDBOX", "CODEX_SANDBOX_NETWORK_DISABLED"],
    conversation_key: Some("thread-id"),
    preassigned_conversation: false,
    takes_account: false,
    takes_hub_models: false,
    hooks_cover_turns: false,
    hooks_ask_permission: false,
    hides_hub_calls: true,
    ctrl_j_newline: false,
    screen_file: "codex.toml",
    screen_rules: include_str!("../../detect/codex.toml"),
    install: "npm install -g @openai/codex",
    expected: false,
    update_args: None,
};

pub const APPROVALS: &[&str] = &["untrusted", "on-failure", "on-request", "never"];

pub const SANDBOXES: &[&str] = &["read-only", "workspace-write", "danger-full-access"];

pub fn launch_args(
    report: Option<&[String]>,
    hub_url: Option<&str>,
    theirs: Option<&str>,
    lead: Option<&str>,
) -> Vec<String> {
    let Some(report) = report.filter(|r| !r.is_empty()) else {
        return Vec::new();
    };
    let argv: Vec<String> = report
        .iter()
        .map(String::as_str)
        .chain(["report", "--source", "codex", "--event", "notify"])
        .map(toml_string)
        .collect();
    let mut args = vec!["-c".to_owned(), format!("notify=[{}]", argv.join(","))];
    if let Some(url) = hub_url {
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
        ]);
        let nudge = crate::telemetry::mcp::codex_nudge();
        let text = match theirs.map(str::trim).filter(|t| !t.is_empty()) {
            Some(theirs) => format!("{theirs}\n\n{nudge}"),
            None => nudge,
        };
        let text = with_lead_instructions(text, lead);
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
        launch.approval.as_deref(),
        APPROVALS,
        "approval policy",
        "codex -a",
    )?;
    one_of(launch.sandbox.as_deref(), SANDBOXES, "sandbox", "codex -s")
}

pub(super) fn option_args(launch: &AgentLaunch) -> Vec<String> {
    flags(&[
        ("-m", &launch.model),
        ("-a", &launch.approval),
        ("-s", &launch.sandbox),
    ])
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
    Reading {
        signal: (event == "notify").then(|| signal(payload)).flatten(),
        ..Reading::default()
    }
}

pub fn final_message(event: &str, payload: &serde_json::Value) -> Option<(Option<String>, String)> {
    let text = |key: &str| payload.get(key).and_then(|v| v.as_str()).map(str::to_owned);
    let message =
        text("last-assistant-message").filter(|m| event == "notify" && !m.trim().is_empty())?;
    Some((text("turn-id"), message))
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
            launch_args(Some(&report), Some("http://127.0.0.1:7420"), None, lead)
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
        assert!(launch_args(None, Some("http://h"), None, None).is_empty());
        let args = launch_args(
            Some(&["/opt/my \"fw\"\\bin".to_owned(), "hub".to_owned()]),
            None,
            None,
            None,
        );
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
        let args = launch_args(
            Some(&report),
            Some("http://127.0.0.1:7420"),
            Some("Always answer in French.\n"),
            None,
        );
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
        let said = merged["developer_instructions"].as_str().unwrap();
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
