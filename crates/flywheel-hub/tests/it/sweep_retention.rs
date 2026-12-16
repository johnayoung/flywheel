use crate::support;

use flywheel_hub::{CreateSession, Hub, HubOptions};
use std::collections::BTreeMap;
use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

const DAY: u64 = 86_400;
const GONE: &str = "0123456789abcdef0123456789abcdef";
const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";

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

fn read_only(dir: &Path) {
    let mut dirs = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(at) = stack.pop() {
        if std::fs::symlink_metadata(&at).unwrap().is_dir() {
            for e in std::fs::read_dir(&at).unwrap() {
                stack.push(e.unwrap().path());
            }
            dirs.push(at);
        }
    }
    for d in dirs {
        std::fs::set_permissions(&d, Permissions::from_mode(0o555)).unwrap();
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

fn go_cache(root: &Path) {
    put(root, "cache/download/example.com/m/@v/list", "v1.0.0\n");
    put(
        root,
        "example.com/m@v1.0.0/go.mod",
        "module example.com/m\n",
    );
    read_only(&root.join("example.com"));
}

#[test]
fn a_read_only_scratch_tree_is_wiped_without_following_symlinks_out() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let state = root.join("hub");
    let outside = root.join("outside");
    put(&outside, "keep.txt", "not ours");
    read_only(&outside);
    let dir = flywheel_hub::reports::ensure_artifacts_dir(&state, GONE).unwrap();
    let scratch = flywheel_hub::artifacts::ensure_scratch(&dir).unwrap();
    go_cache(&scratch.join("gopath/pkg/mod"));
    std::os::unix::fs::symlink(&outside, scratch.join("gopath/pkg/mod/example.com/link")).ok();
    read_only(&scratch.join("gopath"));
    let freed = flywheel_hub::artifacts::wipe_scratch(&dir).unwrap();
    assert!(freed > 0);
    assert!(!scratch.exists());
    assert_eq!(mode(&outside), 0o555, "a symlink out is never followed");
    assert!(outside.join("keep.txt").exists());

    let parked = dir.join(".scratch-wiped-1");
    go_cache(&parked.join("pkg/mod"));
    read_only(&parked);
    flywheel_hub::artifacts::finish_wipes(&state);
    assert!(
        !parked.exists(),
        "the hub-start retry finishes a read-only wipe"
    );
    assert!(dir.is_dir());
    std::fs::set_permissions(&outside, Permissions::from_mode(0o755)).unwrap();
}

fn git_repo(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    let out = Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .arg(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success());
}

fn kinds(report: &flywheel_hub::sweep::Report) -> BTreeMap<PathBuf, String> {
    report
        .candidates
        .iter()
        .map(|c| (c.target.clone(), c.kind.as_str().to_owned()))
        .collect()
}

fn reasons(kept: &[flywheel_hub::sweep::Kept]) -> BTreeMap<PathBuf, String> {
    kept.iter()
        .map(|k| {
            let reason = serde_json::to_value(k.reason).unwrap();
            (k.path.clone(), reason.as_str().unwrap().to_owned())
        })
        .collect()
}

#[test]
fn a_sweep_takes_ended_sessions_build_output_and_idle_eval_trees_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let state = home.join("hub");
    let repo = root.join("repo");
    git_repo(&repo);

    flywheel_hub::install_crypto_provider();
    let mut options = HubOptions::new(state.clone());
    options.default_shell = vec!["/bin/sh".into()];
    options.claude_config_dir = Some(root.join("claude-config"));
    options.codex_home = Some(root.join("codex-home"));
    options.flywheel_home = Some(home.clone());
    let hub: Arc<Hub> = support::open_hub(options);
    let ws = hub
        .create_workspace(flywheel_hub::state::WorkspaceInput {
            name: Some("retention".into()),
            folders: None,
            repos: Some(vec![repo.clone()]),
        })
        .unwrap()
        .id;
    let live = hub
        .create_session(CreateSession {
            workspace_id: ws,
            repo: Some(repo.clone()),
            command: Some(vec!["/bin/sh".into(), "-c".into(), "exec sleep 600".into()]),
            ..CreateSession::default()
        })
        .unwrap();
    let live_dir = flywheel_hub::reports::artifacts_dir(&state, &live.record.id);
    put(&live_dir, "web/node_modules/a/index.js", "live");
    age(&live_dir.join("web"), 3 * DAY);

    let gone = flywheel_hub::reports::ensure_artifacts_dir(&state, GONE).unwrap();
    put(&gone, ".removed", "claude 9");
    put(&gone, "review.md", "paperwork");
    put(&gone, "proj/target/.rustc_info.json", "{}");
    put(&gone, "proj/target/debug/app", "binary");
    put(&gone, "proj/src/main.rs", "fn main() {}");
    put(&gone, "web/node_modules/a/index.js", "x");
    put(&gone, "web/package.json", "{}");
    put(&gone, "venv/pyvenv.cfg", "home = /usr/bin\n");
    put(&gone, "venv/lib/site.py", "x");
    put(
        &gone,
        "notes/target/readme.md",
        "named target, still paperwork",
    );
    put(&gone, "fresh/node_modules/f.js", "x");
    go_cache(&gone.join("go/pkg/mod"));
    go_cache(&gone.join(".scratch-wiped-7/pkg/mod"));
    go_cache(&gone.join("gomodcache"));
    put(&gone, "research/notes.md", "paperwork");
    put(&gone, "research/cache/download/x.pdf", "paperwork");
    put(&gone, "loose/cache/download/example.com/m/@v/list", "v1\n");
    put(&gone, "loose/example.com/m@v1.0.0/go.mod", "module m\n");
    put(&gone, "loose/plan.md", "paperwork");
    put(&gone, "paper/pkg/mod/notes.md", "paperwork");
    put(
        &gone,
        "paper/pkg/mod/cache/download/example.com/m/@v/list",
        "v1\n",
    );
    put(
        &gone,
        "paper/pkg/mod/example.com/m@v1.0.0/go.mod",
        "module m\n",
    );
    put(&gone, "stray/pkg/mod/example.com/plan.md", "paperwork");
    put(
        &gone,
        "stray/pkg/mod/cache/download/example.com/m/@v/list",
        "v1\n",
    );
    put(
        &gone,
        "stray/pkg/mod/example.com/m@v1.0.0/go.mod",
        "module m\n",
    );
    let fresh = gone.join("fresh");
    std::fs::rename(&fresh, root.join("fresh-hold")).unwrap();
    age(&gone, 3 * DAY);
    std::fs::rename(root.join("fresh-hold"), &fresh).unwrap();
    read_only(&gone.join(".scratch-wiped-7"));

    let cache = home.join("projects/p1/evals/cache");
    put(&cache, "target/t1/CACHEDIR.TAG", CACHEDIR_TAG);
    put(&cache, "target/t1/debug/deps/lib", "x");
    put(&cache, "validate/factory/t1/src/lib.rs", "x");
    put(&cache, "grade/t1/tree/lib.rs", "x");
    put(&cache, "mirrors/m.git/HEAD", "x");
    age(&cache, 3 * DAY);
    let busy = home.join("projects/p2/evals/cache");
    put(&busy, "target/t2/CACHEDIR.TAG", CACHEDIR_TAG);
    put(&busy, "target/t2/debug/deps/lib", "x");
    put(&busy, "validate.lock", "");
    age(&busy, 3 * DAY);
    let lock = std::fs::File::open(busy.join("validate.lock")).unwrap();
    lock.lock_shared().unwrap();

    let report = hub.sweep(true, true, "test");
    let expected: BTreeMap<PathBuf, String> = [
        (gone.join("proj/target"), "cargo_target"),
        (gone.join("web/node_modules"), "node_modules"),
        (gone.join("venv"), "python_venv"),
        (gone.join("go/pkg/mod"), "go_modules"),
        (gone.join("gomodcache"), "go_modules"),
        (gone.join(".scratch-wiped-7"), "scratch_leftover"),
        (cache.join("target/t1"), "eval_target"),
        (cache.join("validate/factory/t1"), "eval_validate"),
    ]
    .into_iter()
    .map(|(p, k)| (p, k.to_owned()))
    .collect();
    assert_eq!(kinds(&report), expected, "{report:#?}");
    let kept = reasons(&report.kept);
    assert_eq!(kept.get(&fresh.join("node_modules")).unwrap(), "fresh");
    assert_eq!(
        kept.get(&live_dir.join("web/node_modules")).unwrap(),
        "session"
    );
    assert_eq!(kept.get(&busy.join("target/t2")).unwrap(), "running");
    assert!(report.deleted.is_empty());
    assert!(
        gone.join("proj/target").exists(),
        "a dry run deletes nothing"
    );

    let report = hub.sweep(true, false, "test");
    let deleted: BTreeMap<PathBuf, String> = report
        .deleted
        .iter()
        .map(|d| (d.target.clone(), d.kind.as_str().to_owned()))
        .collect();
    assert_eq!(deleted, expected, "{report:#?}");
    assert!(report.failed.is_empty(), "{:#?}", report.failed);
    for (_, path) in expected.iter().map(|(p, k)| (k, p)) {
        assert!(!path.exists(), "{}", path.display());
    }
    for still in [
        gone.join("review.md"),
        gone.join(".removed"),
        gone.join("proj/src/main.rs"),
        gone.join("web/package.json"),
        gone.join("notes/target/readme.md"),
        gone.join("research/notes.md"),
        gone.join("research/cache/download/x.pdf"),
        gone.join("loose/plan.md"),
        gone.join("loose/example.com/m@v1.0.0/go.mod"),
        gone.join("paper/pkg/mod/notes.md"),
        gone.join("paper/pkg/mod/example.com/m@v1.0.0/go.mod"),
        gone.join("stray/pkg/mod/example.com/plan.md"),
        gone.join("stray/pkg/mod/example.com/m@v1.0.0/go.mod"),
        gone.join("fresh/node_modules/f.js"),
        live_dir.join("web/node_modules/a/index.js"),
        cache.join("grade/t1/tree/lib.rs"),
        cache.join("mirrors/m.git/HEAD"),
        busy.join("target/t2/debug/deps/lib"),
    ] {
        assert!(still.exists(), "{}", still.display());
    }
    for kind in [
        "cargo_target",
        "node_modules",
        "python_venv",
        "go_modules",
        "scratch_leftover",
        "eval_target",
        "eval_validate",
    ] {
        assert!(
            report.reclaimed_by.get(kind).is_some_and(|b| *b > 0),
            "{kind}"
        );
    }
    assert_eq!(
        report.reclaimed_by.values().sum::<u64>(),
        report.reclaimed_bytes
    );
    let last: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("build-sweep.json")).unwrap()).unwrap();
    assert_eq!(
        last["reclaimed_by"]["go_modules"],
        report.reclaimed_by["go_modules"]
    );

    drop(lock);
    let report = hub.sweep(true, false, "test");
    let deleted: Vec<PathBuf> = report.deleted.iter().map(|d| d.target.clone()).collect();
    assert_eq!(deleted, [busy.join("target/t2")], "{report:#?}");

    hub.kill_session(&live.record.id).unwrap();
}

#[test]
fn a_hub_on_a_custom_state_dir_leaves_a_sibling_projects_tree_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let custom = root.join("custom");
    let state = custom.join("hub");
    let cache = custom.join("projects/p1/evals/cache");
    put(&cache, "target/t1/CACHEDIR.TAG", CACHEDIR_TAG);
    put(&cache, "target/t1/debug/deps/lib", "x");
    put(&cache, "validate/factory/t1/src/lib.rs", "x");
    age(&cache, 3 * DAY);

    flywheel_hub::install_crypto_provider();
    let mut options = HubOptions::new(state.clone());
    options.default_shell = vec!["/bin/sh".into()];
    options.claude_config_dir = Some(root.join("claude-config"));
    options.codex_home = Some(root.join("codex-home"));
    options.flywheel_home =
        flywheel_hub::paths::flywheel_home_of(&state, Some(&root.join("home/hub")));
    assert_eq!(options.flywheel_home, None);
    let hub: Arc<Hub> = support::open_hub(options);

    let report = hub.sweep(true, false, "test");
    assert!(report.deleted.is_empty(), "{report:#?}");
    assert!(cache.join("target/t1/debug/deps/lib").exists());
    assert!(cache.join("validate/factory/t1/src/lib.rs").exists());
}
