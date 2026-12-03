//! `fw land BRANCH --task ID` end to end through the real binary, in a repo
//! cloned from a bare origin and adopted by flywheel: a branch whose
//! held-out registration passes lands on the advanced base with the
//! harness's trailers (the branch itself untouched); one failing its
//! registration parks `held-out-gate`; one touching a protected path parks
//! `protected-paths`; a missing branch and a branch with nothing beyond the
//! base refuse. No attempt leaves `fw status` showing a strand.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

const DEADLINE: Duration = Duration::from_secs(90);
const TASK: &str = "spec-demo-m2";

struct Repo {
    _dir: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
    project: PathBuf,
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl From<Output> for Run {
    fn from(output: Output) -> Self {
        Self {
            code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8(output.stdout).unwrap(),
            stderr: String::from_utf8(output.stderr).unwrap(),
        }
    }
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

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn identity(repo: &Path) {
    git(repo, &["config", "user.email", "land@example.invalid"]);
    git(repo, &["config", "user.name", "land operator"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
}

impl Repo {
    /// A bare origin with one commit, cloned and adopted; personal config
    /// protects `protected/**`.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let origin = root.join("origin.git");
        git(&root, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        let seed = root.join("seed");
        git(&root, &["init", "-q", "-b", "main", "seed"]);
        identity(&seed);
        std::fs::write(seed.join("README.md"), "base\n").unwrap();
        git(&seed, &["add", "-A"]);
        git(&seed, &["commit", "-qm", "init"]);
        git(&seed, &["push", "-q", origin.to_str().unwrap(), "main"]);
        git(&root, &["clone", "-q", origin.to_str().unwrap(), "repo"]);
        let repo = root.join("repo");
        identity(&repo);
        let mut path = Command::new(env!("CARGO_BIN_EXE_fw"));
        path.args(["project", "path"])
            .current_dir(&repo)
            .stdin(Stdio::null());
        test_env(&mut path, &root);
        let output = path.output().unwrap();
        assert!(output.status.success(), "fw project path: {output:?}");
        let project = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        std::fs::write(
            project.join("config.toml"),
            "protected_paths = [\"protected/**\"]\n",
        )
        .unwrap();
        Self {
            _dir: dir,
            root,
            repo,
            project,
        }
    }

    fn fw(&self, args: &[&str]) -> Run {
        let mut command = Command::new(env!("CARGO_BIN_EXE_fw"));
        command
            .args(args)
            .current_dir(&self.repo)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        test_env(&mut command, &self.root);
        let start = std::time::Instant::now();
        let output = command.spawn().unwrap().wait_with_output().unwrap();
        assert!(start.elapsed() < DEADLINE, "fw {args:?} took too long");
        output.into()
    }

    fn land(&self, branch: &str) -> Run {
        self.fw(&["land", branch, "--task", TASK])
    }

    /// A branch off main, built in its own worktree (left checked out
    /// there, as a builder's would be), committing `files`.
    fn branch(&self, name: &str, files: &[(&str, &str)]) -> String {
        let wt = self.root.join(format!("wt-{name}"));
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                name,
                wt.to_str().unwrap(),
                "main",
            ],
        );
        for (file, body) in files {
            let path = wt.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-qm", &format!("build {name}")]);
        self.tip(name)
    }

    /// Advance main past the branches cut so far.
    fn advance_base(&self) {
        std::fs::write(self.repo.join("base2.txt"), "later\n").unwrap();
        git(&self.repo, &["add", "base2.txt"]);
        git(&self.repo, &["commit", "-qm", "base advances"]);
    }

    /// Register `run` as TASK's held-out grader.
    fn register(&self, run: &str) {
        let dir = self.project.join("held-out");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{TASK}.json")),
            serde_json::json!({"graders": [{"type": "command", "run": run, "name": "oracle"}]})
                .to_string(),
        )
        .unwrap();
    }

    fn tip(&self, rev: &str) -> String {
        git(&self.repo, &["rev-parse", rev]).trim().to_owned()
    }

    fn db(&self) -> rusqlite::Connection {
        let db = rusqlite::Connection::open(self.project.join("flywheel.sqlite")).unwrap();
        db.busy_timeout(DEADLINE).unwrap();
        db
    }

    fn run_statuses(&self) -> Vec<String> {
        let db = self.db();
        let mut stmt = db
            .prepare("SELECT status FROM lifecycles WHERE task_id = ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([TASK], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn redriven_payloads(&self) -> Vec<String> {
        let db = self.db();
        let mut stmt = db
            .prepare(
                "SELECT e.payload_json FROM events e JOIN lifecycles l \
                 ON l.project_id = e.project_id AND l.run_id = e.run_id \
                 WHERE l.task_id = ?1 AND e.kind LIKE '%landing_redriven%' ORDER BY e.id",
            )
            .unwrap();
        stmt.query_map([TASK], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn assert_no_strand(&self) {
        let status = self.fw(&["status", "--json"]);
        assert_eq!(status.code, 0, "{}{}", status.stdout, status.stderr);
        assert!(!status.stdout.contains("stranded"), "{}", status.stdout);
    }
}

#[test]
fn land_lands_a_passing_branch_on_the_advanced_base_with_trailers() {
    let repo = Repo::new();
    let head = repo.branch("feat", &[("feature.txt", "built\n")]);
    repo.register("test -f feature.txt && test -f base2.txt");
    repo.advance_base();
    let before = repo.tip("main");

    let run = repo.land("feat");
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    let landed = run.stdout.trim();
    assert_eq!(landed, repo.tip("main"), "{}", run.stderr);
    assert_eq!(landed.len(), 40, "{landed}");
    let tree = git(&repo.repo, &["ls-tree", "--name-only", "main"]);
    for file in ["feature.txt", "base2.txt", "README.md"] {
        assert!(tree.lines().any(|l| l == file), "{file} missing: {tree}");
    }
    let bodies = git(
        &repo.repo,
        &["log", "--format=%B%x00", &format!("{before}..main")],
    );
    let commits: Vec<&str> = bodies
        .split('\0')
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .collect();
    assert_eq!(commits.len(), 1, "{bodies}");
    assert!(
        commits[0].contains(&format!("Flywheel-Task: {TASK}")),
        "{}",
        commits[0]
    );
    // The operator's branch is never rewritten.
    assert_eq!(repo.tip("feat"), head);
    assert_eq!(repo.run_statuses(), ["done"]);
    let redriven = repo.redriven_payloads();
    assert_eq!(redriven.len(), 1, "{redriven:?}");
    assert!(redriven[0].contains("\"landed\""), "{}", redriven[0]);
    assert!(redriven[0].contains("\"operator\""), "{}", redriven[0]);
    repo.assert_no_strand();
}

#[test]
fn land_parks_a_branch_failing_its_held_out_registration() {
    let repo = Repo::new();
    repo.branch("feat", &[("feature.txt", "built\n")]);
    repo.register("test -f never.txt");
    repo.advance_base();
    let tip = repo.tip("main");

    let run = repo.land("feat");
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("park_kind=held-out-gate"),
        "{}",
        run.stdout
    );
    assert_eq!(repo.tip("main"), tip);
    assert_eq!(repo.run_statuses(), ["failed"]);
    let redriven = repo.redriven_payloads();
    assert_eq!(redriven.len(), 1, "{redriven:?}");
    assert!(redriven[0].contains("\"re-parked\""), "{}", redriven[0]);
    assert!(redriven[0].contains("\"operator\""), "{}", redriven[0]);
    repo.assert_no_strand();

    // Fixed on the branch, the next attempt lands from the same worktree.
    let wt = repo.root.join("wt-feat");
    std::fs::write(wt.join("never.txt"), "now\n").unwrap();
    git(&wt, &["add", "never.txt"]);
    git(&wt, &["commit", "-qm", "fix"]);
    let run = repo.land("feat");
    assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    assert_eq!(run.stdout.trim(), repo.tip("main"));
    assert_eq!(repo.run_statuses(), ["failed", "done"]);
    repo.assert_no_strand();
}

#[test]
fn land_parks_a_branch_touching_a_protected_path() {
    let repo = Repo::new();
    repo.branch(
        "feat",
        &[("feature.txt", "built\n"), ("protected/x.txt", "no\n")],
    );
    let tip = repo.tip("main");

    let run = repo.land("feat");
    assert_eq!(run.code, 1, "{}{}", run.stdout, run.stderr);
    assert!(
        run.stdout.contains("park_kind=protected-paths"),
        "{}",
        run.stdout
    );
    assert!(run.stdout.contains("protected/x.txt"), "{}", run.stdout);
    assert_eq!(repo.tip("main"), tip);
    assert_eq!(repo.run_statuses(), ["failed"]);
    repo.assert_no_strand();
}

#[test]
fn land_refuses_a_missing_branch_and_one_with_nothing_beyond_the_base() {
    let repo = Repo::new();
    git(&repo.repo, &["branch", "same", "main"]);
    let tip = repo.tip("main");
    for branch in ["nope", "same"] {
        let run = repo.land(branch);
        assert_eq!(run.code, 1, "{branch}: {}{}", run.stdout, run.stderr);
        assert!(run.stdout.contains("refused"), "{}", run.stdout);
        assert!(run.stdout.contains(branch), "{}", run.stdout);
    }
    assert_eq!(repo.tip("main"), tip);
    assert!(repo.run_statuses().is_empty());
    let usage = repo.fw(&["land", "feat"]);
    assert_eq!(usage.code, 2, "{}{}", usage.stdout, usage.stderr);
}
