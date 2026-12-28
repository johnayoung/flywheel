use super::*;
use crate::util::Canonical;
use std::cell::RefCell;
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
    let bases = move |path: &Path, _: &str, _: &Link| {
        (path == integration).then(|| "integration".to_owned())
    };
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

fn branch_exists(repo: &Path, branch: &str) -> bool {
    crate::git::git_answer(
        repo,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .is_ok_and(|(yes, _)| yes)
}

fn tip(dir: &Path) -> String {
    crate::git::git_answer(dir, &["rev-parse", "HEAD"])
        .unwrap()
        .1
        .trim()
        .to_owned()
}

fn around(repo: &Path, bases: &dyn Fn(&Path) -> Option<String>) -> Reap {
    let none = |_: &Path| None;
    survey(&Survey {
        repos: std::slice::from_ref(&repo.to_path_buf()),
        bases: &|path, _, _| bases(path),
        sessions: &none,
        idle: Duration::from_secs(DAY),
        now: Utc::now(),
    })
}

fn kept_as(reap: &Reap, path: &Path) -> (Reason, String) {
    reap.kept
        .iter()
        .find(|k| k.path == path)
        .map(|k| (k.reason, k.detail.clone()))
        .unwrap_or_else(|| panic!("{} not kept: {reap:#?}", path.display()))
}

fn merged_idle(repo: &Path, name: &str) -> PathBuf {
    let path = worktree(repo, name, true);
    git(repo, &["merge", "-q", "--ff-only", name]);
    path
}

#[test]
fn a_base_that_does_not_resolve_keeps_the_worktree_and_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let stacked = worktree(&repo, "stacked", true);
    git(&repo, &["branch", "-q", "backup", "stacked"]);
    idle(&stacked, 3 * DAY);
    let gone = |_: &Path| Some("gone-base".to_owned());
    let mut reap = around(&repo, &gone);
    assert!(reap.candidates.is_empty(), "{reap:#?}");
    let (reason, detail) = kept_as(&reap, &stacked);
    assert_eq!(reason, Reason::Uncertain);
    assert!(
        detail.contains("base gone-base does not resolve"),
        "{detail}"
    );

    let state = dir.path().join("state");
    reap.candidates.push(Reapable {
        link: Link::read(&stacked).unwrap(),
        worktree: WorktreeRef {
            link: None,
            repo: repo.clone(),
            path: stacked.clone(),
            branch: "stacked".into(),
            base: "gone-base".into(),
        },
        merged: Merged::Ancestor,
        head: tip(&stacked),
        newest: Utc::now(),
    });
    let none = |_: &Path| None;
    execute(&mut reap, &state, &none, &mut |_| {});
    assert!(reap.removed.is_empty(), "{reap:#?}");
    assert!(reap.skipped[0].detail.contains("does not resolve"));
    assert!(stacked.exists());
    assert!(branch_exists(&repo, "stacked"));
}

#[test]
fn the_close_removal_never_deletes_a_branch_that_is_not_an_ancestor_of_its_base() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let stacked = worktree(&repo, "stacked", true);
    git(&repo, &["branch", "-q", "backup", "stacked"]);
    std::fs::remove_dir_all(stacked.join("target")).unwrap();
    let w = WorktreeRef {
        link: None,
        repo: repo.clone(),
        path: stacked.clone(),
        branch: "stacked".into(),
        base: "gone-base".into(),
    };
    let state = dir.path().join("state");
    let done = crate::git::remove_keeping_work(&w, &state, &|| Ok(())).unwrap();
    assert!(!stacked.exists());
    assert!(!done.branch_deleted, "{done:?}");
    assert!(branch_exists(&repo, "stacked"));
}

#[test]
fn a_repo_with_no_default_branch_and_no_recorded_base_keeps_its_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let feat = merged_idle(&repo, "feat");
    git(&repo, &["checkout", "-q", "--detach"]);
    idle(&feat, 3 * DAY);
    let none = |_: &Path| None;
    let reap = around(&repo, &none);
    assert!(reap.candidates.is_empty(), "{reap:#?}");
    let (reason, detail) = kept_as(&reap, &feat);
    assert_eq!(reason, Reason::Uncertain);
    assert!(detail.contains("no default branch"), "{detail}");
}

struct Sleeper(std::process::Child);

