use crate::support;

use flywheel_hub::sweep::{Kept, Report};
use flywheel_hub::{CreateSession, Hub, HubOptions};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

const DAY: u64 = 86_400;
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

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

fn put(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn age(dir: &Path, secs: u64) {
    let when = SystemTime::now() - Duration::from_secs(secs);
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        let meta = std::fs::symlink_metadata(&at).unwrap();
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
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

fn session(inc: &Path, crate_dir: &str, name: &str, idle: u64) -> PathBuf {
    let dir = inc.join(crate_dir).join(name);
    put(&dir, "query-cache.bin", &"q".repeat(4096));
    put(&inc.join(crate_dir), &format!("{name}.lock"), "");
    age(&dir, idle);
    dir
}

fn cargo_repo(repo: &Path) {
    std::fs::create_dir_all(repo).unwrap();
    git(repo, &["init", "-q", "-b", "main"]);
    put(repo, "Cargo.toml", "[package]\nname = \"p\"\n");
    put(repo, ".gitignore", "target/\n");
    git(repo, &["add", "."]);
    git(repo, &["commit", "-qm", "init"]);
}

fn open(root: &Path, roots: Vec<PathBuf>) -> Arc<Hub> {
    flywheel_hub::install_crypto_provider();
    let mut options = HubOptions::new(root.join("state"));
    options.default_shell = vec!["/bin/sh".into()];
    options.claude_config_dir = Some(root.join("claude-config"));
    options.codex_home = Some(root.join("codex-home"));
    options.build_sweep_roots = roots;
    support::open_hub(options)
}

fn kinds(report: &Report) -> BTreeMap<PathBuf, String> {
    report
        .candidates
        .iter()
        .map(|c| (c.target.clone(), c.kind.as_str().to_owned()))
        .collect()
}

fn reason(kept: &[Kept], path: &Path) -> Option<String> {
    kept.iter().find(|k| k.path == path).map(|k| {
        serde_json::to_value(k.reason)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned()
    })
}

fn spawn_in(program: &Path, cwd: &Path) -> Child {
    Command::new(program)
        .args(["-c", "sleep 600; true"])
        .current_dir(cwd)
        .spawn()
        .unwrap()
}

fn seen(pid: u32, comm: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|c| c.trim().to_owned())
        != Some(comm.to_owned())
    {
        assert!(Instant::now() < deadline, "pid {pid} never became {comm}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn incremental_pruning_keeps_the_newest_session_per_crate_and_anything_fresh() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    cargo_repo(&repo);
    let debug = repo.join("target/debug");
    put(&debug, "deps/libp.rlib", "rlib");
    put(&debug, "build/p-1/out/gen.rs", "gen");
    age(&repo.join("target"), 5 * DAY);
    let inc = debug.join("incremental");
    let foo_old = session(&inc, "foo-aaa", "s-1-a-x", 5 * DAY);
    let foo_new = session(&inc, "foo-bbb", "s-2-b-x", 3 * DAY);
    let bar_old = session(&inc, "bar-ccc", "s-1-a-x", 5 * DAY);
    let bar_new = session(&inc, "bar-ccc", "s-2-b-x", 4 * DAY);
    let baz_old = session(&inc, "baz-ddd", "s-1-a-x", 5 * DAY);
    let baz_fresh = session(&inc, "baz-eee", "s-2-b-x", 0);
    let qux_recent = session(&inc, "qux-fff", "s-1-a-x", 2 * 3600);
    let qux_fresh = session(&inc, "qux-ggg", "s-2-b-x", 0);

    let kept_wt = root.join("repo.worktrees/kept");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "kept",
            &kept_wt.to_string_lossy(),
        ],
    );
    let kept_inc = kept_wt.join("target/debug/incremental");
    let kept_old = session(&kept_inc, "foo-1", "s-1-a-x", 5 * DAY);
    session(&kept_inc, "foo-2", "s-2-b-x", 4 * DAY);
    std::fs::write(kept_wt.join(".fw-keep-build"), "2999-01-01T00:00:00Z\n").unwrap();
    let busy_wt = root.join("repo.worktrees/busy");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "busy",
            &busy_wt.to_string_lossy(),
        ],
    );
    put(&busy_wt, "target/debug/deps/libq.rlib", "rlib");
    age(&busy_wt.join("target"), 30 * DAY);

    let hub = open(&root, Vec::new());
    let ws = hub
        .create_workspace(flywheel_hub::state::WorkspaceInput {
            name: Some("prune".into()),
            folders: None,
            repos: Some(vec![repo.clone(), busy_wt.clone()]),
        })
        .unwrap()
        .id;
    let live = hub
        .create_session(CreateSession {
            workspace_id: ws,
            repo: Some(busy_wt.clone()),
            command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()]),
            ..CreateSession::default()
        })
        .unwrap();

    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy("/bin/sh", bin.join("cargo")).unwrap();
    std::fs::copy("/bin/sh", bin.join("watcher")).unwrap();
    let mut cargo = spawn_in(&bin.join("cargo"), &debug.join("build"));
    let mut watcher = spawn_in(&bin.join("watcher"), &debug.join("deps"));
    seen(cargo.id(), "cargo");
    seen(watcher.id(), "watcher");
    let report = hub.sweep(true, true, "test");
    assert_eq!(
        reason(&report.kept, &inc).as_deref(),
        Some("process"),
        "a cargo process in the target holds its incremental dir: {report:#?}"
    );
    cargo.kill().unwrap();
    cargo.wait().unwrap();

    let report = hub.sweep(true, true, "test");
    let found = kinds(&report);
    assert_eq!(
        found.get(&inc).map(String::as_str),
        Some("stale_incremental"),
        "another process in deps/ does not hold it: {report:#?}"
    );
    assert_eq!(
        reason(&report.kept, &kept_inc).as_deref(),
        Some("keep_marker")
    );
    assert_eq!(reason(&report.kept, &busy_wt).as_deref(), Some("session"));
    assert!(!found.contains_key(&busy_wt.join("target")));
    let pruned = report
        .candidates
        .iter()
        .find(|c| c.target == inc)
        .unwrap()
        .clone();
    let mut parts: Vec<PathBuf> = pruned.parts.iter().map(|(p, _)| p.clone()).collect();
    parts.sort();
    let mut want = vec![
        foo_old.parent().unwrap().to_path_buf(),
        bar_old.clone(),
        baz_old.parent().unwrap().to_path_buf(),
    ];
    want.sort();
    assert_eq!(parts, want);
    assert!(pruned.bytes >= 3 * 4096, "{}", pruned.bytes);

    let report = hub.sweep(true, false, "test");
    watcher.kill().unwrap();
    watcher.wait().unwrap();
    assert!(report.failed.is_empty(), "{:#?}", report.failed);
    assert!(
        report
            .reclaimed_by
            .get("stale_incremental")
            .is_some_and(|b| *b >= 3 * 4096),
        "{report:#?}"
    );
    for gone in &want {
        assert!(!gone.exists(), "{}", gone.display());
    }
    for still in [
        &foo_new,
        &bar_new,
        &baz_fresh,
        &qux_recent,
        &qux_fresh,
        &kept_old,
        &debug.join("deps/libp.rlib"),
        &debug.join("build/p-1/out/gen.rs"),
        &busy_wt.join("target/debug/deps/libq.rlib"),
    ] {
        assert!(still.exists(), "{}", still.display());
    }
    hub.kill_session(&live.record.id).unwrap();
}

