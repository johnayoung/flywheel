use super::*;
use crate::changes::{BaseFrom, Change};
use crate::sweep::{Reason, reap};

fn git(repo: &Path, args: &[&str]) {
    let (ok, out) = crate::git::git_answer(repo, args).unwrap();
    assert!(ok, "{args:?}: {out}");
}

fn survey(store: &HubStore, repo: &Path) -> reap::Reap {
    reap::survey(&reap::Survey {
        repos: &[repo.to_owned()],
        bases: &|path, branch, link| store.recorded_base(path, branch, link),
        sessions: &|_| None,
        idle: std::time::Duration::ZERO,
        now: Utc::now(),
    })
}

#[test]
fn reap_base_survives_session_and_change_removal_but_not_worktree_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonical().unwrap();
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let commit = || {
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-qm",
                "tip",
            ],
        )
    };
    commit();
    git(&repo, &["switch", "-qc", "parent"]);
    commit();
    git(&repo, &["switch", "-q", "main"]);
    let child = crate::git::create(
        &repo,
        &crate::git::plan(&repo, "child", "", Some("parent")).unwrap(),
    )
    .unwrap();
    let state = root.join("state");
    fs::create_dir(&state).unwrap();
    let mut store = HubStore::open(&state).unwrap();
    let ws = store
        .create_workspace(input("w", vec![repo.clone()]))
        .unwrap();
    let mut session = running_session(&ws.id, &child.path);
    session.worktree = Some(child.clone());
    store.insert_session(session.clone()).unwrap();
    store
        .mark_exited(
            &session.id,
            ExitInfo {
                code: Some(0),
                signal: None,
            },
        )
        .unwrap();
    store.remove_session(&session.id).unwrap();
    let mut store = HubStore::open(&state).unwrap();
    assert_eq!(survey(&store, &repo).candidates[0].worktree, child);
    git(&repo, &["branch", "-D", "parent"]);
    let held = survey(&store, &repo);
    assert_eq!(held.kept[0].reason, Reason::Uncertain);
    assert!(held.kept[0].detail.contains("parent does not resolve"));

    git(&repo, &["branch", "replacement", &child.branch]);
    let change = Change {
        id: "c1".into(),
        worktree: WorktreeRef {
            base: "replacement".into(),
            ..child.clone()
        },
        base_from: BaseFrom::Given,
        session: None,
        by: "operator".into(),
        at: Utc::now(),
    };
    store.add_change(change.clone(), 1).unwrap();
    assert_eq!(
        survey(&store, &repo).candidates[0].worktree.base,
        "replacement"
    );
    store.remove_change("c1").unwrap();
    let mut store = HubStore::open(&state).unwrap();
    git(&child.path, &["switch", "-qc", "unrelated"]);
    assert_eq!(survey(&store, &repo).kept[0].reason, Reason::Unmerged);
    git(&child.path, &["switch", "-q", &child.branch]);
    let mut picked = survey(&store, &repo);
    assert_eq!(picked.candidates[0].worktree.base, "replacement");
    store.add_change(change, 1).unwrap();
    let path = child.path.to_str().unwrap();
    git(&repo, &["worktree", "remove", path]);
    git(&repo, &["worktree", "add", path, &child.branch]);
    reap::execute(&mut picked, &state, &|_| None, &mut |_| {
        panic!("reused worktree")
    });
    assert!(picked.skipped[0].detail.contains("changed since"));
    let mut store = HubStore::open(&state).unwrap();
    let mut shared = running_session(&ws.id, &child.path);
    shared.worktree = Some(store.changes()[0].worktree.clone());
    store.insert_session(shared.clone()).unwrap();
    assert_eq!(survey(&store, &repo).kept[0].reason, Reason::Unmerged);
    let mut store = HubStore::open(&state).unwrap();
    let legacy = survey(&store, &repo);
    assert_eq!(legacy.kept[0].reason, Reason::Unmerged);
    assert!(legacy.kept[0].detail.contains("not merged into main"));
    store.remove_change("c1").unwrap();
    store.remove_session(&shared.id).unwrap();
    let mut store = HubStore::open(&state).unwrap();
    assert_eq!(survey(&store, &repo).kept[0].reason, Reason::Unmerged);
    git(&repo, &["worktree", "remove", path]);
    store.forget_gone_bases().unwrap();
    let saved = fs::read(state.join(STATE_FILE)).unwrap();
    assert!(
        serde_json::from_slice::<StateDoc>(&saved)
            .unwrap()
            .worktree_bases
            .is_empty()
    );
}

