use crate::support;

use flywheel_hub::remote::RuntimeInfo;
use flywheel_hub::{CreateSession, Hub, HubOptions, ServerOptions, serve};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::oneshot;

const DAY: u64 = 86_400;

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn age(dir: &Path, secs: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        if at.is_dir() {
            for e in std::fs::read_dir(&at).unwrap() {
                stack.push(e.unwrap().path());
            }
        }
        std::fs::File::open(&at)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }
}

fn worktree(repo: &Path, name: &str, unmerged: bool, idle: u64) -> PathBuf {
    let path = repo.parent().unwrap().join("repo.worktrees").join(name);
    git(
        repo,
        &["worktree", "add", "-q", "-b", name, &path.to_string_lossy()],
    );
    if unmerged {
        std::fs::write(path.join("work.txt"), name).unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", name]);
    }
    std::fs::create_dir_all(path.join("target/debug/deps")).unwrap();
    std::fs::write(path.join("target/debug/deps/out"), vec![7u8; 8192]).unwrap();
    std::fs::create_dir_all(path.join(".cache")).unwrap();
    std::fs::write(path.join(".cache/analysis.json"), name.as_bytes()).unwrap();
    std::fs::write(path.join("notes.local"), b"untracked, not ignored").unwrap();
    age(&path.join("target"), idle);
    path.canonicalize().unwrap()
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(at) = stack.pop() {
        let meta = std::fs::symlink_metadata(&at).unwrap();
        if meta.is_dir() {
            all.insert(at.clone(), b"<dir>".to_vec());
            for e in std::fs::read_dir(&at).unwrap() {
                stack.push(e.unwrap().path());
            }
        } else if meta.file_type().is_symlink() {
            let to = std::fs::read_link(&at).unwrap();
            all.insert(at, to.to_string_lossy().as_bytes().to_vec());
        } else {
            all.insert(at.clone(), std::fs::read(&at).unwrap());
        }
    }
    all
}

fn cli(args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = flywheel_hub::cli::run(&args, &mut out, &mut err);
    (
        code,
        String::from_utf8(out).unwrap(),
        String::from_utf8(err).unwrap(),
    )
}