#[test]
fn build_roots_take_cargo_profiles_and_never_follow_a_symlink_out() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let pool_root = root.join("rh");
    let pool = pool_root.join("review-target");
    put(&pool, ".rustc_info.json", "{}");
    put(&pool, "debug/.fingerprint/p-1/lib", "fp");
    put(&pool, "debug/deps/libp.rlib", "rlib");
    put(&pool, "debug/incremental/p-1/s-1-a-x/q.bin", "q");
    put(&pool, "checkout/Cargo.toml", "[package]\nname = \"c\"\n");
    put(&pool, "checkout/src/main.rs", "fn main() {}");
    put(&pool, "notes.md", "reviewer notes");
    put(&pool, "live-before-1", "a kept binary");
    age(&pool, 3 * DAY);
    put(&pool, "release/.fingerprint/p-1/lib", "fresh");
    let tagged = pool_root.join("target-money");
    put(&tagged, "CACHEDIR.TAG", CACHEDIR_TAG);
    put(&tagged, ".rustc_info.json", "{}");
    put(&tagged, "debug/deps/libm.rlib", "rlib");
    age(&tagged, 3 * DAY);

    let outside = root.join("elsewhere");
    let away = outside.join("target");
    put(&away, ".rustc_info.json", "{}");
    put(&away, "debug/.fingerprint/o-1/lib", "fp");
    put(&away, "debug/incremental/o-1/s-1-a-x/q.bin", "q");
    put(&away, "debug/incremental/o-2/s-2-b-x/q.bin", "q");
    age(&outside, 5 * DAY);
    std::os::unix::fs::symlink(&away, pool_root.join("linked-target")).unwrap();
    let linked_root = root.join("linked-root");
    std::os::unix::fs::symlink(&outside, &linked_root).unwrap();

    let hub = open(&root, vec![pool_root.clone(), linked_root.clone()]);
    let report = hub.sweep(true, true, "test");
    let expected: BTreeMap<PathBuf, String> = [
        (pool.join("debug"), "target_profile"),
        (tagged.clone(), "build_cache"),
    ]
    .into_iter()
    .map(|(p, k)| (p, k.to_owned()))
    .collect();
    assert_eq!(kinds(&report), expected, "{report:#?}");
    assert_eq!(
        reason(&report.kept, &pool.join("release")).as_deref(),
        Some("fresh")
    );

    let report = hub.sweep(true, false, "test");
    assert!(report.failed.is_empty(), "{:#?}", report.failed);
    assert!(
        report
            .reclaimed_by
            .get("target_profile")
            .is_some_and(|b| *b > 0)
    );
    assert!(!pool.join("debug").exists());
    assert!(!tagged.exists());
    for still in [
        pool.join(".rustc_info.json"),
        pool.join("release/.fingerprint/p-1/lib"),
        pool.join("checkout/src/main.rs"),
        pool.join("notes.md"),
        pool.join("live-before-1"),
        away.join("debug/.fingerprint/o-1/lib"),
        away.join("debug/incremental/o-1/s-1-a-x/q.bin"),
        away.join("debug/incremental/o-2/s-2-b-x/q.bin"),
    ] {
        assert!(still.exists(), "{}", still.display());
    }
}