impl Drop for Sleeper {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

fn sleep_in(dir: &Path) -> Sleeper {
    Sleeper(
        std::process::Command::new("sleep")
            .arg("600")
            .current_dir(dir)
            .spawn()
            .unwrap(),
    )
}

#[test]
fn a_process_working_in_a_worktree_keeps_it_at_survey_and_at_removal() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let early = merged_idle(&repo, "early");
    let late = merged_idle(&repo, "late");
    idle(&early, 3 * DAY);
    idle(&late, 3 * DAY);
    let _early = sleep_in(&early);
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert_eq!(kept_as(&reap, &early).0, Reason::Process, "{reap:#?}");
    assert_eq!(reap.candidates.len(), 1, "{reap:#?}");
    let _late = sleep_in(&late);
    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    assert!(reap.removed.is_empty(), "{reap:#?}");
    assert_eq!(reap.skipped[0].reason, Reason::Process);
    assert!(early.exists() && late.exists());
}

#[test]
fn ignored_files_outside_build_output_keep_a_worktree_and_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    std::fs::write(
        repo.join(".gitignore"),
        "target/\n.env\nnode_modules/\n__pycache__/\n.venv/\ndist/\n",
    )
    .unwrap();
    git(&repo, &["commit", "-q", "-am", "ignore more"]);
    let secret = merged_idle(&repo, "secret");
    std::fs::write(secret.join(".env"), "TOKEN=1").unwrap();
    let rebuilt = merged_idle(&repo, "rebuilt");
    for out in ["node_modules/x", "src/__pycache__", ".venv/bin", "dist"] {
        std::fs::create_dir_all(rebuilt.join(out)).unwrap();
        std::fs::write(rebuilt.join(out).join("f"), "f").unwrap();
    }
    let late = merged_idle(&repo, "late");
    for wt in [&secret, &rebuilt, &late] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    let (reason, detail) = kept_as(&reap, &secret);
    assert_eq!(reason, Reason::IgnoredFiles);
    assert!(detail.contains("ignored .env"), "{detail}");
    let mut picked: Vec<&Path> = reap
        .candidates
        .iter()
        .map(|c| c.worktree.path.as_path())
        .collect();
    picked.sort();
    assert_eq!(picked, [late.as_path(), rebuilt.as_path()], "{reap:#?}");

    std::fs::write(late.join(".env"), "TOKEN=2").unwrap();
    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    assert!(late.join(".env").exists());
    assert_eq!(reap.skipped.len(), 1, "{reap:#?}");
    assert_eq!(reap.skipped[0].reason, Reason::IgnoredFiles);
    assert!(!rebuilt.exists());
}

#[test]
fn a_locked_worktree_is_kept_as_locked() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let held = merged_idle(&repo, "held");
    git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "on a usb disk",
            held.to_str().unwrap(),
        ],
    );
    idle(&held, 3 * DAY);
    let none = |_: &Path| None;
    let reap = around(&repo, &none);
    assert!(reap.candidates.is_empty(), "{reap:#?}");
    let (reason, detail) = kept_as(&reap, &held);
    assert_eq!(reason, Reason::Locked);
    assert!(detail.contains("on a usb disk"), "{detail}");
}

#[test]
fn the_recorded_base_is_the_live_session_s_else_the_newest_record_s() {
    let path = PathBuf::from("/w/feat");
    let at = |base: &str| WorktreeRef {
        link: None,
        repo: PathBuf::from("/w/repo"),
        path: path.clone(),
        branch: "feat".into(),
        base: base.into(),
    };
    let (old, change, live) = (at("old"), at("change"), at("live"));
    let other = WorktreeRef {
        path: PathBuf::from("/w/other"),
        ..at("other")
    };
    let t = |days: i64| Utc::now() - chrono::Duration::days(days);
    let records = vec![
        (false, t(9), &old),
        (true, t(5), &live),
        (false, t(1), &change),
        (true, t(0), &other),
    ];
    assert_eq!(newest_base(&path, records.clone()).as_deref(), Some("live"));
    let ended: Vec<_> = records
        .into_iter()
        .map(|(_, when, w)| (false, when, w))
        .collect();
    assert_eq!(newest_base(&path, ended).as_deref(), Some("change"));
    assert_eq!(newest_base(Path::new("/w/none"), Vec::new()), None);
}

