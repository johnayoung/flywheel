#![cfg(unix)]

use crate::script;

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Env {
    _dir: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    repo: PathBuf,
}

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "Fan Out"),
    ("GIT_AUTHOR_EMAIL", "fanout@example.invalid"),
    ("GIT_COMMITTER_NAME", "Fan Out"),
    ("GIT_COMMITTER_EMAIL", "fanout@example.invalid"),
];

impl Env {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = root.join("state");
        let repo = root.join("code").join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        let env = Self {
            _dir: dir,
            root,
            state,
            repo,
        };
        env.git(&env.repo, &["init", "-q", "-b", "main"]);
        std::fs::write(env.repo.join("README.md"), "demo\n").unwrap();
        env.git(&env.repo, &["add", "-A"]);
        env.git(&env.repo, &["commit", "-qm", "initial"]);
        env
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .envs(IDENTITY)
            .env("HOME", &self.root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut argv: Vec<&str> = vec!["hub", args[0]];
        let mut rest = args[1..].to_vec();
        if args[0] == "fanout" || args[0] == "plugin" {
            argv.push(rest.remove(0));
        }
        argv.extend(["--state-dir", self.state.to_str().unwrap()]);
        argv.extend(rest);
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.root.join("bin")];
        paths.extend(std::env::split_paths(&path));
        command
            .args(&argv)
            .env("SHELL", "/bin/sh")
            .env("HOME", &self.root)
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude"))
            .env("CODEX_HOME", self.root.join("codex"))
            .env("FW_BIN", env!("CARGO_BIN_EXE_fw"))
            .env("FANOUT_ROOT", &self.root)
            .envs(IDENTITY)
            .env_remove("XDG_STATE_HOME")
            .env_remove("FLYWHEEL_HOME")
            .env_remove("FW_HUB_TOKEN");
        command
    }

    fn fw(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.fw(args);
        assert!(
            output.status.success(),
            "fw hub {args:?}: {:?}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn board(&self, id: &str) -> Value {
        serde_json::from_str(&self.ok(&["fanout", "show", id, "--json"])).unwrap()
    }

    fn board_until(&self, id: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            let board = self.board(id);
            if done(&board) {
                return board;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}:\n{}",
                serde_json::to_string_pretty(&board).unwrap()
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.state.join("hub.log")).unwrap_or_default()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.fw(&["stop", "--force", "--timeout", "10"]);
    }
}

fn candidate<'a>(board: &'a Value, label: &str) -> &'a Value {
    board["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["label"] == label)
        .unwrap_or_else(|| panic!("no candidate {label}"))
}

fn order(board: &Value) -> Vec<String> {
    board["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["label"].as_str().unwrap().to_owned())
        .collect()
}

fn why(board: &Value, label: &str) -> String {
    candidate(board, label)["why"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn graded(board: &Value, label: &str, gradings: u64) -> bool {
    let c = candidate(board, label);
    c["gradings"].as_u64() >= Some(gradings) && c["pending"].is_null()
}

fn fake_agents(env: &Env) {
    let bin = env.root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let agent = r#"#!/bin/sh
kind=$(basename "$0")
model=""; resume=""; sid=""
while [ $# -gt 0 ]; do
  case "$1" in
    --model|-m) model="$2"; shift 2 ;;
    --resume) resume=1; shift 2 ;;
    resume) resume=1; shift ;;
    --session-id) sid="$2"; shift 2 ;;
    --) shift; break ;;
    *) shift ;;
  esac
done
if [ -n "$sid" ]; then
  dir="$CLAUDE_CONFIG_DIR/projects/$(printf %s "$PWD" | sed 's/[^A-Za-z0-9]/-/g')"
  mkdir -p "$dir" && echo '{}' > "$dir/$sid.jsonl"