async fn run_cli(args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        cli(&refs)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_lists_exactly_the_idle_worktrees_and_deletes_only_their_target_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n.cache/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let repo = repo.canonicalize().unwrap();
    std::fs::create_dir_all(repo.join("target/release")).unwrap();
    std::fs::write(repo.join("target/release/fw"), b"release binary").unwrap();
    age(&repo.join("target"), 100 * DAY);

    let merged_idle = worktree(&repo, "merged-idle", false, 3 * DAY);
    let merged_fresh = worktree(&repo, "merged-fresh", false, 3600);
    let unmerged_stale = worktree(&repo, "unmerged-stale", true, 30 * DAY);
    let unmerged_fresh = worktree(&repo, "unmerged-fresh", true, 3 * DAY);
    let keep = worktree(&repo, "keep", false, 3 * DAY);
    std::fs::write(keep.join(".fw-keep-build"), "").unwrap();
    let keep_expired = worktree(&repo, "keep-expired", false, 3 * DAY);
    std::fs::write(
        keep_expired.join(".fw-keep-build"),
        "2020-01-01T00:00:00Z\nold run\n",
    )
    .unwrap();
    let busy = worktree(&repo, "busy", false, 3 * DAY);
    let in_session = worktree(&repo, "in-session", false, 3 * DAY);

    let mut sleeper = Command::new("sleep")
        .arg("600")
        .current_dir(busy.join(".cache"))
        .spawn()
        .unwrap();

    let named = worktree(&repo, "named", false, 3 * DAY);
    let mut opaque = Command::new("python3")
        .args([
            "-c",
            "import ctypes,time; ctypes.CDLL(None).prctl(4,0,0,0,0); time.sleep(600)",
        ])
        .arg(named.join(".cache/analysis.json"))
        .current_dir(&root)
        .spawn()
        .expect("python3 runs the uninspectable process");

    flywheel_hub::install_crypto_provider();
    let state = root.join("state");
    let mut options = HubOptions::new(state.clone());
    options.default_shell = vec!["/bin/sh".into()];
    options.claude_config_dir = Some(root.join("claude-config"));
    options.codex_home = Some(root.join("codex-home"));
    assert!(!options.build_sweep.enabled);
    let hub: Arc<Hub> = support::open_hub(options);
    let ws = hub
        .create_workspace(flywheel_hub::state::WorkspaceInput {
            name: Some("sweep".into()),
            folders: None,
            repos: Some(vec![repo.clone(), in_session.clone()]),
        })
        .unwrap()
        .id;
    let session = hub
        .create_session(CreateSession {
            workspace_id: ws.clone(),
            repo: Some(in_session.clone()),
            command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()]),
            ..CreateSession::default()
        })
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    RuntimeInfo {
        pid: std::process::id(),
        listen: addr,
        public_urls: Vec::new(),
        started_at: None,
        log_file: None,
        tls: None,
    }
    .write(&state)
    .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(serve(
        listener,
        Arc::clone(&hub),
        ServerOptions::default(),
        async {
            let _ = stopped.await;
        },
    ));
    let state_arg = state.to_string_lossy().into_owned();

    let (code, out, err) = run_cli(&[
        "sweep",
        "--all",
        "--dry-run",
        "--json",
        "--state-dir",
        &state_arg,
    ])
    .await;
    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let candidates: BTreeMap<PathBuf, String> = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            assert_eq!(c["delete"], true);
            (
                PathBuf::from(c["path"].as_str().unwrap()),
                c["why"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected: BTreeMap<PathBuf, String> = [
        (merged_idle.clone(), "merged"),
        (unmerged_stale.clone(), "stale"),
        (keep_expired.clone(), "merged"),
    ]
    .into_iter()
    .map(|(p, w)| (p, w.to_owned()))
    .collect();
    assert_eq!(candidates, expected, "{report:#}");
    let kept: BTreeMap<PathBuf, String> = report["kept"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| {
            (
                PathBuf::from(k["path"].as_str().unwrap()),
                k["reason"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected: BTreeMap<PathBuf, String> = [
        (merged_fresh.clone(), "fresh"),
        (unmerged_fresh.clone(), "fresh"),
        (keep.clone(), "keep_marker"),
        (busy.clone(), "process"),
        (named.clone(), "process"),
        (in_session.clone(), "session"),
    ]
    .into_iter()
    .map(|(p, w)| (p, w.to_owned()))
    .collect();
    assert_eq!(kept, expected, "{report:#}");
    let listed = report["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .chain(report["kept"].as_array().unwrap());
    for item in listed {
        assert_ne!(
            item["path"],
            repo.to_string_lossy().as_ref(),
            "never the control checkout"
        );
    }
    let named_detail = report["kept"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["path"] == named.to_string_lossy().as_ref())
        .map(|k| k["detail"].as_str().unwrap().to_owned())
        .unwrap();
    assert!(named_detail.contains("command-line path"), "{named_detail}");
    assert!(report["opaque_processes"].as_u64().unwrap() > 0);
    assert_eq!(report["dry_run"], true);
    assert!(
        merged_idle.join("target").exists(),
        "a dry run deletes nothing"
    );
    let (code, text, _) =
        run_cli(&["sweep", "--all", "--dry-run", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0);
    assert!(text.contains("would delete 3 of 3 dirs"), "{text}");
    assert!(text.contains("session: session"), "{text}");

    let before: BTreeMap<PathBuf, Vec<u8>> = contents(&root.join("repo.worktrees"))
        .into_iter()
        .chain(contents(&repo))
        .collect();
    let (code, out, err) = run_cli(&["sweep", "--all", "--json", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let deleted: Vec<PathBuf> = report["deleted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| PathBuf::from(d["target"].as_str().unwrap()))
        .collect();
    let mut want = vec![
        unmerged_stale.join("target"),
        merged_idle.join("target"),
        keep_expired.join("target"),
    ];
    want.sort();
    let mut got = deleted.clone();
    got.sort();
    assert_eq!(got, want, "{report:#}");
    assert_eq!(
        deleted[0],
        unmerged_stale.join("target"),
        "the oldest goes first"
    );
    assert!(report["reclaimed_bytes"].as_u64().unwrap() >= 3 * 8192);
    let after: BTreeMap<PathBuf, Vec<u8>> = contents(&root.join("repo.worktrees"))
        .into_iter()
        .chain(contents(&repo))
        .collect();
    let expected_after: BTreeMap<PathBuf, Vec<u8>> = before
        .into_iter()
        .filter(|(p, _)| !want.iter().any(|t| p.starts_with(t)))
        .collect();
    assert_eq!(after.len(), expected_after.len());
    assert!(after == expected_after, "bytes outside target/ changed");
    assert!(repo.join("target/release/fw").exists());

    let wait_until = Instant::now() + Duration::from_secs(10);
    let rows = loop {
        let (code, out, err) = run_cli(&[
            "activity",
            "--kind",
            "build.swept",
            "--json",
            "--state-dir",
            &state_arg,
        ])
        .await;
        assert_eq!(code, 0, "{err}");
        let rows: Value = serde_json::from_str(&out).unwrap();
        let rows = rows["activity"]["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if rows.len() == 3 || Instant::now() > wait_until {
            break rows;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(rows.len(), 3, "{rows:#?}");
    for row in &rows {
        assert!(row["data"]["bytes"].as_u64().unwrap() > 0, "{row}");
        assert_eq!(row["data"]["repo"], "repo", "{row}");
        let text = row.to_string();
        assert!(
            !text.contains(&*root.to_string_lossy()),
            "no path in a row: {text}"
        );
    }
    let (code, out, err) = run_cli(&["budget", "--json", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0, "{err}");
    let budget: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        budget["sweep"]["last"]["reclaimed_bytes"],
        report["reclaimed_bytes"]
    );
    assert_eq!(budget["sweep"]["last"]["deleted"], 3);
    assert!(budget["disks"][0]["total_bytes"].as_u64().unwrap() > 0);
    let (code, text, _) = run_cli(&["budget", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0);
    assert!(text.contains("last build sweep"), "{text}");
    assert!(text.contains("% used"), "{text}");

    let (code, out, err) = run_cli(&[
        "sweep",
        "--keep",
        &merged_fresh.to_string_lossy(),
        "--until",
        "2d",
    ])
    .await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("kept"), "{out}");
    let first = std::fs::read_to_string(merged_fresh.join(".fw-keep-build")).unwrap();
    let until = chrono::DateTime::parse_from_rfc3339(first.trim()).unwrap();
    let left = until.timestamp() - chrono::Utc::now().timestamp();
    assert!(
        (2 * DAY as i64 - 60..=2 * DAY as i64).contains(&left),
        "{left}"
    );
    let (code, _, err) = run_cli(&[
        "sweep",
        "--keep",
        &merged_fresh.join(".cache").to_string_lossy(),
    ])
    .await;
    assert_eq!(code, 1);
    assert!(err.contains("not the top"), "{err}");

    hub.kill_session(&session.record.id).unwrap();
    sleeper.kill().unwrap();
    sleeper.wait().unwrap();
    opaque.kill().unwrap();
    opaque.wait().unwrap();
    let _ = stop.send(());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_removes_clean_merged_idle_worktrees_and_says_why_it_keeps_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "init"]);
    let repo = repo.canonicalize().unwrap();
    let add = |name: &str| {
        let path = root.join("repo.worktrees").join(name);
        git(
            &repo,
            &["worktree", "add", "-q", "-b", name, &path.to_string_lossy()],
        );
        std::fs::write(path.join(format!("{name}.txt")), name).unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "-qm", name]);
        path.canonicalize().unwrap()
    };
    let done = add("done");
    git(&repo, &["merge", "-q", "--ff-only", "done"]);
    let wip = add("wip");
    let in_session = add("in-session");
    git(&repo, &["merge", "-q", "--ff-only", "in-session"]);
    let gone = add("gone");
    let held = add("held");
    git(&repo, &["merge", "-q", "--ff-only", "held"]);
    git(&repo, &["worktree", "lock", &held.to_string_lossy()]);
    let secret = add("secret");
    std::fs::write(secret.join(".gitignore"), "target/\n.env\n").unwrap();
    git(&secret, &["commit", "-qam", "ignore .env"]);
    git(&repo, &["merge", "-q", "--ff-only", "secret"]);
    std::fs::write(secret.join(".env"), "TOKEN=1").unwrap();
    for name in ["done", "wip", "in-session", "held", "secret"] {
        age(&root.join("repo.worktrees").join(name), 3 * DAY);
        age(&repo.join(".git/worktrees").join(name), 3 * DAY);
    }

    flywheel_hub::install_crypto_provider();
    let state = root.join("state");
    let mut options = HubOptions::new(state.clone());
    options.default_shell = vec!["/bin/sh".into()];
    options.claude_config_dir = Some(root.join("claude-config"));
    options.codex_home = Some(root.join("codex-home"));
    let hub: Arc<Hub> = support::open_hub(options);
    let ws = hub
        .create_workspace(flywheel_hub::state::WorkspaceInput {
            name: Some("reap".into()),
            folders: None,
            repos: Some(vec![repo.clone()]),
        })
        .unwrap()
        .id;
    let session = hub
        .create_session(CreateSession {
            workspace_id: ws.clone(),
            repo: Some(in_session.clone()),
            command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()]),
            ..CreateSession::default()
        })
        .unwrap();
    let (change, _) = hub
        .adopt_worktree(
            None,
            &flywheel_hub::hub::changes::Adopt {
                path: gone.to_string_lossy().into_owned(),
                base: Some("main".into()),
                session: None,
            },
        )
        .unwrap();
    git(&repo, &["worktree", "remove", &gone.to_string_lossy()]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    RuntimeInfo {
        pid: std::process::id(),
        listen: addr,
        public_urls: Vec::new(),
        started_at: None,
        log_file: None,
        tls: None,
    }
    .write(&state)
    .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(serve(
        listener,
        Arc::clone(&hub),
        ServerOptions::default(),
        async {
            stopped.await.ok();
        },
    ));
    let state_arg = state.to_string_lossy().into_owned();

    let (code, text, err) = run_cli(&["sweep", "--dry-run", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        text.contains("worktrees (removed when clean, merged, unused and idle 1d):"),
        "{text}"
    );
    let section = text
        .split_once("worktrees (removed")
        .map_or("", |(_, after)| after);
    let line = |path: &Path| {
        section
            .lines()
            .find(|l| l.contains(&format!(" {}  ", path.display())))
            .unwrap_or_else(|| panic!("{} not listed: {text}", path.display()))
            .to_owned()
    };
    assert!(line(&done).contains("would remove"), "{text}");
    assert!(
        line(&done).contains("branch done merged into main"),
        "{text}"
    );
    assert!(
        line(&wip).contains("unmerged: branch wip not merged into main (1 commit it lacks)"),
        "{text}"
    );
    assert!(line(&in_session).contains("session: session"), "{text}");
    assert!(line(&held).contains("kept"), "{text}");
    assert!(
        line(&held).contains("locked: git worktree lock holds it"),
        "{text}"
    );
    assert!(
        line(&secret).contains("ignored .env is not build output"),
        "{text}"
    );
    assert!(
        text.contains(&format!("would forget change {}: ", change.id)),
        "{text}"
    );
    assert!(text.contains("would remove 1 of 5 worktrees"), "{text}");
    assert!(done.exists(), "a dry run removes nothing");

    let (code, out, err) = run_cli(&["sweep", "--json", "--state-dir", &state_arg]).await;
    assert_eq!(code, 0, "{err}");
    let report: Value = serde_json::from_str(&out).unwrap();
    let removed = report["worktrees"]["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 1, "{report:#}");
    assert_eq!(removed[0]["path"], done.to_string_lossy().as_ref());
    assert!(!done.exists());
    assert!(wip.exists() && in_session.exists() && held.exists());
    assert!(secret.join(".env").exists());
    assert!(hub.changes(false).iter().all(|c| c.change.id != change.id));

    let rows = support::eventually_async("the reaped row", support::WAIT, async || {
        let (code, out, err) = run_cli(&[
            "activity",
            "--kind",
            "build.worktree_reaped",
            "--json",
            "--state-dir",
            &state_arg,
        ])
        .await;
        assert_eq!(code, 0, "{err}");
        let rows: Value = serde_json::from_str(&out).unwrap();
        rows["activity"]["rows"]
            .as_array()
            .cloned()
            .filter(|rows| !rows.is_empty())
    })
    .await;
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert_eq!(rows[0]["data"]["repo"], "repo");
    assert_eq!(rows[0]["data"]["branch"], "done");
    assert_eq!(rows[0]["data"]["branch_deleted"], true);
    assert!(
        !rows[0].to_string().contains(&*root.to_string_lossy()),
        "no path in a row: {}",
        rows[0]
    );

    hub.kill_session(&session.record.id).unwrap();
    stop.send(()).ok();
}