#[test]
fn a_branch_squashed_or_rebased_into_its_base_is_kept_with_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let squashed = worktree(&repo, "squashed", true);
    git(&repo, &["merge", "-q", "--squash", "squashed"]);
    git(&repo, &["commit", "-q", "-m", "squash-merge squashed"]);
    let rebased = worktree(&repo, "rebased", true);
    std::fs::write(repo.join("main.txt"), "main moved on").unwrap();
    git(&repo, &["add", "main.txt"]);
    git(&repo, &["commit", "-q", "-m", "main moved on"]);
    git(&repo, &["cherry-pick", "rebased"]);
    for wt in [&squashed, &rebased] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert!(reap.candidates.is_empty(), "{reap:#?}");
    for (path, name) in [(&squashed, "squashed"), (&rebased, "rebased")] {
        let (reason, detail) = kept_as(&reap, path);
        assert_eq!(reason, Reason::Unmerged, "{detail}");
        assert!(
            detail.contains(&format!(
                "branch {name} not merged into main (1 commit squashed or rebased in"
            )),
            "{detail}"
        );
    }
    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    assert!(reap.removed.is_empty(), "{reap:#?}");
    for (path, name) in [(&squashed, "squashed"), (&rebased, "rebased")] {
        assert!(path.exists(), "{}", path.display());
        assert!(branch_exists(&repo, name), "{name}");
    }
}

#[test]
fn a_commit_on_a_detached_head_since_the_survey_keeps_the_worktree_and_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let moved = merged_idle(&repo, "moved");
    let advanced = merged_idle(&repo, "advanced");
    let left = merged_idle(&repo, "left");
    for wt in [&moved, &advanced, &left] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert_eq!(reap.candidates.len(), 3, "{reap:#?}");

    git(&moved, &["checkout", "-q", "--detach"]);
    std::fs::write(moved.join("late.txt"), "late").unwrap();
    git(&moved, &["add", "late.txt"]);
    git(&moved, &["commit", "-q", "-m", "late on a detached head"]);
    let late = tip(&moved);
    git(
        &advanced,
        &["commit", "-q", "--allow-empty", "-m", "late on the branch"],
    );
    git(&repo, &["merge", "-q", "--no-edit", "advanced"]);

    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    let skipped: BTreeMap<PathBuf, (Reason, String)> = reap
        .skipped
        .iter()
        .map(|k| (k.path.clone(), (k.reason, k.detail.clone())))
        .collect();
    assert_eq!(skipped.len(), 2, "{reap:#?}");
    let (reason, detail) = &skipped[&moved];
    assert_eq!(*reason, Reason::Uncertain);
    assert!(
        detail.contains("HEAD moved since the survey: moved is no longer checked out (detached)"),
        "{detail}"
    );
    let (reason, detail) = &skipped[&advanced];
    assert_eq!(*reason, Reason::Uncertain);
    assert!(detail.contains("advanced was at"), "{detail}");
    assert!(moved.exists() && advanced.exists());
    assert_eq!(tip(&moved), late);
    assert!(
        crate::git::git_answer(&repo, &["cat-file", "-e", &format!("{late}^{{commit}}")])
            .unwrap()
            .0
    );
    assert_eq!(reap.removed.len(), 1, "{reap:#?}");
    assert!(!left.exists());
}

fn lock_files(path: &Path) -> (Option<String>, Option<String>) {
    let admin = git_dir(path).unwrap();
    (
        std::fs::read_to_string(admin.join("locked"))
            .ok()
            .map(|text| text.trim().to_owned()),
        std::fs::read_to_string(admin.join("HEAD.lock")).ok(),
    )
}

fn lock(repo: &Path, path: &Path, reason: &str) {
    git(
        repo,
        &[
            "worktree",
            "lock",
            "--reason",
            reason,
            path.to_str().unwrap(),
        ],
    );
}

fn dead_pid() -> u32 {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert!(!crate::daemon::process_alive(pid));
    pid
}

#[test]
fn a_reaper_lock_left_by_a_crash_is_cleared_and_the_worktree_reaped() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let crashed = merged_idle(&repo, "crashed");
    let dead = merged_idle(&repo, "dead");
    let mid_removal = merged_idle(&repo, "mid-removal");
    let ours = hold::mark();
    lock(&repo, &crashed, &ours);
    std::fs::write(git_dir(&crashed).unwrap().join("HEAD.lock"), &ours).unwrap();
    let gone = format!("{} pid {}", hold::LOCK_REASON, dead_pid());
    lock(&repo, &dead, &gone);
    std::fs::write(git_dir(&mid_removal).unwrap().join("HEAD.lock"), &gone).unwrap();
    for wt in [&crashed, &dead, &mid_removal] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert_eq!(reap.candidates.len(), 3, "{reap:#?}");
    for wt in [&crashed, &dead, &mid_removal] {
        assert_eq!(lock_files(wt), (None, None), "{}", wt.display());
    }
    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    assert_eq!(reap.removed.len(), 3, "{reap:#?}");
    assert!(!crashed.exists() && !dead.exists() && !mid_removal.exists());
}