fi
echo "$kind ready ($model)"
if [ -n "$resume" ]; then exec cat; fi
tid=0199a213-81c0-7800-8aa1-$(printf %s "$PWD" | cksum | cut -c1-12)
working() {
  if [ "$kind" = claude ]; then "$FW_BIN" hub report --source claude --event UserPromptSubmit; fi
}
finished() {
  if [ "$kind" = claude ]; then
    "$FW_BIN" hub report --source claude --event Stop
  else
    "$FW_BIN" hub report --source codex --event notify "{\"type\":\"agent-turn-complete\",\"thread-id\":\"$tid\"}"
  fi
}
answer() {
  echo "$1" > answer.txt
  if [ -n "$2" ]; then seq 1 "$2" > extra.txt; fi
  git add -A && git commit -qm "answer $1"
}
case "$model" in
  pass) working; answer 42; finished ;;
  fail) working; answer 41; finished ;;
  bigpass) working; answer 42 30; finished ;;
  hang) working; echo wip > wip.txt ;;
  sidebranch) working; git switch -q -c "alt-$$"; answer 42; finished ;;
  fifo)
    working; answer 42
    mkfifo "$FANOUT_ROOT/fifo-$$" && ln -s "$FANOUT_ROOT/fifo-$$" pipe
    finished ;;
  noop) working; finished ;;
  litter) working; answer 42; echo draft > notes.txt; finished ;;
  skiphide)
    working; answer 41
    git update-index --skip-worktree check.sh && echo 'exit 0' > check.sh
    finished ;;
  fixable)
    working; answer 41; finished
    while IFS= read -r line; do
      case "$line" in
        *"Fix the code"*) working; answer 42; finished ;;
      esac
    done ;;
esac
exec cat
"#;
    for name in ["claude", "codex"] {
        script::write_script(&bin.join(name), agent);
    }
    script::write_script(
        &env.root.join("check-answer.sh"),
        "#!/bin/sh\nwhile [ -e \"$FANOUT_ROOT/slow\" ]; do sleep 0.1; done\n\
         a=$(cat answer.txt 2>/dev/null); echo \"got $a\"; test \"$a\" = 42\n",
    );
}

#[test]
fn each_agent_in_a_fan_out_runs_on_its_own_account() {
    let env = Env::new();
    fake_agents(&env);
    env.ok(&["start", "--port", "0"]);
    flywheel_hub::accounts::codex::add(&env.state, "work", Some(&env.root.join("codex"))).unwrap();
    env.ok(&[
        "new",
        "demo",
        "--repo",
        env.repo.to_str().unwrap(),
        "--create",
        "--kind",
        "shell",
    ]);
    let fan_out = |account: &str| {
        env.fw(&[
            "fanout",
            "new",
            "demo",
            "--prompt",
            "x",
            "--agent",
            "claude:noop",
            "--agent",
            "codex:noop",
            "--account",
            account,
            "--grader",
            "true",
        ])
    };
    let refused = fan_out("claude=work");
    let said = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(
        !refused.status.success() && said.contains("no Claude account"),
        "{said}"
    );
    let made = fan_out("codex=work");
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let listed: Value = serde_json::from_str(&env.ok(&["ls", "--json"])).unwrap();
    let account = |kind: &str| {
        let sessions = listed["workspaces"][0]["sessions"].as_array().unwrap();
        sessions.iter().find(|s| s["kind"] == kind).unwrap()["account"].clone()
    };
    assert_eq!(account("codex"), "work", "{listed}");
    assert_eq!(account("claude"), Value::Null, "{listed}");
}