#[test]
fn legacy_state_backfills_a_surviving_record_only_for_its_original_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonical().unwrap();
    fs::write(path.join(".git"), "gitdir: /repo/.git/worktrees/child").unwrap();
    let mut session = running_session("ws", &path);
    session.worktree = Some(WorktreeRef {
        link: None,
        repo: "/repo".into(),
        path: path.clone(),
        branch: "child".into(),
        base: "parent".into(),
    });
    let legacy = serde_json::json!({"version": 6, "sessions": [session]});
    fs::write(path.join(STATE_FILE), legacy.to_string()).unwrap();
    let store = HubStore::open(&path).unwrap();
    let base =
        |store: &HubStore| store.recorded_base(&path, "child", &reap::Link::read(&path).unwrap());
    assert_eq!(base(&store).as_deref(), Some("parent"));
    fs::write(path.join(".git"), "gitdir: /other/.git/worktrees/child").unwrap();
    assert_eq!(base(&HubStore::open(&path).unwrap()), None);
}

#[test]
fn switching_back_retains_a_missing_base_after_both_changes_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonical().unwrap();
    let repo = root.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-qm",
            "tip",
        ],
    );
    git(&repo, &["branch", "parent"]);
    let child = crate::git::create(
        &repo,
        &crate::git::plan(&repo, "child", "", Some("parent")).unwrap(),
    )
    .unwrap();
    let mut store = HubStore::open(&root).unwrap();
    let change = |worktree| Change {
        id: "c".into(),
        worktree,
        base_from: BaseFrom::Given,
        session: None,
        by: "operator".into(),
        at: Utc::now(),
    };
    store.add_change(change(child.clone()), 1).unwrap();
    store.remove_change("c").unwrap();
    git(&repo, &["branch", "-D", "parent"]);
    git(&child.path, &["switch", "-qc", "second"]);
    store
        .add_change(
            change(WorktreeRef {
                branch: "second".into(),
                base: "main".into(),
                ..child.clone()
            }),
            1,
        )
        .unwrap();
    store.remove_change("c").unwrap();
    let store = HubStore::open(&root).unwrap();
    assert_eq!(
        survey(&store, &repo).candidates[0].worktree.branch,
        "second"
    );
    git(&child.path, &["switch", "-q", &child.branch]);
    let held = survey(&store, &repo);
    assert_eq!(held.kept[0].reason, Reason::Uncertain);
    assert!(held.kept[0].detail.contains("parent does not resolve"));
}

#[test]
fn migration_keeps_the_old_entry_and_backfills_another_branch_on_the_same_link() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().canonical().unwrap();
    fs::write(path.join(".git"), "gitdir: /repo/.git/worktrees/child").unwrap();
    let link = reap::Link::read(&path).unwrap();
    let mut session = running_session("ws", &path);
    let child = WorktreeRef {
        link: None,
        repo: "/repo".into(),
        path: path.clone(),
        branch: "child".into(),
        base: "parent".into(),
    };
    session.worktree = Some(WorktreeRef {
        branch: "second".into(),
        base: "main".into(),
        ..child.clone()
    });
    let legacy = serde_json::json!({
        "version": 6,
        "sessions": [session],
        "worktree_bases": {(path.to_str().unwrap()): {"link": link, "at": Utc::now(), "worktree": child}}
    });
    fs::write(path.join(STATE_FILE), legacy.to_string()).unwrap();
    let mut store = HubStore::open(&path).unwrap();
    store.remove_session(&session.id).unwrap();
    let store = HubStore::open(&path).unwrap();
    assert_eq!(
        store.recorded_base(&path, "child", &link).as_deref(),
        Some("parent")
    );
    assert_eq!(
        store.recorded_base(&path, "second", &link).as_deref(),
        Some("main")
    );
}