#[test]
fn a_foreign_lock_or_a_live_reaper_s_lock_is_respected() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let live = merged_idle(&repo, "live");
    let unowned = merged_idle(&repo, "unowned");
    let late = merged_idle(&repo, "late");
    let git_busy = merged_idle(&repo, "git-busy");
    let other = format!("{} pid 1", hold::LOCK_REASON);
    lock(&repo, &live, &other);
    lock(&repo, &unowned, hold::LOCK_REASON);
    for wt in [&live, &unowned, &late, &git_busy] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    for (wt, why) in [(&live, &other), (&unowned, &hold::LOCK_REASON.to_owned())] {
        let (reason, detail) = kept_as(&reap, wt);
        assert_eq!(reason, Reason::Locked);
        assert!(detail.ends_with(why.as_str()), "{detail}");
    }
    assert_eq!(reap.candidates.len(), 2, "{reap:#?}");

    lock(&repo, &late, "on a usb disk");
    let busy = git_dir(&git_busy).unwrap().join("HEAD.lock");
    std::fs::write(&busy, tip(&git_busy)).unwrap();
    execute(&mut reap, &dir.path().join("state"), &none, &mut |_| {});
    assert!(reap.removed.is_empty(), "{reap:#?}");
    assert_eq!(reap.skipped.len(), 2, "{reap:#?}");
    assert!(
        reap.skipped.iter().all(|k| k.reason == Reason::Locked),
        "{reap:#?}"
    );
    assert_eq!(lock_files(&live).0.as_deref(), Some(other.as_str()));
    assert_eq!(lock_files(&unowned).0.as_deref(), Some(hold::LOCK_REASON));
    assert_eq!(lock_files(&late).0.as_deref(), Some("on a usb disk"));
    assert_eq!(lock_files(&late).1, None);
    assert_eq!(lock_files(&git_busy), (None, Some(tip(&git_busy))));
}

#[test]
fn a_last_look_that_keeps_the_worktree_leaves_it_unlocked() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let taken = merged_idle(&repo, "taken");
    let moved = merged_idle(&repo, "moved");
    for wt in [&taken, &moved] {
        idle(wt, 3 * DAY);
    }
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert_eq!(reap.candidates.len(), 2, "{reap:#?}");
    git(&moved, &["checkout", "-q", "--detach"]);
    let seen = RefCell::new(Vec::new());
    let session = |dir: &Path| {
        seen.borrow_mut().push(lock_files(dir));
        (dir == taken).then(|| "session s (1)".to_owned())
    };
    execute(&mut reap, &dir.path().join("state"), &session, &mut |_| {});
    assert!(reap.removed.is_empty(), "{reap:#?}");
    assert_eq!(reap.skipped.len(), 2, "{reap:#?}");
    let ours = hold::mark();
    assert_eq!(
        seen.into_inner(),
        vec![(Some(ours.clone()), Some(ours))],
        "the last look runs under the reaper's locks"
    );
    for wt in [&taken, &moved] {
        assert_eq!(lock_files(wt), (None, None), "{}", wt.display());
    }
}

#[test]
fn a_commit_racing_the_removal_cannot_land_on_a_detached_head() {
    let dir = tempfile::tempdir().unwrap();
    let repo = fixture(&dir.path().canonical().unwrap());
    let raced = merged_idle(&repo, "raced");
    idle(&raced, 3 * DAY);
    let none = |_: &Path| None;
    let mut reap = around(&repo, &none);
    assert_eq!(reap.candidates.len(), 1, "{reap:#?}");
    let landed = RefCell::new(None);
    let racer = |dir: &Path| {
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap()
                .status
                .success()
        };
        let committed = run(&["checkout", "-q", "--detach"])
            && run(&["commit", "-q", "--allow-empty", "-m", "racing the reaper"]);
        *landed.borrow_mut() = committed.then(|| tip(dir));
        None
    };
    execute(&mut reap, &dir.path().join("state"), &racer, &mut |_| {});
    if let Some(commit) = landed.into_inner() {
        assert!(
            raced.exists(),
            "removed a worktree holding {commit}: {reap:#?}"
        );
    } else {
        assert_eq!(reap.removed.len(), 1, "{reap:#?}");
        assert!(!raced.exists());
    }
}
