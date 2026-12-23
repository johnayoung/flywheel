use std::io::Write;

const PROG: &str = "fw";

pub const TOPICS: [(&str, &str); 18] = [
    (
        "cli",
        "every verb, the interactive operator console, slash commands, and init.",
    ),
    (
        "configuration",
        "the eight config keys (config.toml, .flywheel.toml, trust) and where every removed setting went.",
    ),
    (
        "task-schema",
        "the Task / Grader / Context shape and validation rules.",
    ),
    (
        "loop",
        "the single-task control plane: the iteration envelope, state detection, harness behavior.",
    ),
    (
        "workflow",
        "how flywheel develops itself: the spec-driven authoring pipeline and the runtime loop.",
    ),
    (
        "strategy",
        "the SubmitStrategy / SandboxHandle landing seam and the shipped strategies.",
    ),
    (
        "sandbox",
        "the sandbox-as-deploy model: the worktree and container backends and their defaults.",
    ),
    (
        "held-out-gate",
        "the execute-time held-out landing gate that defends against reward-hacking.",
    ),
    (
        "autopilot",
        "the autopilot intake daemon: tier model, scoring, CLI, and console activation.",
    ),
    (
        "eval",
        "fw eval: frozen task sets from past work, replayed under agent-setup variants, judged by held-out oracles.",
    ),
    (
        "team-mode",
        "the multi-operator runbook: GitHub App identity, rulesets, and the merge queue as the distributed merge lock.",
    ),
    (
        "hub",
        "the web workspace of server-owned agent terminals: security, quickstart, feature map.",
    ),
    (
        "hub-agents",
        "every feature against Claude Code, Codex and Gemini, and the cause of each gap.",
    ),
    (
        "hub-reference",
        "every fw hub verb and flag, the serve flags, hub.toml, plugin.toml, keys, state-dir files.",
    ),
    (
        "hub-api",
        "the hub's REST routes, terminal and events WebSockets, and plugin payloads.",
    ),
    (
        "hub-security",
        "hub auth, remote access, built-in TLS, machines and peers, share links.",
    ),
    (
        "hub-workflows",
        "hub scripting, agent launcher, suggested commands, worktrees, review, handoff, fan-out.",
    ),
    (
        "hub-internals",
        "hub model, lifecycle and live handoff, status detection, layout, phone, search, recording.",
    ),
];

pub fn source_path(topic: &str) -> String {
    match topic.strip_prefix("hub-") {
        Some(page) => format!("hub/{page}.md"),
        None => format!("{topic}.md"),
    }
}

pub fn topic_names() -> impl Iterator<Item = &'static str> {
    TOPICS.iter().map(|(topic, _)| *topic)
}

pub fn is_topic(topic: &str) -> bool {
    topic_names().any(|name| name == topic)
}

pub fn source_text(topic: &str) -> Option<&'static str> {
    let page = match topic {
        "cli" => include_str!("../doc_pages/cli.md"),
        "configuration" => include_str!("../doc_pages/configuration.md"),
        "task-schema" => include_str!("../doc_pages/task-schema.md"),
        "loop" => include_str!("../doc_pages/loop.md"),
        "workflow" => include_str!("../doc_pages/workflow.md"),
        "strategy" => include_str!("../doc_pages/strategy.md"),
        "sandbox" => include_str!("../doc_pages/sandbox.md"),
        "held-out-gate" => include_str!("../doc_pages/held-out-gate.md"),
        "autopilot" => include_str!("../doc_pages/autopilot.md"),
        "eval" => include_str!("../doc_pages/eval.md"),
        "team-mode" => include_str!("../doc_pages/team-mode.md"),
        "hub" => include_str!("../doc_pages/hub.md"),
        "hub-agents" => include_str!("../doc_pages/hub-agents.md"),
        "hub-reference" => include_str!("../doc_pages/hub-reference.md"),
        "hub-api" => include_str!("../doc_pages/hub-api.md"),
        "hub-security" => include_str!("../doc_pages/hub-security.md"),
        "hub-workflows" => include_str!("../doc_pages/hub-workflows.md"),
        "hub-internals" => include_str!("../doc_pages/hub-internals.md"),
        _ => return None,
    };
    Some(page)
}

