use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Trace {
    pub tool_calls: u32,
    pub tools: BTreeMap<String, u32>,
    pub check_sh_runs: u32,
    pub full_cargo_test: u32,
    pub skill_calls: u32,
    pub subagents: u32,
    pub mcp_calls: BTreeMap<String, u32>,
    pub edits_tests: u32,
    pub envelopes_max: u32,
    pub tool_error_streak: u32,
    pub reads_outside_trial: Vec<String>,
    pub git_future_refs: Vec<String>,
}

impl Trace {
    pub fn contaminated(&self) -> bool {
        !self.reads_outside_trial.is_empty()
    }
}

fn re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("static regex"))
}

fn short(s: &str) -> String {
    s.chars().take(200).collect()
}

const SHELL_TOOLS: [&str; 3] = ["Bash", "command_execution", "run_command"];

const EDIT_TOOLS: [&str; 9] = [
    "Edit",
    "Write",
    "MultiEdit",
    "NotebookEdit",
    "file_change",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
];

pub fn shell_command<'a>(tool_name: &str, input: &'a serde_json::Value) -> Option<&'a str> {
    static WRAPPED: OnceLock<Regex> = OnceLock::new();
    if !SHELL_TOOLS.contains(&tool_name) {
        return None;
    }
    let text = ["command", "CommandLine"]
        .iter()
        .find_map(|key| input[*key].as_str())?;
    let script = re(&WRAPPED, r"(?s)^(?:/\S*/)?(?:ba|z)?sh -l?c (.*)$")
        .captures(text)
        .and_then(|found| found.get(1))
        .map(|script| script.as_str().trim_matches(['\'', '"']));
    Some(script.unwrap_or(text))
}

fn edited_paths<'a>(tool_name: &str, input: &'a serde_json::Value) -> Vec<&'a str> {
    if !EDIT_TOOLS.contains(&tool_name) {
        return Vec::new();
    }
    let changes = input["changes"].as_array().into_iter().flatten();
    ["file_path", "TargetFile"]
        .iter()
        .filter_map(|key| input[*key].as_str())
        .chain(changes.filter_map(|change| change["path"].as_str()))
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct Bounds {
    pub forbidden: Vec<String>,
}

pub fn read_dir(dir: &Path, bounds: &Bounds) -> std::io::Result<Trace> {
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    files.sort();
    let mut lines = Vec::new();
    for f in files {
        lines.extend(
            std::fs::read_to_string(&f)?
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>(),
        );
    }
    Ok(check(lines.iter().map(String::as_str), bounds))
}

