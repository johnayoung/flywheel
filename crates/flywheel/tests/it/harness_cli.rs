//! The harness manifest end to end through the real binary (vision M8): a
//! promoted version's model, rules, and env reach the agent, every attempt
//! records the version it ran under, `fw harness rollback` returns to the
//! repo's own setup on the next run, and an unreadable manifest falls back
//! to the last good copy instead of stopping the worker.

#![cfg(unix)]

use crate::script;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// The agent: logs its argv (one line, `|`-joined) and `HARNESS_ENV`,
/// does the work, and reports `verify`.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.0 (Claude Code)'; exit 0; fi
line=""
for a in "$@"; do line="$line|$a"; done
printf '%s#env=%s\n' "$line" "${HARNESS_ENV-unset}" >> "$CONTROL_LOG"
echo done >> done.txt
git add -A >/dev/null 2>&1 && git commit -qm "work" >/dev/null 2>&1
E='<!-- LOOP_STATUS -->\n{\"intent\":\"verify\",\"reason\":\"done\"}\n<!-- /LOOP_STATUS -->'
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-fake","model":"claude-fake-1"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$E"'"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":2}}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"'"$E"'","num_turns":1,"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'
"#;

const RULES: &str = "Run only the tests your change touches.";

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    project: PathBuf,
}

fn test_env(command: &mut Command, root: &Path) {
    command
        .env("HOME", root)
        .env("FLYWHEEL_HOME", root.join("flywheel-home"))
        .env("XDG_STATE_HOME", root.join("xdg-state"))
        .env("CLAUDE_CONFIG_DIR", root.join("claude-config"))
        .env_remove("FLYWHEEL_PG_DSN")
        .env_remove("DATABASE_URL");
}

fn git(repo: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl Repo {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        script::write_script(&root.join("bin/claude"), FAKE_CLAUDE);
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "harness@example.invalid"]);
        git(&repo, &["config", "user.name", "harness"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        let mut path = Command::new(env!("CARGO_BIN_EXE_fw"));
        path.args(["project", "path"])
            .current_dir(&repo)
            .stdin(Stdio::null());
        test_env(&mut path, &root);
        let output = path.output().unwrap();
        assert!(output.status.success(), "fw project path: {output:?}");
        let project = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        Self {
            _dir: dir,
            root,
            repo,
            project,
        }
    }

    fn task(&self, id: &str) {
        let phase = self.project.join("tasks/active/01-harness");
        std::fs::create_dir_all(&phase).unwrap();
        let body = serde_json::json!({
            "id": id,
            "goal": format!("Goal {id}."),
            "graders": [{"type": "command", "name": "unit", "run": "test -f done.txt"}],
        });
        std::fs::write(phase.join(format!("{id}.json")), body.to_string()).unwrap();
    }

    fn worker(&self) -> Output {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.root.join("bin")];
        paths.extend(std::env::split_paths(&path));
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .args([
                "worker",
                "--once",
                "--heartbeat",
                "0",
                "--poll-interval",
                "1",
            ])
            .current_dir(&self.repo)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("CONTROL_LOG", self.root.join("agent.log"))
            .stdin(Stdio::null());
        test_env(&mut command, &self.root);
        command.output().unwrap()
    }

    fn fw(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .args(args)
            .current_dir(&self.repo)
            .stdin(Stdio::null());
        test_env(&mut command, &self.root);
        command.output().unwrap()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.join("agent.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Each attempt's `harness` pin, in run order.
    fn pins(&self) -> Vec<Option<String>> {
        let db = rusqlite::Connection::open(self.project.join("flywheel.sqlite")).unwrap();
        let mut query = db
            .prepare("SELECT agent_context_json FROM attempts ORDER BY started_at")
            .unwrap();
        query
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|json| {
                let value: serde_json::Value = serde_json::from_str(&json.unwrap()).unwrap();
                value["harness"].as_str().map(str::to_owned)
            })
            .collect()
    }

    fn promote(&self) -> String {
        let mut manifest = flywheel_orchestrator::harness::Manifest::default();
        let setup = flywheel_orchestrator::harness::Setup {
            model: Some("claude-harness-model".into()),
            rules: Some(RULES.into()),
            env: [("HARNESS_ENV".to_owned(), "on".to_owned())].into(),
        };
        let label = manifest
            .promote(setup, Some("rules-on".into()), None, None, "test")
            .unwrap()
            .label();
        manifest
            .save(&flywheel_orchestrator::harness::path_in(&self.project))
            .unwrap();
        label
    }
}

fn value_after<'a>(call: &'a str, flag: &str) -> Option<&'a str> {
    let parts: Vec<&str> = call.split('|').collect();
    parts
        .iter()
        .position(|p| *p == flag)
        .and_then(|i| parts.get(i + 1).copied())
}

#[test]
fn a_promoted_harness_reaches_the_agent_and_pins_each_attempt_until_rolled_back() {
    let repo = Repo::new();
    let label = repo.promote();
    repo.task("one");
    let run = repo.worker();
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    assert!(
        text(&run).contains(&format!("harness: running {label}")),
        "{}",
        text(&run)
    );
    let calls = repo.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(
        value_after(&calls[0], "--append-system-prompt"),
        Some(RULES)
    );
    assert_eq!(
        value_after(&calls[0], "--model"),
        Some("claude-harness-model")
    );
    assert!(calls[0].ends_with("#env=on"), "{}", calls[0]);
    assert_eq!(repo.pins(), [Some(label.clone())]);

    let show = repo.fw(&["harness", "show"]);
    assert!(
        text(&show).contains(&format!("current: {label} from rules-on")),
        "{}",
        text(&show)
    );
    let back = repo.fw(&["harness", "rollback", "--why", "trying without"]);
    assert_eq!(back.status.code(), Some(0), "{}", text(&back));
    let log = text(&repo.fw(&["harness", "log"]));
    assert!(
        log.contains("promoted") && log.contains("rolled back -> repo setup"),
        "{log}"
    );

    // The next run is the repo's own setup: no rules, no pin.
    repo.task("two");
    let run = repo.worker();
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    let calls = repo.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(value_after(&calls[1], "--append-system-prompt"), None);
    assert!(calls[1].ends_with("#env=unset"), "{}", calls[1]);
    assert_eq!(repo.pins(), [Some(label), None]);
}

#[test]
fn an_unreadable_manifest_runs_the_last_good_copy() {
    let repo = Repo::new();
    let label = repo.promote();
    // A second save keeps the first as the fallback copy; then the file
    // breaks.
    let path = flywheel_orchestrator::harness::path_in(&repo.project);
    let manifest = flywheel_orchestrator::harness::Manifest::load(&path)
        .unwrap()
        .unwrap();
    manifest.save(&path).unwrap();
    std::fs::write(&path, "{ broken").unwrap();
    repo.task("one");
    let run = repo.worker();
    assert_eq!(run.status.code(), Some(0), "{}", text(&run));
    assert!(
        text(&run).contains("using the last good copy"),
        "{}",
        text(&run)
    );
    assert_eq!(repo.pins(), [Some(label)]);
}

#[test]
fn a_proposal_name_cannot_leave_the_variants_dir() {
    let repo = Repo::new();
    let out = repo.fw(&["harness", "propose", "--run", "r", "../../escape"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert!(text(&out).contains("../../escape"), "{}", text(&out));
    assert!(!repo.project.join("escape.toml").exists());
}