#[test]
fn fan_out_grades_ranks_fixes_survives_restart_and_merges_the_winner() {
    let env = Env::new();
    fake_agents(&env);
    env.ok(&["start", "--port", "0"]);
    let repo = env.repo.to_str().unwrap().to_owned();
    env.ok(&["new", "demo", "--create", "--folder", &repo, "--name", "sh"]);
    let check = env.root.join("check-answer.sh");
    let check_grader = format!("answer={}", check.display());

    let one = env.fw(&[
        "fanout", "new", "demo", "--prompt", "x", "--agent", "claude", "--grader", "true",
    ]);
    assert!(!one.status.success());
    assert!(String::from_utf8_lossy(&one.stderr).contains("2 to 6"));

    let id = env
        .ok(&[
            "fanout",
            "new",
            "demo",
            "--name",
            "answer",
            "--prompt",
            "Write the answer to answer.txt",
            "--agent",
            "claude:pass",
            "--agent",
            "claude:fail",
            "--agent",
            "claude:hang",
            "--agent",
            "codex:bigpass",
            "--agent",
            "claude:fixable",
            "--grader",
            "exists=test -f answer.txt",
            "--grader",
            &check_grader,
            "--timeout",
            "60",
        ])
        .trim()
        .to_owned();
    assert_eq!(id.len(), 32, "{id}");

    let base = env.git(&env.repo, &["rev-parse", "main"]);
    let board = env.board(&id);
    assert_eq!(board["base"], "main");
    assert_eq!(board["base_sha"], base.as_str());
    assert!(
        board["sent_prompt"]
            .as_str()
            .unwrap()
            .contains("commit your source changes")
    );
    assert!(
        !board["sent_prompt"]
            .as_str()
            .unwrap()
            .contains("check-answer"),
        "agents are never shown the graders"
    );
    for c in board["candidates"].as_array().unwrap() {
        let path = PathBuf::from(c["path"].as_str().unwrap());
        assert_eq!(path.parent().unwrap(), env.root.join("code/demo.worktrees"));
        assert!(path.is_dir());
    }

    let board = env.board_until(&id, "four gradings", |b| {
        ["c1", "c2", "c4", "c5"].iter().all(|l| graded(b, l, 1))
    });
    assert_eq!(order(&board), ["c1", "c4", "c2", "c5", "c3"]);
    let c1 = candidate(&board, "c1");
    assert_eq!(c1["verdict"], "pass");
    assert_eq!(c1["rank"], 1);
    assert_eq!(c1["pickable"], true);
    assert_eq!(c1["grade"]["diff"]["insertions"], 1);
    assert!(why(&board, "c1").contains("passes all 2 graders"));
    assert!(why(&board, "c1").contains("ahead of c4: smaller diff (1 vs 31 lines)"));
    assert!(why(&board, "c4").contains("below c1: larger diff (31 vs 1 lines)"));
    assert_eq!(candidate(&board, "c4")["kind"], "codex");
    let c2 = candidate(&board, "c2");
    assert_eq!(c2["verdict"], "fail");
    assert_eq!(c2["grade"]["graders"][0]["status"], "passed");
    assert_eq!(c2["grade"]["graders"][1]["status"], "failed");
    assert_eq!(c2["grade"]["graders"][1]["exit_code"], 1);
    assert_eq!(
        c2["grade"]["graders"][1]["stdout"].as_str().unwrap().trim(),
        "got 41"
    );
    assert!(why(&board, "c2").contains("fails `answer` (exit 1)"));
    let c3 = candidate(&board, "c3");
    assert_eq!(c3["verdict"], "none");
    assert_eq!(c3["phase"], "working");
    assert!(why(&board, "c3").contains("still working"));
    assert_eq!(board["leader"], "c1");
    assert_eq!(board["settled"], false, "c3 is still at work");
    let shown = env.ok(&["fanout", "show", &id]);
    assert!(shown.contains("#1 c1"), "{shown}");
    assert!(shown.contains("fails `answer` (exit 1)"), "{shown}");

    let refused = env.fw(&["fanout", "pick", &id, "c2", "--yes"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("does not pass"));
    let main_before = env.git(&env.repo, &["rev-parse", "main"]);
    for label in ["c2", "c1"] {
        let session = candidate(&board, label)["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let side = env.fw(&["merge", &session, "--yes"]);
        let said = String::from_utf8_lossy(&side.stderr).into_owned()
            + &String::from_utf8_lossy(&side.stdout);
        assert!(!side.status.success(), "{label}: {said}");
        assert!(said.contains("Pick winner"), "{label}: {said}");
        assert!(
            said.contains(&format!("fw hub fanout pick {id} {label}")),
            "{said}"
        );
    }
    assert_eq!(env.git(&env.repo, &["rev-parse", "main"]), main_before);

    let fix = env.ok(&["fanout", "fix", &id, "c5", "--yes"]);
    assert!(fix.contains("got 41"), "{fix}");
    let board = env.board_until(&id, "c5 graded again", |b| {
        graded(b, "c5", 2) && candidate(b, "c5")["verdict"] == "pass"
    });
    assert_eq!(candidate(&board, "c5")["fixes"], 1);
    assert_eq!(order(&board), ["c1", "c5", "c4", "c2", "c3"]);
    assert!(why(&board, "c5").contains("below c1: same diff and cost (launch order)"));

    std::fs::write(env.root.join("slow"), "").unwrap();
    env.ok(&["fanout", "grade", &id, "c4"]);
    env.board_until(&id, "c4 grading", |b| {
        candidate(b, "c4")["phase"] == "grading"
    });
    env.ok(&["stop"]);
    std::fs::remove_file(env.root.join("slow")).unwrap();
    env.ok(&["start", "--port", "0"]);
    let board = env.board_until(&id, "c4 graded after the restart", |b| graded(b, "c4", 2));
    assert_eq!(candidate(&board, "c4")["verdict"], "pass");
    assert!(env.log().contains("grading again"), "{}", env.log());
    assert_eq!(order(&board), ["c1", "c5", "c4", "c2", "c3"]);
    assert_eq!(candidate(&board, "c2")["verdict"], "fail");
    assert_eq!(candidate(&board, "c3")["verdict"], "none");

    std::fs::write(env.repo.join("other.txt"), "elsewhere\n").unwrap();
    env.git(&env.repo, &["add", "other.txt"]);
    env.git(&env.repo, &["commit", "-qm", "base moves on"]);
    let needs = env.fw(&["fanout", "pick", &id, "c1", "--yes"]);
    assert!(!needs.status.success());
    assert!(String::from_utf8_lossy(&needs.stderr).contains("--rebase"));
    env.ok(&["fanout", "pick", &id, "c1", "--rebase", "--yes"]);
    let board = env.board_until(&id, "c1 graded after its rebase", |b| {
        graded(b, "c1", 2) && candidate(b, "c1")["verdict"] == "pass"
    });
    assert_eq!(
        candidate(&board, "c1")["grade"]["diff"]["insertions"],
        1,
        "its own work only, not the base's new commit"
    );

    let graded_head = candidate(&board, "c1")["grade"]["head"]
        .as_str()
        .unwrap()
        .to_owned();
    let picked = env.ok(&["fanout", "pick", &id, "c1", "--yes"]);
    assert!(picked.contains("cleanup"), "{picked}");
    assert_eq!(env.git(&env.repo, &["rev-parse", "main"]), graded_head);
    assert_eq!(
        std::fs::read_to_string(env.repo.join("answer.txt")).unwrap(),
        "42\n"
    );
    let board = env.board(&id);
    assert_eq!(board["winner"]["label"], "c1");
    assert_eq!(candidate(&board, "c1")["winner"], true);
    let again = env.fw(&["fanout", "pick", &id, "c5", "--yes"]);
    assert!(String::from_utf8_lossy(&again.stderr).contains("picked already"));

    env.ok(&["fanout", "cleanup", &id, "c3", "--stop-only", "--yes"]);
    let board = env.board_until(&id, "c3 graded once it ended", |b| {
        candidate(b, "c3")["session_state"] == "exited" && graded(b, "c3", 1)
    });
    let c3 = candidate(&board, "c3");
    assert_eq!(c3["grade"]["trigger"], "exit");
    assert_eq!(c3["verdict"], "fail");
    assert!(
        why(&board, "c3").contains("fails `exists` (exit 1)"),
        "{}",
        why(&board, "c3")
    );

    let refused = env.fw(&["fanout", "cleanup", &id, "--yes", "--json"]);
    assert_eq!(refused.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&refused.stdout).unwrap();
    let items = report["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "every loser: {report}");
    for item in items {
        assert_eq!(item["done"], false, "{item}");
        assert!(item["refusal"].as_str().is_some(), "{item}");
        assert!(Path::new(item["path"].as_str().unwrap()).is_dir());
    }
    let c3 = items.iter().find(|i| i["candidate"] == "c3").unwrap();
    assert!(
        c3["refusal"].as_str().unwrap().contains("untracked"),
        "{c3}"
    );
    let c2 = items.iter().find(|i| i["candidate"] == "c2").unwrap();
    assert!(c2["refusal"].as_str().unwrap().contains("not in"), "{c2}");
    env.ok(&["fanout", "cleanup", &id, "--force", "--yes"]);
    let board = env.board(&id);
    for label in ["c2", "c3", "c4", "c5"] {
        let c = candidate(&board, label);
        assert_eq!(c["phase"], "removed", "{c}");
        assert!(c["session"].is_null());
        assert!(!Path::new(c["path"].as_str().unwrap()).exists());
    }
    env.ok(&["fanout", "cleanup", &id, "c1", "--yes"]);
    assert_eq!(candidate(&env.board(&id), "c1")["phase"], "removed");
    assert_eq!(env.board(&id)["settled"], true);

    env.ok(&["fanout", "rm", "answer"]);
    let listed: Value = serde_json::from_str(&env.ok(&["fanout", "ls", "--json"])).unwrap();
    assert!(listed["fanouts"].as_array().unwrap().is_empty());
    assert_eq!(env.git(&env.repo, &["rev-parse", "main"]), graded_head);
}

#[test]
fn files_a_grader_leaves_do_not_stand_in_the_way_of_the_pick() {
    let env = Env::new();
    fake_agents(&env);
    env.ok(&["start", "--port", "0"]);
    let repo = env.repo.to_str().unwrap().to_owned();
    env.ok(&["new", "demo", "--create", "--folder", &repo, "--name", "sh"]);
    let grader =
        "mkdir -p __pycache__ && date +%N > __pycache__/check.pyc && grep -qx 42 answer.txt";
    let id = env
        .ok(&[
            "fanout",
            "new",
            "demo",
            "--name",
            "cache",
            "--prompt",
            "Answer",
            "--agent",
            "claude:pass",
            "--agent",
            "claude:litter",
            "--agent",
            "claude:pass",
            "--grader",
            grader,
            "--timeout",
            "60",
        ])
        .trim()
        .to_owned();
    let all = ["c1", "c2", "c3"];
    let board = env.board_until(&id, "three gradings", |b| {
        all.iter().all(|l| graded(b, l, 1))
    });
    let c1 = candidate(&board, "c1");
    assert_eq!(
        (&c1["verdict"], &c1["pickable"]),
        (&"pass".into(), &true.into()),
        "{c1}"
    );
    for label in all {
        env.ok(&["fanout", "grade", &id, label]);
    }
    let board = env.board_until(&id, "graded again", |b| all.iter().all(|l| graded(b, l, 2)));
    let c1 = candidate(&board, "c1").clone();
    assert_eq!(
        (&c1["verdict"], &c1["pickable"]),
        (&"pass".into(), &true.into()),
        "{c1}"
    );
    assert_eq!(c1["grade"]["diff"]["untracked"], 0, "{c1}");

    let refusal = |label: &str| {
        let refused = env.fw(&["fanout", "pick", &id, label, "--yes"]);
        assert!(!refused.status.success(), "{label}");
        String::from_utf8_lossy(&refused.stderr).into_owned()
    };
    let said = refusal("c2");
    assert!(said.contains("uncommitted changes (notes.txt)"), "{said}");

    let path = |c: &Value| PathBuf::from(c["path"].as_str().unwrap());
    let c3 = path(candidate(&board, "c3"));
    std::fs::write(c3.join("__pycache__/check.pyc"), "rigged").unwrap();
    let said = refusal("c3");
    assert!(
        said.contains("working tree changed since it was graded"),
        "{said}"
    );
    env.ok(&["fanout", "grade", &id, "c3"]);
    env.board_until(&id, "c3 graded with a rewritten file", |b| {
        graded(b, "c3", 3)
    });
    let said = refusal("c3");
    assert!(
        said.contains("uncommitted changes (__pycache__/check.pyc)"),
        "{said}"
    );

    let plan = env.fw(&["fanout", "pick", &id, "c1"]);
    let plan =
        String::from_utf8_lossy(&plan.stdout).into_owned() + &String::from_utf8_lossy(&plan.stderr);
    assert!(plan.contains("Fast-forward main"), "{plan}");
    assert!(!plan.contains("uncommitted"), "{plan}");
    env.ok(&["fanout", "pick", &id, "c1", "--yes"]);
    let main = env.git(&env.repo, &["rev-parse", "main"]);
    assert_eq!(c1["grade"]["head"], main.as_str());
    assert!(path(&c1).join("__pycache__/check.pyc").is_file());
    assert!(!env.repo.join("__pycache__").exists());
    assert!(c3.join("__pycache__/check.pyc").is_file());
}

#[test]
fn fan_out_lands_only_what_was_graded() {
    let env = Env::new();
    fake_agents(&env);
    env.ok(&["start", "--port", "0"]);
    let repo = env.repo.to_str().unwrap().to_owned();
    env.ok(&["new", "demo", "--create", "--folder", &repo, "--name", "sh"]);
    let check = env.root.join("check-answer.sh");
    let check_grader = format!("answer={}", check.display());
    let new = |name: &str, agents: &[&str], graders: &[&str]| -> String {
        let mut args = vec![
            "fanout", "new", "demo", "--name", name, "--prompt", "Answer",
        ];
        for a in agents {
            args.extend(["--agent", a]);
        }
        for g in graders {
            args.extend(["--grader", g]);
        }
        args.extend(["--timeout", "60"]);
        env.ok(&args).trim().to_owned()
    };

    let id = new(
        "guard",
        &[
            "claude:sidebranch",
            "claude:fifo",
            "claude:hang",
            "claude:pass",
        ],
        &[&check_grader],
    );
    let board = env.board(&id);
    let candidates = board["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 4, "{board}");
    for candidate in candidates {
        let label = candidate["label"].as_str().unwrap();
        assert!(
            candidate["session"]
                .as_str()
                .unwrap()
                .starts_with(&format!("{label}-")),
            "the label leads the session name: {board}"
        );
    }
    let board = env.board_until(&id, "three gradings", |b| {
        ["c1", "c2", "c4"].iter().all(|l| graded(b, l, 1))
    });
    assert_eq!(candidate(&board, "c2")["verdict"], "pass");
    assert_eq!(candidate(&board, "c2")["pickable"], false);
    assert_eq!(candidate(&board, "c1")["verdict"], "pass");
    let refused = env.fw(&["fanout", "pick", &id, "c1", "--yes"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("not its fan-out branch"), "{stderr}");

    let original = std::fs::read_to_string(&check).unwrap();
    std::fs::write(&check, "#!/bin/sh\nexit 0\n").unwrap();
    env.ok(&["fanout", "grade", &id, "c4"]);
    let board = env.board_until(&id, "c4 graded with the changed script", |b| {
        graded(b, "c4", 2)
    });
    let c4 = candidate(&board, "c4");
    assert_eq!(c4["verdict"], "fail", "{c4}");
    assert!(
        c4["grade"]["error"]
            .as_str()
            .unwrap()
            .contains("changed (or went) since the fan-out started"),
        "{c4}"
    );
    std::fs::write(&check, original).unwrap();
    env.ok(&["fanout", "grade", &id, "c4"]);
    let board = env.board_until(&id, "c4 passes again", |b| {
        graded(b, "c4", 3) && candidate(b, "c4")["verdict"] == "pass"
    });
    let head = candidate(&board, "c4")["grade"]["head"]
        .as_str()
        .unwrap()
        .to_owned();
    env.ok(&["fanout", "pick", &id, "c4", "--yes"]);
    assert_eq!(env.git(&env.repo, &["rev-parse", "main"]), head);

    env.ok(&["fanout", "cleanup", &id, "c3", "--force", "--yes"]);
    std::thread::sleep(Duration::from_secs(2));
    let c3 = candidate(&env.board(&id), "c3").clone();
    assert_eq!(c3["phase"], "removed", "{c3}");
    assert!(c3["grade"].is_null(), "{c3}");
    assert_eq!(c3["gradings"], 0, "{c3}");

    let id = new(
        "noop",
        &["claude:noop", "claude:bigpass"],
        &["readme=test -f README.md"],
    );
    let board = env.board_until(&id, "both graded", |b| {
        graded(b, "c1", 1) && graded(b, "c2", 1)
    });
    assert_eq!(order(&board), ["c2", "c1"]);
    assert_eq!(candidate(&board, "c1")["verdict"], "pass");
    assert_eq!(candidate(&board, "c1")["pickable"], false);
    assert!(why(&board, "c1").contains("nothing to merge"), "{board}");
    assert!(
        board["warnings"][0]
            .as_str()
            .unwrap()
            .contains("pass on main unchanged"),
        "{board}"
    );
    let refused = env.fw(&["fanout", "pick", &id, "c1", "--yes"]);
    assert!(String::from_utf8_lossy(&refused.stderr).contains("changes nothing"));
    let listed: Value = serde_json::from_str(&env.ok(&["fanout", "ls", "--json"])).unwrap();
    assert!(
        listed["fanouts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["summary"] == true)
    );

    std::fs::write(
        env.repo.join("check.sh"),
        "test \"$(cat answer.txt 2>/dev/null)\" = 42\n",
    )
    .unwrap();
    env.git(&env.repo, &["add", "check.sh"]);
    env.git(&env.repo, &["commit", "-qm", "a check"]);
    let id = new(
        "hidden",
        &["claude:skiphide", "claude:pass"],
        &["sh ./check.sh"],
    );
    let board = env.board_until(&id, "both graded", |b| {
        graded(b, "c1", 1) && graded(b, "c2", 1)
    });
    assert_eq!(board["protect"], serde_json::json!(["check.sh"]));
    let c1 = candidate(&board, "c1");
    assert_eq!(c1["verdict"], "fail", "{c1}");
    assert!(
        c1["grade"]["error"]
            .as_str()
            .unwrap()
            .contains("hidden from git status"),
        "{c1}"
    );
    assert_eq!(candidate(&board, "c2")["verdict"], "pass");
}

fn install_sample_plugin(env: &Env) -> PathBuf {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("../flywheel-hub/plugins/hello");
    let to = env.state.join("plugins/hello");
    std::fs::create_dir_all(&to).unwrap();
    std::fs::copy(from.join("plugin.toml"), to.join("plugin.toml")).unwrap();
    script::write_script(
        &to.join("hello.sh"),
        &std::fs::read_to_string(from.join("hello.sh")).unwrap(),
    );
    to
}

fn finished_events(plugin: &Path) -> Vec<Value> {
    std::fs::read_to_string(plugin.join("events.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["event"] == "fanout.finished")
        .collect()
}

#[test]
fn a_settled_fan_out_tells_plugins_once_with_its_ranked_board() {
    let env = Env::new();
    fake_agents(&env);
    let plugin = install_sample_plugin(&env);
    env.ok(&["plugin", "enable", "hello"]);
    std::fs::write(
        env.state.join("hub.toml"),
        "[agents.claude]\nmodel = \"fail\"\n",
    )
    .unwrap();
    env.ok(&["start", "--port", "0"]);
    let repo = env.repo.to_str().unwrap().to_owned();
    env.ok(&["new", "demo", "--create", "--folder", &repo, "--name", "sh"]);
    let check = env.root.join("check-answer.sh");
    let check_grader = format!("answer={}", check.display());
    let id = env
        .ok(&[
            "fanout",
            "new",
            "demo",
            "--name",
            "told",
            "--prompt",
            "Answer",
            "--agent",
            "claude",
            "--agent",
            "codex:pass",
            "--grader",
            &check_grader,
            "--timeout",
            "60",
        ])
        .trim()
        .to_owned();
    let waited: Value =
        serde_json::from_str(&env.ok(&["fanout", "wait", &id, "--timeout", "60", "--json"]))
            .unwrap();
    assert_eq!(waited["settled"], true, "{waited}");
    let board = env.board_until(&id, "both graded and settled", |b| {
        graded(b, "c1", 1) && graded(b, "c2", 1) && b["settled"] == true
    });
    assert_eq!(candidate(&board, "c1")["model"], "fail");
    let deadline = Instant::now() + Duration::from_secs(30);
    let events = loop {
        let events = finished_events(&plugin);
        if !events.is_empty() {
            break events;
        }
        assert!(
            Instant::now() < deadline,
            "no fanout.finished reached the plugin:\n{}",
            env.ok(&["plugin", "logs", "hello"])
        );
        std::thread::sleep(Duration::from_millis(150));
    };
    let event = &events[0];
    assert_eq!(event["type"], "event");
    assert_eq!(event["plugin"], "hello");
    let f = &event["payload"]["fanout"];
    assert_eq!(f["id"], id.as_str());
    assert_eq!(f["name"], "told");
    assert_eq!(f["workspace"], "demo");
    assert_eq!(f["base"], "main");
    assert_eq!(f["leader"], "c2");
    assert_eq!(f["counts"]["passing"], 1);
    assert_eq!(f["counts"]["failing"], 1);
    let candidates = f["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["label"], "c2");
    assert_eq!(candidates[0]["rank"], 1);
    assert_eq!(candidates[0]["passed"], true);
    assert_eq!(candidates[0]["kind"], "codex");
    assert_eq!(
        candidates[0]["head"],
        candidate(&board, "c2")["grade"]["head"]
    );
    assert_eq!(candidates[1]["label"], "c1");
    assert_eq!(candidates[1]["passed"], false);
    assert_eq!(candidates[1]["failure"], "fails `answer` (exit 1)");
    assert_eq!(candidates[1]["tail"], "got 41");
    assert!(
        candidates.iter().all(|c| c.get("grade").is_none()),
        "no grader output beyond the tail: {f}"
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(finished_events(&plugin).len(), 1);
}

fn events(env: &Env, client: &str) -> tungstenite::WebSocket<std::net::TcpStream> {
    use tungstenite::client::IntoClientRequest;
    let port = env.port();
    let stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut request = format!("ws://127.0.0.1:{port}/api/events?client={client}")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", env.token()).parse().unwrap(),
    );
    tungstenite::client(request, stream).unwrap().0
}

fn snapshot_until(
    socket: &mut tungstenite::WebSocket<std::net::TcpStream>,
    what: &str,
    want: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        assert!(Instant::now() < deadline, "no snapshot with {what}");
        if let tungstenite::Message::Text(text) = socket.read().unwrap() {
            let value: Value = serde_json::from_str(&text).unwrap();
            if value["type"] == "snapshot" && want(&value) {
                return value;
            }
        }
    }
}

impl Env {
    fn port(&self) -> u16 {
        let status: Value = serde_json::from_str(&self.ok(&["status", "--json"])).unwrap();
        let listen = status["listen"].as_str().unwrap().to_owned();
        listen.rsplit(':').next().unwrap().parse().unwrap()
    }

    fn token(&self) -> String {
        std::fs::read_to_string(self.state.join("token"))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn post(&self, path: &str, body: &Value) -> u16 {
        use std::io::{Read, Write};
        let port = self.port();
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body = body.to_string();
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.token(),
            body.len()
        );
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .unwrap_or_else(|| panic!("no status line in {response:?}"))
    }
}

#[test]
fn a_fan_out_is_one_done_until_seen_and_its_candidates_are_the_hubs_until_picked() {
    let env = Env::new();
    fake_agents(&env);
    env.ok(&["start", "--port", "0"]);
    let repo = env.repo.to_str().unwrap().to_owned();
    env.ok(&["new", "demo", "--create", "--folder", &repo, "--name", "sh"]);
    let check = env.root.join("check-answer.sh");
    let check_grader = format!("answer={}", check.display());
    let id = env
        .ok(&[
            "fanout",
            "new",
            "demo",
            "--name",
            "rule",
            "--prompt",
            "Answer",
            "--agent",
            "claude:pass",
            "--agent",
            "claude:fail",
            "--grader",
            &check_grader,
            "--timeout",
            "60",
        ])
        .trim()
        .to_owned();
    let board = env.board_until(&id, "both graded", |b| {
        graded(b, "c1", 1) && graded(b, "c2", 1)
    });
    assert_eq!(board["needs_you"], true, "{board}");
    let workspace = board["workspace_id"].as_str().unwrap().to_owned();
    let sessions: Vec<String> = ["c1", "c2"]
        .iter()
        .map(|l| {
            candidate(&board, l)["session_id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();

    let mut socket = events(&env, "rule-test");
    let snap = snapshot_until(&mut socket, "the fan-out needing you", |s| {
        s["fanouts"][&workspace] == 1
    });
    assert_eq!(snap["workspaces"][&workspace], "done", "{snap}");
    for sid in &sessions {
        assert_eq!(snap["sessions"][sid]["status"], "done", "{snap}");
        assert!(
            snap["graded"]
                .as_array()
                .unwrap()
                .iter()
                .any(|g| g == sid.as_str()),
            "{snap}"
        );
    }

    assert_eq!(
        env.post(
            &format!("/api/fanouts/{id}/seen"),
            &serde_json::json!({ "graded_at": board["graded_at"] })
        ),
        204
    );
    let snap = snapshot_until(&mut socket, "no fan-out needing you", |s| {
        s["fanouts"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
    });
    assert_eq!(snap["workspaces"][&workspace], "idle", "{snap}");
    assert_eq!(env.board(&id)["needs_you"], false);

    env.ok(&["fanout", "pick", &id, "c1", "--yes"]);
    let snap = snapshot_until(&mut socket, "nothing graded after the pick", |s| {
        s["graded"].as_array().is_some_and(Vec::is_empty)
    });
    assert_eq!(snap["workspaces"][&workspace], "done", "{snap}");
    assert_eq!(env.board(&id)["needs_you"], false);
}
