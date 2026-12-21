use super::*;
use crate::util::Canonical;
use std::collections::BTreeMap;

const DAY: u64 = 86_400;

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn fixture(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo.canonical().unwrap()
}

fn age(path: &Path, secs: u64) {
    let when = SystemTime::from(chrono::Utc::now()) - Duration::from_secs(secs);
    let mut stack = vec![path.to_path_buf()];
    while let Some(at) = stack.pop() {
        if !at.exists() {
            continue;
        }
        if at.is_dir() {
            stack.extend(std::fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()));
        }
        std::fs::File::open(&at)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }
}

fn worktree(repo: &Path, name: &str, commit: bool) -> PathBuf {
    let path = repo.parent().unwrap().join("repo.worktrees").join(name);
    git(
        repo,
        &["worktree", "add", "-q", "-b", name, path.to_str().unwrap()],
    );
    if commit {
        std::fs::write(path.join(format!("{name}.txt")), name).unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-q", "-m", name]);
    }
    std::fs::create_dir_all(path.join("target/debug")).unwrap();
    std::fs::write(path.join("target/debug/out"), b"build output").unwrap();
    path.canonical().unwrap()
}

fn idle(path: &Path, secs: u64) {
    age(path, secs);
    let admin = git_dir(path).unwrap();
    age(&admin.join("HEAD"), secs);
    age(&admin.join("logs"), secs);
}

struct Fleet {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    state: PathBuf,
    merged: PathBuf,
    on_integration: PathBuf,
    dirty: PathBuf,
    untracked: PathBuf,
    unmerged: PathBuf,
    squashed: PathBuf,
    detached: PathBuf,
    in_session: PathBuf,
    kept: PathBuf,
    fresh: PathBuf,
}

