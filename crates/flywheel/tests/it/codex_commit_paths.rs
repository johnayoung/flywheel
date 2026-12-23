use flywheel_agents::codex::commit_access as worker;
use flywheel_hub::agent::codex::commit_access as hub;
use std::path::Path;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> std::io::Result<()> {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@flywheel.invalid"])
        .args(args)
        .current_dir(cwd)
        .output()?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn hub_sessions_and_workers_open_the_same_paths_and_refuse_the_same_repos() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let worktree = dir.path().join("wt");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]).unwrap();
    git(&repo, &["commit", "-q", "--allow-empty", "-m", "base"]).unwrap();
    let path = worktree.to_str().unwrap();
    git(&repo, &["worktree", "add", "-q", "-b", "codex/t1", path]).unwrap();

    assert_eq!(worker::PROFILE, hub::PROFILE);
    let theirs = worker::profile(&worktree, "codex/t1", &[])
        .unwrap()
        .unwrap();
    let ours = hub::access(&worktree, "codex/t1").unwrap();
    assert_eq!(theirs["filesystem"], serde_json::json!(ours));

    std::os::unix::fs::symlink(repo.join(".git/hooks"), repo.join(".git/refs/heads/linked"))
        .unwrap();
    let refused = |branch: &str| {
        worker::profile(&worktree, branch, &[]).unwrap_err();
        hub::access(&worktree, branch).unwrap_err();
    };
    for branch in [
        "solo",
        "",
        "a/../../hooks/x",
        "/etc/x",
        "a/.b/c",
        "linked/t1",
    ] {
        refused(branch);
    }
    std::fs::create_dir(repo.join(".git/reftable")).unwrap();
    refused("codex/t1");
}
