use crate::support;

use flywheel_hub::sweep::{self, Kept, Look, Report, SweepConfig};
use flywheel_hub::{CreateSession, Hub, HubOptions};
use std::collections::BTreeSet;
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

fn touch(path: &Path) {
    std::fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
}

fn lock(session: &Path) -> PathBuf {
    let name = session.file_name().unwrap().to_str().unwrap();
    let end = name.match_indices('-').nth(2).unwrap().0;
    session.with_file_name(format!("{}.lock", &name[..end]))
}

fn session(inc: &Path, crate_dir: &str, name: &str, idle: u64) -> PathBuf {
    let dir = inc.join(crate_dir).join(name);
    put(&dir, "query-cache.bin", &"q".repeat(4096));
    let lock = lock(&dir);
    std::fs::write(&lock, "").unwrap();
    age(&dir, idle);
    age(&lock, idle);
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

fn kinds(report: &Report) -> BTreeSet<(PathBuf, String)> {
    report
        .candidates
        .iter()
        .map(|c| (c.target.clone(), c.kind.as_str().to_owned()))
        .collect()
}

fn parts(report: &Report, kind: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = report
        .candidates
        .iter()
        .filter(|c| c.kind.as_str() == kind)
        .flat_map(|c| c.parts.iter().map(|(p, _)| p.clone()))
        .collect();
    out.sort();
    out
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
fn incremental_pruning_keeps_each_units_newest_session_and_takes_idle_units_whole() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    cargo_repo(&repo);
    let debug = repo.join("target/debug");
    put(&debug, "deps/libp.rlib", "rlib");
    put(&debug, "build/p-1/out/gen.rs", "gen");
    age(&repo.join("target"), 5 * DAY);
    let inc = debug.join("incremental");
    let aaa_old = session(&inc, "it-aaa", "s-1-a-x", 5 * DAY);
    let aaa_new = session(&inc, "it-aaa", "s-2-b-x", 3 * DAY);
    let bbb_only = session(&inc, "it-bbb", "s-3-c-x", 4 * DAY);
    let bar_oldest = session(&inc, "bar-ccc", "s-1-a-x", 5 * DAY);
    let bar_older = session(&inc, "bar-ccc", "s-2-b-x", 4 * DAY);
    let bar_new = session(&inc, "bar-ccc", "s-3-c-x", 3 * DAY);
    let idle_unit = inc.join("baz-ddd");
    session(&inc, "baz-ddd", "s-1-a-x", 20 * DAY);
    session(&inc, "baz-ddd", "s-2-b-working", 20 * DAY);
    age(&idle_unit, 20 * DAY);
    let qux_recent = session(&inc, "qux-fff", "s-1-a-x", 2 * 3600);
    let qux_fresh = session(&inc, "qux-fff", "s-2-b-x", 0);
    let fresh_only = session(&inc, "new-ggg", "s-1-a-x", 0);
    let finished = session(&inc, "wrk-hhh", "s-1-a-x", 5 * DAY);
    let crashed = session(&inc, "wrk-hhh", "s-2-b-working", 4 * DAY);
    let deep_unit = inc.join("deep-iii");
    let deep_session = session(&inc, "deep-iii", "s-1-a-x", 20 * DAY);
    let deep = deep_session.join("a/b/c/fresh.bin");
    put(&deep_session, "a/b/c/fresh.bin", "f");
    age(&deep_unit, 20 * DAY);
    touch(&deep);
    let locked_unit = inc.join("lock-jjj");
    let locked = session(&inc, "lock-jjj", "s-1-a-x", 20 * DAY);
    age(&locked_unit, 20 * DAY);
    touch(&lock(&locked));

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
    session(&kept_inc, "foo-1", "s-2-b-x", 4 * DAY);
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
    for kind in ["stale_incremental", "idle_incremental"] {
        assert!(
            found.contains(&(inc.clone(), kind.to_owned())),
            "another process in deps/ does not hold it: {report:#?}"
        );
    }
    assert_eq!(
        reason(&report.kept, &kept_inc).as_deref(),
        Some("keep_marker")
    );
    assert_eq!(reason(&report.kept, &busy_wt).as_deref(), Some("session"));
    assert!(!found.iter().any(|(t, _)| t.starts_with(&busy_wt)));
    let mut superseded = vec![
        aaa_old.clone(),
        bar_oldest.clone(),
        bar_older.clone(),
        crashed.clone(),
    ];
    superseded.sort();
    assert_eq!(parts(&report, "stale_incremental"), superseded);
    assert_eq!(parts(&report, "idle_incremental"), vec![idle_unit.clone()]);

    let report = hub.sweep(true, false, "test");
    watcher.kill().unwrap();
    watcher.wait().unwrap();
    assert!(report.failed.is_empty(), "{:#?}", report.failed);
    for kind in ["stale_incremental", "idle_incremental"] {
        assert!(
            report.reclaimed_by.get(kind).is_some_and(|b| *b >= 4096),
            "{kind}: {report:#?}"
        );
    }
    for gone in superseded.iter().flat_map(|s| [s.clone(), lock(s)]) {
        assert!(!gone.exists(), "{}", gone.display());
    }
    assert!(!idle_unit.exists());
    for still in [
        &aaa_new,
        &lock(&aaa_new),
        &bbb_only,
        &lock(&bbb_only),
        &bar_new,
        &lock(&bar_new),
        &qux_recent,
        &qux_fresh,
        &fresh_only,
        &finished,
        &lock(&finished),
        &deep,
        &locked,
        &lock(&locked),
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
    let expected: BTreeSet<(PathBuf, String)> = [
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

#[test]
fn incremental_parts_refreshed_after_the_survey_are_skipped() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    cargo_repo(&repo);
    let inc = repo.join("target/debug/incremental");
    let idle_unit = inc.join("bar-bbb");
    let idle = session(&inc, "bar-bbb", "s-1-a-x", 20 * DAY);
    put(&idle, "x/y/deep.bin", "d");
    age(&repo.join("target"), 20 * DAY);
    let old = session(&inc, "foo-aaa", "s-1-a-x", 5 * DAY);
    session(&inc, "foo-aaa", "s-2-b-x", 3 * DAY);

    let nobody = |_: &Path| None;
    let repos = [repo.clone()];
    let mut report = sweep::survey(&Look {
        repos: &repos,
        folders: &repos,
        config: SweepConfig::default(),
        sessions: &nobody,
        shared: &[],
        caches: &[],
        artifacts: &[],
        eval_caches: &[],
        targets: &[],
        all: true,
    });
    assert_eq!(parts(&report, "stale_incremental"), vec![old.clone()]);
    assert_eq!(parts(&report, "idle_incremental"), vec![idle_unit.clone()]);
    touch(&old.join("query-cache.bin"));
    touch(&idle.join("x/y/deep.bin"));
    sweep::execute(&mut report, SweepConfig::default(), &nobody, &mut |_| {});
    assert!(report.deleted.is_empty(), "{report:#?}");
    assert!(report.failed.is_empty(), "{:#?}", report.failed);
    let skipped: Vec<&str> = report
        .skipped
        .iter()
        .filter(|k| k.path == inc)
        .map(|k| k.detail.as_str())
        .collect();
    assert_eq!(skipped.len(), 2, "{report:#?}");
    assert!(
        skipped
            .iter()
            .all(|d| d.contains("changed since the survey"))
    );
    for still in [&old, &lock(&old), &idle, &idle.join("x/y/deep.bin")] {
        assert!(still.exists(), "{}", still.display());
    }
}