fn fleet() -> Fleet {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonical().unwrap();
    let repo = fixture(&root);
    let merged = worktree(&repo, "merged", true);
    git(&repo, &["merge", "-q", "--ff-only", "merged"]);
    git(&repo, &["branch", "-q", "integration"]);
    let on_integration = worktree(&repo, "on-integration", true);
    git(&repo, &["checkout", "-q", "integration"]);
    git(&repo, &["merge", "-q", "--ff-only", "on-integration"]);
    git(&repo, &["checkout", "-q", "main"]);
    let dirty = worktree(&repo, "dirty", false);
    std::fs::write(dirty.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    let untracked = worktree(&repo, "untracked", false);
    std::fs::write(untracked.join("notes.md"), "keep me").unwrap();
    let unmerged = worktree(&repo, "unmerged", true);
    let squashed = worktree(&repo, "squashed", true);
    git(&repo, &["merge", "-q", "--squash", "squashed"]);
    git(&repo, &["commit", "-q", "-m", "squash-merge squashed"]);
    let detached = worktree(&repo, "detached", false);
    git(&detached, &["checkout", "-q", "--detach"]);
    let in_session = worktree(&repo, "in-session", false);
    let kept = worktree(&repo, "kept", false);
    std::fs::write(kept.join(super::super::KEEP_FILE), "").unwrap();
    let fresh = worktree(&repo, "fresh", false);
    for wt in [
        &merged,
        &on_integration,
        &dirty,
        &untracked,
        &unmerged,
        &squashed,
        &detached,
        &in_session,
        &kept,
    ] {
        idle(wt, 3 * DAY);
    }
    std::fs::write(merged.join("target/debug/out"), b"rebuilt just now").unwrap();
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    Fleet {
        _dir: dir,
        repo,
        state,
        merged,
        on_integration,
        dirty,
        untracked,
        unmerged,
        squashed,
        detached,
        in_session,
        kept,
        fresh,
    }
}

fn look(f: &Fleet) -> Reap {
    let in_session = f.in_session.clone();
    let integration = f.on_integration.clone();
    let sessions = move |dir: &Path| {
        in_session
            .starts_with(dir)
            .then(|| "session worker-1 (s1)".to_owned())
    };
    let bases = move |path: &Path| (path == integration).then(|| "integration".to_owned());
    survey(&Survey {
        repos: std::slice::from_ref(&f.repo),
        bases: &bases,
        sessions: &sessions,
        idle: Duration::from_secs(DAY),
        now: Utc::now(),
    })
}

#[test]
fn only_clean_merged_unused_idle_worktrees_are_candidates_and_each_other_says_why() {
    let f = fleet();
    let reap = look(&f);
    assert!(reap.errors.is_empty(), "{:?}", reap.errors);
    let candidates: Vec<(&Path, &str)> = reap
        .candidates
        .iter()
        .map(|c| (c.worktree.path.as_path(), c.worktree.base.as_str()))
        .collect();
    let mut want = vec![
        (f.merged.as_path(), "main"),
        (f.on_integration.as_path(), "integration"),
    ];
    want.sort();
    let mut got = candidates.clone();
    got.sort();
    assert_eq!(got, want, "{reap:#?}");
    let kept: BTreeMap<PathBuf, (Reason, String)> = reap
        .kept
        .iter()
        .map(|k| (k.path.clone(), (k.reason, k.detail.clone())))
        .collect();
    let expect = [
        (&f.dirty, Reason::Dirty, "1 uncommitted change(s)"),
        (&f.untracked, Reason::Dirty, "1 untracked path(s)"),
        (
            &f.unmerged,
            Reason::Unmerged,
            "branch unmerged not merged into main (1 commit it lacks)",
        ),
        (
            &f.squashed,
            Reason::Unmerged,
            "branch squashed not merged into main (1 commit squashed or rebased in",
        ),
        (&f.detached, Reason::Detached, "detached HEAD"),
        (&f.in_session, Reason::Session, "session worker-1"),
        (&f.kept, Reason::KeepMarker, ".fw-keep-build"),
        (&f.fresh, Reason::Fresh, "goes after 1d idle"),
    ];
    assert_eq!(kept.len(), expect.len(), "{kept:#?}");
    for (path, reason, says) in expect {
        let (got, detail) = &kept[path];
        assert_eq!(*got, reason, "{}: {detail}", path.display());
        assert!(detail.contains(says), "{}: {detail}", path.display());
    }
}

#[test]
fn a_run_removes_the_candidates_through_the_close_path_and_nothing_else() {
    let f = fleet();
    let mut reap = look(&f);
    let mut told = Vec::new();
    let none = |_: &Path| None;
    execute(&mut reap, &f.state, &none, &mut |gone| {
        told.push(gone.worktree.path.clone());
    });
    assert!(reap.skipped.is_empty(), "{:?}", reap.skipped);
    told.sort();
    let mut want = vec![f.merged.clone(), f.on_integration.clone()];
    want.sort();
    assert_eq!(told, want);
    for gone in &reap.removed {
        assert!(!gone.worktree.path.exists());
        assert!(gone.branch_deleted, "{gone:?}");
        assert!(gone.idle_secs >= 2 * DAY, "{gone:?}");
        assert!(!branch_exists(&f.repo, &gone.worktree.branch));
    }
    for still in [
        &f.dirty,
        &f.untracked,
        &f.unmerged,
        &f.squashed,
        &f.detached,
        &f.in_session,
        &f.kept,
        &f.fresh,
    ] {
        assert!(still.exists(), "{}", still.display());
    }
    assert!(f.untracked.join("notes.md").exists());
    assert!(branch_exists(&f.repo, "unmerged"));
    assert!(branch_exists(&f.repo, "squashed"));
    assert!(branch_exists(&f.repo, "detached"));
}

#[test]
fn the_check_before_removing_keeps_one_a_session_took_since_the_survey() {
    let f = fleet();
    let mut reap = look(&f);
    let merged = f.merged.clone();
    let took = move |dir: &Path| {
        merged
            .starts_with(dir)
            .then(|| "session late (s9)".to_owned())
    };
    execute(&mut reap, &f.state, &took, &mut |_| {});
    assert!(f.merged.exists());
    assert_eq!(reap.skipped.len(), 1, "{:?}", reap.skipped);
    assert_eq!(reap.skipped[0].reason, Reason::Session);
    assert!(!f.on_integration.exists());
}