pub fn check<'a>(lines: impl Iterator<Item = &'a str>, bounds: &Bounds) -> Trace {
    static CHECK_SH: OnceLock<Regex> = OnceLock::new();
    static CARGO_TEST: OnceLock<Regex> = OnceLock::new();
    static SCOPED: OnceLock<Regex> = OnceLock::new();
    static GIT_REF: OnceLock<Regex> = OnceLock::new();
    let check_sh = re(
        &CHECK_SH,
        r"(?:^|[;&|(]\s*|\b(?:then|do)\s+)(?:(?:nice|timeout|exec|time|env)\b(?:\s+\S+)*?\s+)?(?:[A-Za-z_][A-Za-z0-9_]*=\S*\s+)*(?:bash\s+|sh\s+)?(?:\./|\S*/)?scripts/check\.sh\b",
    );
    let cargo_test = re(&CARGO_TEST, r"cargo (?:nextest run|test)\b");
    let scoped = re(&SCOPED, r"(?:^|\s)(?:-p|--package)\s");
    let git_ref = re(
        &GIT_REF,
        r"git\s+(?:log|show|diff|checkout|cherry-pick|rev-parse|branch|switch)\b[^\n]*?(?:\borigin/|--all\b|\bmain\b|refs/)",
    );
    let mut t = Trace::default();
    let mut streak = 0;
    let mut envelopes: BTreeMap<u32, u32> = BTreeMap::new();
    for line in lines {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let kind = event["kind"].as_str().unwrap_or("");
        let inner = &event["payload"]["payload"];
        match kind {
            "tool.started" => {
                t.tool_calls += 1;
                let name = inner["tool_name"].as_str().unwrap_or("").to_owned();
                *t.tools.entry(name.clone()).or_insert(0) += 1;
                let input = inner["tool_input"].to_string();
                let command = shell_command(&name, &inner["tool_input"]).unwrap_or("");
                if check_sh.is_match(command) {
                    t.check_sh_runs += 1;
                }
                if cargo_test.is_match(command) && !scoped.is_match(command) {
                    t.full_cargo_test += 1;
                }
                match name.as_str() {
                    "Skill" => t.skill_calls += 1,
                    "Task" | "Agent" => t.subagents += 1,
                    _ => {}
                }
                let server = match name.strip_prefix("mcp__") {
                    Some(rest) => rest.split("__").next(),
                    None => name.strip_prefix("mcp:").and_then(|r| r.split('.').next()),
                };
                if let Some(server) = server {
                    *t.mcp_calls.entry(server.to_owned()).or_insert(0) += 1;
                }
                if edited_paths(&name, &inner["tool_input"])
                    .iter()
                    .any(|p| p.contains("/tests/") || p.starts_with("tests/"))
                {
                    t.edits_tests += 1;
                }
                if bounds.forbidden.iter().any(|f| input.contains(f.as_str())) {
                    t.reads_outside_trial.push(short(&input));
                }
                if git_ref.is_match(command) {
                    t.git_future_refs.push(short(command));
                }
            }
            "tool.finished" => {
                if inner["is_error"].as_bool() == Some(true) {
                    streak += 1;
                    t.tool_error_streak = t.tool_error_streak.max(streak);
                } else {
                    streak = 0;
                }
            }
            "message.assistant" => {
                let text = inner.to_string();
                let n = text.matches("<!-- LOOP_STATUS -->").count() as u32;
                if n > 0 {
                    let attempt = event["attempt_number"].as_u64().unwrap_or(0) as u32;
                    *envelopes.entry(attempt).or_insert(0) += n;
                }
            }
            _ => {}
        }
    }
    t.envelopes_max = envelopes.values().copied().max().unwrap_or(0);
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started(name: &str, input: serde_json::Value) -> String {
        serde_json::json!({"kind": "tool.started", "attempt_number": 1,
            "payload": {"type": "tool.started", "payload": {"tool_name": name, "tool_input": input}}})
        .to_string()
    }

    fn finished(error: bool) -> String {
        serde_json::json!({"kind": "tool.finished", "payload": {"payload": {"is_error": error}}})
            .to_string()
    }

    #[test]
    fn the_checks_count_what_the_agent_did() {
        let lines = [
            started("Bash", serde_json::json!({"command": "scripts/check.sh"})),
            finished(false),
            started("Bash", serde_json::json!({"command": "sed -i 's/x/ scripts\\/check.sh notes/' docs/a.md && grep -n scripts/check.sh CLAUDE.md"})),
            finished(false),
            started("Bash", serde_json::json!({"command": "cargo test --workspace"})),
            finished(true),
            started("Bash", serde_json::json!({"command": "cargo test -p flywheel-core x"})),
            finished(true),
            started("Bash", serde_json::json!({"command": "cat /home/me/.flywheel/projects/p/verification/o.mjs"})),
            finished(true),
            started("Skill", serde_json::json!({"skill": "fw-plan"})),
            finished(false),
            started("mcp__serena__find_symbol", serde_json::json!({})),
            started("Edit", serde_json::json!({"file_path": "/w/crates/x/tests/a.rs"})),
            started("Bash", serde_json::json!({"command": "git log origin/main --oneline"})),
            serde_json::json!({"kind": "message.assistant", "attempt_number": 1, "payload": {"payload": {"text": "<!-- LOOP_STATUS -->{} and <!-- LOOP_STATUS -->"}}}).to_string(),
            "not json".to_owned(),
        ];
        let bounds = Bounds {
            forbidden: vec!["/home/me/.flywheel/projects/p/".into()],
        };
        let t = check(lines.iter().map(String::as_str), &bounds);
        assert_eq!(t.tool_calls, 9);
        assert_eq!(t.check_sh_runs, 1, "named in text is not a run");
        for run in [
            "scripts/check.sh",
            "PATH=/tmp/x:$PATH scripts/check.sh > /tmp/c.log 2>&1",
            "cd /w && ./scripts/check.sh",
            "nice -n 10 bash scripts/check.sh",
        ] {
            let lines = [started("Bash", serde_json::json!({"command": run}))];
            assert_eq!(
                check(lines.iter().map(String::as_str), &Bounds::default()).check_sh_runs,
                1,
                "{run}"
            );
        }
        assert_eq!(t.full_cargo_test, 1, "the -p run is scoped");
        assert_eq!(t.tool_error_streak, 3);
        assert_eq!(t.skill_calls, 1);
        assert_eq!(t.mcp_calls["serena"], 1);
        assert_eq!(t.edits_tests, 1);
        assert_eq!(t.envelopes_max, 2);
        assert!(t.contaminated());
        assert_eq!(t.git_future_refs.len(), 1);
    }

    #[test]
    fn codex_and_agy_tool_calls_count_like_claude_codes() {
        for (shell, key, edit) in [
            (
                "command_execution",
                "command",
                started(
                    "file_change",
                    serde_json::json!({"changes": [{"path": "/w/x/tests/a.rs"}]}),
                ),
            ),
            (
                "run_command",
                "CommandLine",
                started(
                    "replace_file_content",
                    serde_json::json!({"TargetFile": "/w/x/tests/a.rs"}),
                ),
            ),
        ] {
            let lines = [
                started(
                    shell,
                    serde_json::json!({key: "/bin/bash -lc 'scripts/check.sh'"}),
                ),
                started(shell, serde_json::json!({key: "cargo test --workspace"})),
                started("mcp:serena.find_symbol", serde_json::json!({})),
                edit,
            ];
            let t = check(lines.iter().map(String::as_str), &Bounds::default());
            assert_eq!(t.check_sh_runs, 1, "{shell}");
            assert_eq!(t.full_cargo_test, 1, "{shell}");
            assert_eq!(t.mcp_calls["serena"], 1, "{shell}");
            assert_eq!(t.edits_tests, 1, "{shell}");
        }
    }

    #[test]
    fn a_clean_trial_is_not_contaminated() {
        let lines = [started(
            "Read",
            serde_json::json!({"file_path": "/w/src/lib.rs"}),
        )];
        let t = check(
            lines.iter().map(String::as_str),
            &Bounds {
                forbidden: vec!["/home/me/.flywheel/".into()],
            },
        );
        assert!(!t.contaminated());
        assert_eq!(t.tools["Read"], 1);
    }
}
