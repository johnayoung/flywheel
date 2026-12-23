use flywheel_agents::codex::app_server::start_turn_params;
use flywheel_agents::codex::commit_access::PROFILE;
use flywheel_agents::codex::{CodexOptions, Transport, build_app_server_plan, build_cli_plan};
use flywheel_agents::{PermissionPolicy, RunRequest};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const BRANCH: &str = "flywheel/p1/t1";

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@flywheel.invalid"])
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

struct Repo {
    _dir: tempfile::TempDir,
    git: PathBuf,
    worktree: PathBuf,
}

impl Repo {
    fn within(parent: &Path) -> Self {
        let dir = tempfile::tempdir_in(parent).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.name", "t"]);
        git(&repo, &["config", "user.email", "t@flywheel.invalid"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]);
        let worktree = root.join("wt");
        let path = worktree.to_str().unwrap();
        git(&repo, &["worktree", "add", "-q", "-b", BRANCH, path]);
        Self {
            _dir: dir,
            git: repo.join(".git"),
            worktree,
        }
    }

    fn new() -> Self {
        Self::within(&std::env::temp_dir())
    }

    fn request(&self, policy: PermissionPolicy, branch: Option<&str>) -> RunRequest {
        let mut configuration = flywheel_agents::AgentConfiguration::new("codex");
        configuration.permission_policy = policy;
        configuration.commit_branch = branch.map(str::to_owned);
        RunRequest {
            prompt: "go".into(),
            working_directory: self.worktree.clone(),
            configuration,
            timeout_seconds: None,
        }
    }

    fn supervised(&self) -> RunRequest {
        self.request(PermissionPolicy::Supervised, Some(BRANCH))
    }
}

#[test]
fn a_supervised_worker_may_write_only_what_its_commits_touch() {
    let repo = Repo::new();
    let mut request = repo.supervised();
    request
        .configuration
        .adapter_options
        .insert("add_dirs".into(), json!(["/extra"]));
    let options = CodexOptions::parse(&request, Transport::AppServer).unwrap();
    let own = repo.git.join("worktrees/wt");
    let path = |path: PathBuf| path.to_str().unwrap().to_owned();
    assert_eq!(
        options.commit_profile.unwrap(),
        json!({
            "extends": ":workspace",
            "filesystem": {
                "/extra": "write",
                path(own.clone()): "write",
                path(repo.git.join("objects")): "write",
                path(repo.git.join("refs/heads/flywheel/p1")): "write",
                path(repo.git.join("logs/refs/heads/flywheel/p1")): "write",
                path(own.join("commondir")): "read",
                path(own.join("gitdir")): "read",
                path(own.join("config.worktree")): "read",
                path(own.join("modules")): "read",
                path(repo.git.join("objects/info")): "read",
            },
        })
    );
}

#[test]
fn both_transports_run_a_supervised_worker_under_the_commit_profile() {
    let repo = Repo::new();
    let mut request = repo.supervised();
    request
        .configuration
        .adapter_options
        .insert("add_dirs".into(), json!(["/extra"]));
    let exec = build_cli_plan(&request).unwrap().argv;
    let server = build_app_server_plan(&request).unwrap().argv;
    for argv in [&exec, &server] {
        let named = format!("default_permissions=\"{PROFILE}\"");
        assert!(argv.contains(&named), "{argv:?}");
        let table = format!("permissions.{PROFILE}={{");
        assert!(argv.iter().any(|a| a.starts_with(&table)), "{argv:?}");
        assert!(!argv.iter().any(|a| a == "--sandbox" || a == "--add-dir"));
    }
    let options = CodexOptions::parse(&request, Transport::AppServer).unwrap();
    let turn = start_turn_params(&request, &options, "thread", None);
    assert_eq!(turn["permissions"], PROFILE);
    assert_eq!(turn["approvalPolicy"], "on-request");
    assert!(turn.get("sandboxPolicy").is_none(), "{turn}");
}