pub fn render_topic(topic: &str) -> Option<String> {
    let source = source_text(topic)?;
    Some(if topic == "hub" || topic.starts_with("hub-") {
        flywheel_hub::reference::expand(source)
    } else {
        source.to_owned()
    })
}

pub fn render_listing() -> String {
    let width = TOPICS
        .iter()
        .map(|(topic, _)| topic.len())
        .max()
        .unwrap_or(0)
        + 2;
    let mut lines = vec![
        "Curated operator docs. Read one with: flywheel docs <topic>".to_owned(),
        String::new(),
    ];
    lines.extend(
        TOPICS
            .iter()
            .map(|(topic, description)| format!("{topic:<width$}{description}")),
    );
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn run_with(args: &[String], stdout: &mut dyn Write, stderr: &mut dyn Write) -> i32 {
    let Some(topic) = args.first() else {
        let _ = stdout.write_all(render_listing().as_bytes());
        return 0;
    };
    if topic == "-h" || topic == "--help" {
        let _ = stdout.write_all(render_listing().as_bytes());
        return 0;
    }
    match render_topic(topic) {
        Some(page) => {
            let _ = stdout.write_all(page.as_bytes());
            0
        }
        None => {
            let _ = writeln!(stderr, "{PROG}: unknown docs topic: {topic}");
            let _ = writeln!(stderr, "  see '{PROG} docs' for the topic list");
            2
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let stdout = std::io::stdout();
    let stderr = std::io::stderr();
    let mut out = stdout.lock();
    let mut err = stderr.lock();
    let rc = run_with(args, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    rc
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .expect("crate sits two levels under the repo root")
    }

    #[test]
    fn served_doc_matches_canonical_source_for_every_topic() {
        for topic in topic_names() {
            let canonical = repo_root().join("docs").join(source_path(topic));
            let source = std::fs::read(&canonical)
                .unwrap_or_else(|err| panic!("{}: {err}", canonical.display()));
            let served = source_text(topic).unwrap_or_else(|| panic!("unserved topic {topic}"));
            assert_eq!(
                served.as_bytes(),
                source.as_slice(),
                "served {topic}.md drifted from canonical {}",
                canonical.display()
            );
        }
    }

    #[test]
    fn doc_pages_holds_exactly_the_curated_topics() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("doc_pages");
        let mut present: Vec<String> = std::fs::read_dir(&dir)
            .unwrap_or_else(|err| panic!("{}: {err}", dir.display()))
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        present.sort_unstable();
        let mut expected: Vec<String> = topic_names().map(|t| format!("{t}.md")).collect();
        expected.sort_unstable();
        assert_eq!(
            present, expected,
            "doc_pages/ must hold one {{topic}}.md symlink per TOPICS entry"
        );
    }

    #[test]
    fn topic_set_and_served_pages_are_in_lockstep() {
        for topic in topic_names() {
            assert!(render_topic(topic).is_some(), "{topic} listed but unserved");
            assert!(is_topic(topic));
        }
        assert!(render_topic("no-such-topic").is_none());
        assert!(!is_topic("no-such-topic"));
        let mut names: Vec<_> = topic_names().collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), TOPICS.len(), "duplicate topic names");
    }

    fn capability_rows() -> [(&'static str, &'static str); 9] {
        [
            ("model_selection", "Agent and model"),
            ("reasoning_selection", "Effort"),
            ("rate_limit_events", "Limit readings before it is hit"),
            (
                "continues_conversations",
                "Continue the conversation after a limit or worker restart",
            ),
            ("mid_turn_prompt_injection", "Say"),
            ("mid_turn_interrupt", "Interrupt"),
            ("mid_turn_model_change", "Change model mid-run"),
            ("context_usage", "Context used"),
            ("subagents", "Autopilot discovery"),
        ]
    }

    #[test]
    fn agents_page_agrees_with_the_declared_capabilities() {
        const NOT_SHOWN: &[&str] = &["model_discovery"];
        let registry = flywheel_agents::default_registry();
        let declared: Vec<(String, serde_json::Value)> = ["claude-code", "codex", "gemini"]
            .iter()
            .map(|id| {
                let adapter = registry.get(id).unwrap();
                let descriptor = adapter.descriptor();
                (
                    descriptor.display_name.clone(),
                    serde_json::to_value(descriptor.capabilities).unwrap(),
                )
            })
            .collect();
        let page = source_text("hub-agents").unwrap();
        let (_, unattended) = page.split_once("\n## Unattended runs\n").unwrap();
        let rows: Vec<Vec<&str>> = unattended
            .lines()
            .filter_map(|line| line.strip_prefix("| ")?.strip_suffix(" |"))
            .map(|line| line.split(" | ").collect())
            .collect();
        let mut errors = Vec::new();
        for (flag, name) in capability_rows() {
            let Some(row) = rows.iter().find(|row| row[0] == name) else {
                errors.push(format!("no `{name}` row for {flag}"));
                continue;
            };
            for ((agent, capabilities), cell) in declared.iter().zip(&row[1..]) {
                let has = capabilities[flag].as_bool().unwrap();
                if cell.starts_with(if has { "no" } else { "yes" }) {
                    errors.push(format!(
                        "`{name}`, {agent}: the page says {cell:?}, {flag} is {has}"
                    ));
                }
            }
        }
        for flag in declared[0].1.as_object().unwrap().keys() {
            let differs = declared.iter().any(|(_, c)| c[flag] != declared[0].1[flag]);
            let shown = capability_rows().iter().any(|(shown, _)| shown == flag);
            if differs && !shown && !NOT_SHOWN.contains(&flag.as_str()) {
                errors.push(format!("the agents differ on {flag}, which has no row"));
            }
        }
        assert!(
            errors.is_empty(),
            "docs/hub/agents.md disagrees with AgentCapabilities:\n{}",
            errors.join("\n")
        );
    }

    #[test]
    fn listing_formats_one_padded_line_per_topic() {
        let listing = render_listing();
        let lines: Vec<&str> = listing.lines().collect();
        assert_eq!(
            lines[0],
            "Curated operator docs. Read one with: flywheel docs <topic>"
        );
        assert_eq!(lines[1], "");
        assert_eq!(lines.len(), 2 + TOPICS.len());
        assert!(listing.ends_with('\n'));
        let width = TOPICS.iter().map(|(t, _)| t.len()).max().unwrap() + 2;
        for (line, (topic, description)) in lines[2..].iter().zip(TOPICS.iter()) {
            assert_eq!(*line, format!("{topic:<width$}{description}"));
        }
        assert!(listing.contains("cli            every verb"));
    }

    #[test]
    fn doc_pages_symlinks_point_at_their_source() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("doc_pages");
        for topic in topic_names() {
            let link = dir.join(format!("{topic}.md"));
            let target =
                std::fs::read_link(&link).unwrap_or_else(|err| panic!("{}: {err}", link.display()));
            assert_eq!(
                target,
                Path::new("../../../docs").join(source_path(topic)),
                "{topic}"
            );
        }
        assert_eq!(source_path("hub"), "hub.md");
        assert_eq!(source_path("hub-api"), "hub/api.md");
    }

    #[test]
    fn run_serves_listing_topic_and_unknown_error() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&[], &mut out, &mut err), 0);
        assert_eq!(String::from_utf8(out).unwrap(), render_listing());
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&["--help".to_owned()], &mut out, &mut err), 0);
        assert_eq!(String::from_utf8(out).unwrap(), render_listing());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&["cli".to_owned()], &mut out, &mut err), 0);
        assert_eq!(out.as_slice(), render_topic("cli").unwrap().as_bytes());
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run_with(&["hub-reference".to_owned()], &mut out, &mut err),
            0
        );
        let page = String::from_utf8(out).unwrap();
        assert!(
            !page.contains("<!-- generated: "),
            "markers left unexpanded"
        );
        let source = source_text("hub-reference").unwrap();
        assert_eq!(page, flywheel_hub::reference::expand(source));
        assert!(page.len() > source.len());
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&["bogus".to_owned()], &mut out, &mut err), 2);
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "fw: unknown docs topic: bogus\n  see 'fw docs' for the topic list\n"
        );
    }
}
