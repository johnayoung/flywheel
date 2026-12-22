#![cfg(unix)]

use crate::script;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const FAKE_CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo '2.1.0 (Claude Code)'; exit 0; fi
id=$(basename "$PWD")
echo "$id" > "work-$id.txt"
git add -A >/dev/null 2>&1 && git commit -qm "work $id" >/dev/null 2>&1
E='<!-- LOOP_STATUS -->\n{\"intent\":\"verify\",\"reason\":\"done\"}\n<!-- /LOOP_STATUS -->'
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-fake","model":"claude-fake-1"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$E"'"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":2}}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"'"$E"'","num_turns":1,"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'
"#;

struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        script::write_script(&root.join("bin/claude"), FAKE_CLAUDE);
        Self { _dir: dir, root }
    }

    fn flywheel_home(&self) -> PathBuf {
        self.root.join("fwhome")
    }

    fn xdg_state(&self) -> PathBuf {
        self.root.join("xdg-state")
    }

    fn projects(&self) -> Vec<String> {
        let mut ids: Vec<String> = std::fs::read_dir(self.flywheel_home().join("projects"))
            .map(|entries| {
                entries
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    fn meta(&self, id: &str) -> serde_json::Value {
        let path = self
            .flywheel_home()
            .join("projects")
            .join(id)
            .join("meta.json");
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    fn fw(&self, cwd: &Path, args: &[&str]) -> Output {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![self.root.join("bin")];
        paths.extend(std::env::split_paths(&path));
        Command::new(env!("CARGO_BIN_EXE_fw"))
            .args(args)
            .current_dir(cwd)
            .env("FLYWHEEL_HOME", self.flywheel_home())
            .env("HOME", self.root.join("home"))
            .env("XDG_STATE_HOME", self.xdg_state())
            .env("PATH", std::env::join_paths(paths).unwrap())
            .env("CLAUDE_CONFIG_DIR", self.root.join("claude-config"))
            .env_remove("FLYWHEEL_PG_DSN")
            .env_remove("DATABASE_URL")
            .env_remove("FW_HUB_TOKEN")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.fw(cwd, args);
        assert!(
            output.status.success(),
            "fw {args:?} exited {:?}\nstdout: {}\nstderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn repo(&self, name: &str) -> PathBuf {
        let repo = self.root.join(name);
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "home@example.invalid"]);
        git(&repo, &["config", "user.name", "home test"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", "init"]);
        repo
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn stored_id(repo: &Path) -> String {
    git(repo, &["config", "--get", "flywheel.projectid"])
}

fn is_lowercase_uuid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && id
            .chars()
            .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn tree(repo: &Path) -> (Vec<String>, String) {
    let mut entries: Vec<String> = std::fs::read_dir(repo)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    (
        entries,
        git(
            repo,
            &[
                "status",
                "--porcelain",
                "--ignored",
                "--untracked-files=all",
            ],
        ),
    )
}

#[test]
fn a_fresh_repo_gets_one_project_and_nothing_in_its_tree() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    let before = tree(&repo);

    let out = sandbox.ok(&repo, &["status", "--json"]);
    let snapshot: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(snapshot, serde_json::json!([]));

    let projects = sandbox.projects();
    assert_eq!(projects.len(), 1, "{projects:?}");
    let id = stored_id(&repo);
    assert!(is_lowercase_uuid(&id), "{id}");
    assert_eq!(projects[0], id);
    let meta = sandbox.meta(&id);
    assert_eq!(meta["id"], id.as_str());
    assert_eq!(meta["path"], repo.to_str().unwrap());
    assert_eq!(
        meta["git_common_dir"],
        repo.join(".git").canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(meta["remote"], serde_json::Value::Null);
    assert!(meta["first_seen"].is_string() && meta["last_seen"].is_string());
    assert!(
        sandbox
            .flywheel_home()
            .join("projects")
            .join(&id)
            .join("flywheel.sqlite")
            .is_file()
    );
    assert_eq!(tree(&repo), before, "the repo tree changed");

    for verb in [
        &["status"][..],
        &["history", "--json"],
        &["live"],
        &["validate"],
        &["recover"],
        &["archive"],
        &["--json"],
    ] {
        sandbox.ok(&repo, verb);
    }
    let sub = repo.join("src").join("deep");
    std::fs::create_dir_all(&sub).unwrap();
    sandbox.ok(&sub, &["status", "--json"]);
    std::fs::remove_dir_all(repo.join("src")).unwrap();
    assert_eq!(sandbox.projects(), vec![id]);
    assert_eq!(tree(&repo), before, "the repo tree changed");
    assert!(!sandbox.xdg_state().exists());
}

#[test]
fn the_hub_keeps_its_state_under_the_flywheel_home() {
    let sandbox = Sandbox::new();
    let token = sandbox.ok(&sandbox.root, &["hub", "token"]);
    assert!(!token.trim().is_empty());
    assert!(sandbox.flywheel_home().join("hub").join("token").is_file());
    assert!(!sandbox.xdg_state().exists());
    assert!(!sandbox.root.join("home/.local").exists());
}

#[test]
fn a_legacy_hub_state_dir_gets_a_one_time_move_notice() {
    use std::io::{BufRead, BufReader};
    let sandbox = Sandbox::new();
    let legacy = sandbox.xdg_state().join("flywheel/hub");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("token"), "old-token\n").unwrap();
    let new = sandbox.flywheel_home().join("hub");
    let mv = format!("mv {} {}", legacy.display(), new.display());

    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut serve = Command::new(env!("CARGO_BIN_EXE_fw"))
        .args(["hub", "serve", "--port", "0"])
        .current_dir(&sandbox.root)
        .env("FLYWHEEL_HOME", sandbox.flywheel_home())
        .env("HOME", sandbox.root.join("home"))
        .env("XDG_STATE_HOME", sandbox.xdg_state())
        .env("PATH", path)
        .env("SHELL", "/bin/sh")
        .env_remove("FW_HUB_TOKEN")
        .env_remove("INVOCATION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(serve.stderr.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    let _ = serve.kill();
    let _ = serve.wait();
    assert!(first.starts_with("fw hub: notice: "), "{first}");
    assert!(first.contains(&mv), "{first}");
    assert_eq!(
        std::fs::read_to_string(legacy.join("token")).unwrap(),
        "old-token\n"
    );

    let _ = std::fs::remove_dir_all(&new);
    let started = sandbox.fw(&sandbox.root, &["hub", "start", "--port", "0"]);
    let stderr = String::from_utf8_lossy(&started.stderr).into_owned();
    assert!(started.status.success(), "{stderr}");
    let stopped = sandbox.fw(
        &sandbox.root,
        &["hub", "stop", "--force", "--timeout", "10"],
    );
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(stderr.matches("fw hub: notice: ").count(), 1, "{stderr}");
    assert!(stderr.contains(&mv), "{stderr}");
    let again = sandbox.fw(&sandbox.root, &["hub", "start", "--port", "0"]);
    let _ = sandbox.fw(
        &sandbox.root,
        &["hub", "stop", "--force", "--timeout", "10"],
    );
    assert!(again.status.success(), "{again:?}");
    assert!(
        !String::from_utf8_lossy(&again.stderr).contains("notice"),
        "{again:?}"
    );
    assert_eq!(
        std::fs::read_to_string(legacy.join("token")).unwrap(),
        "old-token\n"
    );
    assert!(new.join("token").is_file());
}

#[test]
fn linked_worktrees_share_and_moves_keep_and_copies_mint() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    sandbox.ok(&repo, &["status", "--json"]);
    let id = stored_id(&repo);

    let linked = sandbox.root.join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );
    sandbox.ok(&linked, &["status", "--json"]);
    assert_eq!(stored_id(&linked), id);
    assert_eq!(sandbox.projects(), vec![id.clone()]);
    git(&repo, &["worktree", "remove", linked.to_str().unwrap()]);

    let moved = sandbox.root.join("moved");
    std::fs::rename(&repo, &moved).unwrap();
    sandbox.ok(&moved, &["status", "--json"]);
    assert_eq!(stored_id(&moved), id);
    assert_eq!(sandbox.meta(&id)["path"], moved.to_str().unwrap());
    assert_eq!(sandbox.projects(), vec![id.clone()]);

    let copy = sandbox.root.join("copy");
    let status = Command::new("cp")
        .arg("-a")
        .arg(&moved)
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    sandbox.ok(&copy, &["status", "--json"]);
    let copy_id = stored_id(&copy);
    assert_ne!(copy_id, id);
    assert!(is_lowercase_uuid(&copy_id));
    assert_eq!(stored_id(&moved), id);
    assert_eq!(sandbox.meta(&copy_id)["path"], copy.to_str().unwrap());
    assert_eq!(sandbox.meta(&id)["path"], moved.to_str().unwrap());
    sandbox.ok(&moved, &["status", "--json"]);
    assert_eq!(stored_id(&moved), id);
    assert_eq!(sandbox.projects().len(), 2);

    let listed: serde_json::Value =
        serde_json::from_str(&sandbox.ok(&sandbox.root, &["project", "ls", "--json"])).unwrap();
    let mut rows: Vec<(String, String)> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_owned(),
                r["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    rows.sort();
    let mut expected = vec![
        (id.clone(), moved.to_str().unwrap().to_owned()),
        (copy_id.clone(), copy.to_str().unwrap().to_owned()),
    ];
    expected.sort();
    assert_eq!(rows, expected);

    std::fs::remove_dir_all(&copy).unwrap();
    let pruned = sandbox.ok(&sandbox.root, &["project", "prune"]);
    assert!(pruned.contains(&format!("removed {copy_id}")), "{pruned}");
    assert_eq!(sandbox.projects(), vec![id.clone()]);

    git(&moved, &["config", "--unset", "flywheel.projectid"]);
    let relinked = sandbox.ok(&moved, &["project", "relink"]);
    assert!(relinked.contains(&id), "{relinked}");
    assert_eq!(stored_id(&moved), id);
    let dir = sandbox.flywheel_home().join("projects").join(&id);
    sandbox.ok(&moved, &["project", "relink", dir.to_str().unwrap()]);
    assert_eq!(stored_id(&moved), id);
}

#[test]
fn a_non_git_dir_is_refused_naming_git() {
    let sandbox = Sandbox::new();
    let plain = sandbox.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    for verb in [
        &["status", "--json"][..],
        &["history"],
        &["--json"],
        &["say", "run-1", "hi"],
        &["worker", "--once"],
        &["project", "relink"],
    ] {
        let output = sandbox.fw(&plain, verb);
        assert_ne!(output.status.code(), Some(0), "fw {verb:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("git"), "fw {verb:?}: {stderr}");
    }
    assert!(sandbox.projects().is_empty());
    assert_eq!(std::fs::read_dir(&plain).unwrap().count(), 0);
}

#[test]
fn audit_outside_a_git_repo_refuses_unless_db_names_the_store() {
    let sandbox = Sandbox::new();
    let plain = sandbox.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let refused = |output: &Output| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains("not inside a git repository"), "{stderr}");
    };

    refused(&sandbox.fw(&plain, &["audit", "run-ghost"]));
    assert!(!plain.join("flywheel.db").exists());

    let db = plain.join("custom").join("store.sqlite");
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    flywheel_core::store_sqlite::SqliteStore::open(&db).unwrap();
    std::fs::write(
        plain.join("flywheel.toml"),
        "[source]\nkind = \"directory\"\n[paths]\ndb = \"custom/store.sqlite\"\n",
    )
    .unwrap();
    refused(&sandbox.fw(&plain, &["audit", "run-ghost"]));

    let output = sandbox.fw(
        &plain,
        &["audit", "--db", "custom/store.sqlite", "run-ghost"],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "no records for run_id run-ghost\n"
    );
    assert!(!plain.join("flywheel.db").exists());
    assert!(sandbox.projects().is_empty());
}

#[test]
fn worker_once_keeps_every_artifact_in_the_home_and_refuses_bad_flags_first() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    let porcelain = || git(&repo, &["status", "--porcelain", "--ignored"]);
    let before = porcelain();
    let stderr = |output: &Output| String::from_utf8_lossy(&output.stderr).into_owned();

    let output = sandbox.fw(&repo, &["worker", "--concurrency", "0", "--once"]);
    assert_ne!(output.status.code(), Some(0));
    assert!(
        stderr(&output).contains("flywheel worker: policy error: ")
            && stderr(&output).contains("concurrency"),
        "{}",
        stderr(&output)
    );
    let [id] = sandbox.projects().try_into().unwrap();
    let project = sandbox.flywheel_home().join("projects").join(&id);
    assert!(!project.join("flywheel.sqlite").exists());

    let output = sandbox.fw(&repo, &["worker", "--once", "--source", "github"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("--source github needs --repo OWNER/NAME"));
    let output = sandbox.fw(&repo, &["worker", "--once", "--sandbox", "container"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("needs --image IMAGE"));

    sandbox.ok(&repo, &["worker", "--once", "--heartbeat", "0"]);
    assert!(project.join("flywheel.sqlite").exists());
    assert!(project.join("worktrees").is_dir());
    assert!(project.join("tasks").join("active").is_dir());
    assert_eq!(porcelain(), before, "the worker wrote into the repo tree");

    let plain = sandbox.root.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let output = sandbox.fw(&plain, &["worker", "--once"]);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stderr(&output).contains("ERROR: not inside a git repository."));
}

#[test]
fn a_worker_drains_a_home_project_and_lands_the_work() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    sandbox.ok(&repo, &["status", "--json"]);
    let id = stored_id(&repo);
    let project = sandbox.flywheel_home().join("projects").join(&id);
    let phase = project.join("tasks/active/01-home");
    std::fs::create_dir_all(&phase).unwrap();
    let task = serde_json::json!({
        "id": "alpha",
        "goal": "Goal alpha.",
        "graders": [{"type": "command", "name": "unit", "run": "test -f work-alpha.txt"}],
    });
    std::fs::write(phase.join("alpha.json"), task.to_string()).unwrap();

    let status = sandbox.ok(&repo, &["status"]);
    assert!(status.contains("01-home/alpha"), "{status}");

    let output = sandbox.fw(
        &repo,
        &[
            "worker",
            "--once",
            "--heartbeat",
            "0",
            "--poll-interval",
            "1",
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains(project.to_str().unwrap()), "{stderr}");

    let log = git(&repo, &["log", "--format=%s", "main"]);
    assert!(log.lines().any(|s| s == "work alpha"), "{log}");
    assert!(repo.join("work-alpha.txt").is_file());
    assert!(!repo.join(".flywheel").exists());
    assert!(project.join("flywheel.sqlite").is_file());
    let history = sandbox.ok(&repo, &["history"]);
    assert!(history.contains("alpha"), "{history}");
    assert!(project.join("tasks/archive/01-home/alpha.json").is_file());
}

#[test]
fn project_help_lists_the_subcommands() {
    let sandbox = Sandbox::new();
    let help = sandbox.ok(&sandbox.root, &["project", "--help"]);
    for sub in ["ls", "prune", "relink", "path"] {
        assert!(help.contains(sub), "{help}");
    }
    let usage = sandbox.ok(&sandbox.root, &["--help"]);
    assert!(usage.contains("project ls"), "{usage}");
    assert!(usage.contains("project path"), "{usage}");
    assert!(usage.contains("spec export DIR"), "{usage}");
    let spec = sandbox.ok(&sandbox.root, &["spec", "--help"]);
    assert!(
        spec.contains("export DIR") && spec.contains("--force"),
        "{spec}"
    );
}

#[test]
fn project_path_names_the_cwd_projects_dirs_and_writes_nothing_in_the_tree() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    let before = tree(&repo);
    let root = sandbox.ok(&repo, &["project", "path"]);
    let id = stored_id(&repo);
    let project = sandbox.flywheel_home().join("projects").join(&id);
    assert_eq!(root.trim(), project.to_str().unwrap());
    assert_eq!(
        sandbox.ok(&repo, &["project", "path", "--root"]),
        format!("{}\n", project.display())
    );
    for (flag, sub) in [
        ("--specs", "specs"),
        ("--tasks", "tasks"),
        ("--logs", "logs"),
        ("--worktrees", "worktrees"),
        ("--held-out", "held-out"),
    ] {
        let out = sandbox.ok(&repo, &["project", "path", flag]);
        assert_eq!(out, format!("{}\n", project.join(sub).display()), "{flag}");
        assert!(project.join(sub).is_dir(), "{flag} not created");
    }
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    assert_eq!(
        sandbox.ok(&sub, &["project", "path", "--specs"]).trim(),
        project.join("specs").to_str().unwrap()
    );
    std::fs::remove_dir_all(&sub).unwrap();
    let linked = sandbox.root.join("linked");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "side",
            linked.to_str().unwrap(),
        ],
    );
    assert_eq!(
        sandbox.ok(&linked, &["project", "path", "--specs"]).trim(),
        project.join("specs").to_str().unwrap()
    );
    git(
        &repo,
        &["worktree", "remove", "--force", linked.to_str().unwrap()],
    );
    assert_eq!(sandbox.projects(), vec![id]);
    assert_eq!(tree(&repo), before, "the repo tree changed");

    let output = sandbox.fw(&repo, &["project", "path", "--db"]);
    assert_eq!(output.status.code(), Some(2));
    let outside = sandbox.root.join("plain");
    std::fs::create_dir_all(&outside).unwrap();
    let output = sandbox.fw(&outside, &["project", "path"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("git"));
}

#[test]
fn spec_export_reproduces_the_central_specs_byte_for_byte() {
    let sandbox = Sandbox::new();
    let repo = sandbox.repo("repo");
    let before = tree(&repo);
    let specs = PathBuf::from(sandbox.ok(&repo, &["project", "path", "--specs"]).trim());
    let id = stored_id(&repo);
    assert_eq!(
        specs,
        sandbox
            .flywheel_home()
            .join("projects")
            .join(&id)
            .join("specs")
    );
    assert_eq!(
        sandbox.ok(&repo, &["spec", "ls"]).trim(),
        format!("(no specs in {})", specs.display())
    );
    let probe: &[u8] = b"# Feature: probe\n\nbytes \x00\xff\r\n";
    std::fs::write(specs.join("00001-FEATURE-probe.md"), probe).unwrap();
    std::fs::create_dir_all(specs.join("archive")).unwrap();
    std::fs::write(specs.join("archive/00000-FEATURE-old.md"), "old\n").unwrap();

    let listed: serde_json::Value =
        serde_json::from_str(&sandbox.ok(&repo, &["spec", "ls", "--json"])).unwrap();
    assert_eq!(
        listed,
        serde_json::json!([
            {"path": "00001-FEATURE-probe.md", "archived": false},
            {"path": "archive/00000-FEATURE-old.md", "archived": true},
        ])
    );

    let output = sandbox.fw(&repo, &["spec", "export", "../exported"]);
    assert!(output.status.success(), "{output:?}");
    let exported = sandbox.root.join("exported");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!(
            "wrote {}",
            exported.join("00001-FEATURE-probe.md").display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("2 written, 0 unchanged"), "{stdout}");
    assert_eq!(
        std::fs::read(exported.join("00001-FEATURE-probe.md")).unwrap(),
        probe
    );
    assert_eq!(
        std::fs::read(exported.join("archive/00000-FEATURE-old.md")).unwrap(),
        b"old\n"
    );

    std::fs::write(exported.join("00001-FEATURE-probe.md"), "edited\n").unwrap();
    let output = sandbox.fw(&repo, &["spec", "export", exported.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--force"), "{stderr}");
    assert_eq!(
        std::fs::read(exported.join("00001-FEATURE-probe.md")).unwrap(),
        b"edited\n"
    );
    let out = sandbox.ok(
        &repo,
        &["spec", "export", exported.to_str().unwrap(), "--force"],
    );
    assert!(out.contains("1 written, 1 unchanged"), "{out}");
    assert_eq!(
        std::fs::read(exported.join("00001-FEATURE-probe.md")).unwrap(),
        probe
    );

    assert_eq!(tree(&repo), before, "the repo tree changed");
}

type TrustedHooks = std::collections::BTreeMap<String, (String, Option<bool>)>;

fn trusted_by(cli_args: &[String]) -> Option<TrustedHooks> {
    let [flag, setting] = cli_args else {
        assert!(cli_args.is_empty(), "{cli_args:?}");
        return Some(TrustedHooks::new());
    };
    assert_eq!(flag, "-c");
    let doc: toml::Table = setting.parse().ok()?;
    let state = doc["hooks"]["state"].as_table()?;
    state
        .iter()
        .map(|(key, entry)| {
            let hash = entry["trusted_hash"].as_str()?.to_owned();
            let enabled = entry.get("enabled").and_then(toml::Value::as_bool);
            Some((key.clone(), (hash, enabled)))
        })
        .collect()
}

#[cfg(unix)]
#[test]
fn a_codex_login_is_probed_and_trusted_the_same_by_the_hub_and_the_worker() {
    use flywheel_hub::accounts::codex;
    use flywheel_orchestrator::{account, home::Home};
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let home = Home::at(&root);
    assert_eq!(account::CODEX_HOME_ENV, codex::HOME_ENV);
    assert_eq!(account::CODEX_OUTRANKING_ENV, codex::OUTRANKING_ENV);
    let login = home.codex_login_home("work");
    assert_eq!(login, codex::home(&home.hub_dir(), "work"));

    let real = root.join("real");
    std::fs::create_dir_all(&real).unwrap();
    let shared = root.join("shared");
    symlink(&real, &shared).unwrap();
    codex::add(&home.hub_dir(), "work", Some(&shared)).unwrap();

    let program = root.join("codex");
    let here = format!("[ \"$CODEX_HOME\" = '{}' ]", login.display());
    for (status, signed_out) in [
        ("exit 0", false),
        ("echo 'Not logged in' >&2; exit 1", true),
        ("exit 2", false),
        ("kill -9 $$", false),
        (here.as_str(), false),
    ] {
        crate::script::write_script(&program, &format!("#!/bin/sh\n{status}\n"));
        let hub = codex::sign_in_at(&program, &login) == codex::SignIn::Out;
        let worker = account::resolve_codex_login(&home, "work", &program);
        assert_eq!(hub, signed_out, "{status}");
        assert_eq!(worker.is_err(), signed_out, "{status}: {worker:?}");
    }

    crate::script::write_script(&program, "#!/bin/sh\nexit 0\n");
    let (real, link) = (real.display(), shared.display());
    for (trusted, config) in [
        (0, String::new()),
        (0, "model = [broken".to_owned()),
        (0, "[hooks]\nstate = 3\n".to_owned()),
        (0, "[hooks.state]\n".to_owned()),
        (
            3,
            format!(
                "[hooks.state.\"{link}/hooks.json:stop:0:0\"]\ntrusted_hash = \"sha256:aa\"\n\
                 [hooks.state.\"{real}/config.toml:stop:0:1\"]\ntrusted_hash = 'b\"b'\n\
                 enabled = false\n\
                 [hooks.state.\"{real}/hooks.json:stop:0:2\"]\ntrusted_hash = \"cc\"\n\
                 enabled = true\n\
                 [hooks.state.\"{real}/hooks.json:stop:0:3\"]\nenabled = true\n\
                 [hooks.state.\"{real}/hooks.json.bak:stop:0:4\"]\ntrusted_hash = \"dd\"\n\
                 [hooks.state.\"/repo/.codex/hooks.json:stop:0:5\"]\ntrusted_hash = \"ee\"\n"
            ),
        ),
    ] {
        std::fs::write(shared.join("config.toml"), &config).unwrap();
        let worker = account::resolve_codex_login(&home, "work", &program).unwrap();
        let hub = codex::launch(&home.hub_dir(), "work", Some(&shared)).unwrap();
        assert_eq!(
            trusted_by(&worker.cli_args).as_ref(),
            Some(&hub.trusted_hooks),
            "{config}"
        );
        assert_eq!(hub.trusted_hooks.len(), trusted, "{config}");
    }
}

#[test]
fn account_token_path_is_the_hub_accounts_file() {
    use flywheel_hub::accounts;
    use flywheel_orchestrator::{account, home::Home};

    let dir = tempfile::tempdir().unwrap();
    let home = Home::at(dir.path());
    assert_eq!(home.hub_dir(), dir.path().join("hub"));
    assert_eq!(
        home.account_token_path("work"),
        home.hub_dir().join(accounts::DIR).join("work.token")
    );
    assert_eq!(
        home.claude_accounts_dir(),
        home.hub_dir().join(accounts::DIR)
    );
    assert_eq!(account::TOKEN_ENV, accounts::TOKEN_ENV);
    assert_eq!(account::OUTRANKING_ENV, accounts::OUTRANKING_ENV);
    assert_eq!(account::MAX_NAME_CHARS, accounts::MAX_NAME_CHARS);
    let forty = "a".repeat(40);
    let forty_one = "a".repeat(41);
    for name in [
        "work",
        "a",
        "0x",
        "per_sonal-2",
        "",
        "../x",
        "x/y",
        "Work",
        "-x",
        "_x",
        "a b",
        "..",
        "é",
        &forty,
        &forty_one,
    ] {
        assert_eq!(
            account::validate_name(name).is_ok(),
            accounts::validate_name(name).is_ok(),
            "{name:?}"
        );
    }

    accounts::add(&home.hub_dir(), "work", "sk-ant-oat01-pin", false).unwrap();
    assert!(home.account_token_path("work").is_file());
    let credential = account::resolve_credential(&home, "work").unwrap();
    assert_eq!(credential.value().unwrap(), "sk-ant-oat01-pin");
    assert_eq!(
        credential.value().unwrap(),
        accounts::token(&home.hub_dir(), "work").unwrap()
    );
}