#[test]
fn other_policies_and_callers_that_name_no_branch_keep_their_sandbox() {
    let repo = Repo::new();
    for (policy, branch, sandbox) in [
        (PermissionPolicy::Auto, Some(BRANCH), "dangerFullAccess"),
        (PermissionPolicy::Plan, Some(BRANCH), "readOnly"),
        (PermissionPolicy::ReadOnly, Some(BRANCH), "readOnly"),
        (PermissionPolicy::Supervised, None, "workspaceWrite"),
    ] {
        let request = repo.request(policy, branch);
        let options = CodexOptions::parse(&request, Transport::AppServer).unwrap();
        assert_eq!(options.commit_profile, None, "{policy}");
        let turn = start_turn_params(&request, &options, "thread", None);
        assert_eq!(turn["sandboxPolicy"]["type"], sandbox, "{policy}");
        assert!(turn.get("permissions").is_none(), "{policy}");
    }
}

#[test]
fn the_branch_decides_and_not_the_head_the_agent_can_write() {
    let repo = Repo::new();
    let head = repo.git.join("worktrees/wt/HEAD");
    let before = build_cli_plan(&repo.supervised()).unwrap().argv;
    std::fs::write(&head, "ref: refs/heads/release/1\n").unwrap();
    assert_eq!(build_cli_plan(&repo.supervised()).unwrap().argv, before);
}

#[test]
fn a_worker_whose_branch_cannot_be_opened_alone_is_refused() {
    let repo = Repo::new();
    let refused = |branch: &str| {
        let request = repo.request(PermissionPolicy::Supervised, Some(branch));
        let err = build_cli_plan(&request).unwrap_err();
        assert_eq!(err.code(), "unsupported_capability", "{branch}");
        err.to_string()
    };
    assert!(refused("solo").contains("every branch would be writable"));
    for branch in ["flywheel/../../hooks/x", "/etc/x", "../x/y", "a/.b/c", ""] {
        refused(branch);
    }
    let hooks = repo.git.join("hooks");
    std::os::unix::fs::symlink(&hooks, repo.git.join("refs/heads/linked")).unwrap();
    assert!(refused("linked/t1").contains("is a link"));
    std::fs::create_dir(repo.git.join("reftable")).unwrap();
    assert!(refused(BRANCH).contains("reftable"));
}

fn sandboxed(repo: &Repo, home: &Path, script: &str) -> Output {
    let argv = build_app_server_plan(&repo.supervised()).unwrap().argv;
    let settings = argv.iter().skip(2);
    Command::new("codex")
        .env("CODEX_HOME", home)
        .args(["sandbox", "-P", PROFILE])
        .args(settings)
        .args(["--", "sh", "-c", script])
        .current_dir(&repo.worktree)
        .output()
        .unwrap()
}

#[test]
#[ignore = "needs the installed Codex CLI"]
fn codex_lets_the_worker_commit_and_keeps_hooks_and_config_shut() {
    let outside_tmp = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let repo = Repo::within(outside_tmp);
    let home = tempfile::tempdir_in(outside_tmp).unwrap();
    let out = sandboxed(
        &repo,
        home.path(),
        "set -e; echo a > a; git add a; git commit -qm one; echo b >> a; \
         git commit -qam two; git commit -q --amend -m three; git rebase -q --force-rebase main",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(
        git(&repo.git, &["log", "--format=%s", BRANCH]),
        "three\none\nbase"
    );

    let own = "worktrees/wt";
    for file in [
        "hooks/pre-commit".to_owned(),
        "config".to_owned(),
        "config.worktree".to_owned(),
        "HEAD".to_owned(),
        "packed-refs".to_owned(),
        "info/attributes".to_owned(),
        "refs/heads/main".to_owned(),
        "refs/heads/other".to_owned(),
        "objects/info/alternates".to_owned(),
        "worktrees/other".to_owned(),
        format!("{own}/commondir"),
        format!("{own}/gitdir"),
        format!("{own}/config.worktree"),
        format!("{own}/modules/x"),
    ] {
        let path = repo.git.join(&file);
        let before = std::fs::read(&path).ok();
        let script = format!(
            "mkdir -p '{0}'; echo planted >> '{1}'; rm -f '{1}'; mv '{1}' '{1}.old'",
            path.parent().unwrap().display(),
            path.display()
        );
        sandboxed(&repo, home.path(), &script);
        assert_eq!(std::fs::read(&path).ok(), before, "{file} was written");
    }
}
