#![cfg(unix)]

mod support;

use flywheel_hub::budget::shared::{BASEDIRS_ENV, ENV as BUILD_DIR_ENV, dir_for};
use flywheel_hub::budget::{BudgetConfig, FIFO_FILE, VARS};
use flywheel_hub::state::WorkspaceInput;
use flywheel_hub::{CreateSession, Hub, HubOptions};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn open(dir: &Path, budget: BudgetConfig) -> Arc<Hub> {
    let mut options = HubOptions::new(dir.join("state"));
    options.default_shell = vec!["/bin/sh".into()];
    options.build_budget = budget;
    support::open_hub(options)
}

fn workspace(hub: &Hub, folder: &Path) -> String {
    hub.create_workspace(WorkspaceInput {
        name: Some("budget".into()),
        folders: None,
        repos: Some(vec![folder.to_owned()]),
    })
    .unwrap()
    .id
}

fn session_env(
    hub: &Arc<Hub>,
    workspace: &str,
    out: &Path,
    budget: Option<bool>,
) -> BTreeMap<String, String> {
    let tmp = format!("{}.tmp", out.display());
    let view = hub
        .create_session(CreateSession {
            workspace_id: workspace.to_owned(),
            command: Some(vec![
                "/bin/sh".into(),
                "-c".into(),
                format!(
                    "env > '{tmp}' && mv '{tmp}' '{}'; exec sleep 600",
                    out.display()
                ),
            ]),
            build_budget: budget,
            ..CreateSession::default()
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !out.exists() {
        assert!(
            Instant::now() < deadline,
            "the session never wrote its environment"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    hub.kill_session(&view.record.id).unwrap();
    std::fs::read_to_string(out)
        .unwrap()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn sans_ids(mut env: BTreeMap<String, String>) -> BTreeMap<String, String> {
    for key in [
        "FLYWHEEL_HUB_SESSION",
        "FLYWHEEL_HUB_WORKSPACE",
        "OLDPWD",
        "SHLVL",
        "_",
    ] {
        env.remove(key);
    }
    env
}

#[test]
fn sessions_take_the_budget_unless_the_hub_env_or_the_session_says_otherwise() -> std::io::Result<()>
{
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("repo");
    std::fs::create_dir_all(&folder).unwrap();
    let theirs = |key: &str| std::env::var(key).ok();
    // SAFETY: the only test in this binary; no other thread reads the
    // environment while it changes.
    unsafe {
        std::env::remove_var("MAKEFLAGS");
        std::env::remove_var("CARGO_MAKEFLAGS");
    }

    let on = BudgetConfig {
        enabled: true,
        jobs: 6,
        test_threads: 3,
    };
    let hub = open(&dir.path().join("on"), on);
    let fifo = std::fs::canonicalize(dir.path().join("on/state").join(FIFO_FILE)).unwrap();
    let flags = format!("-j6 --jobserver-auth=fifo:{}", fifo.display());
    let ws = workspace(&hub, &folder);
    let got = session_env(&hub, &ws, &dir.path().join("env-on"), None);
    let want = [flags.as_str(), flags.as_str(), "3", "3"];
    for (key, value) in VARS.iter().zip(want) {
        let expected = theirs(key).unwrap_or_else(|| value.to_owned());
        assert_eq!(got.get(*key), Some(&expected), "{key}");
    }
    assert_eq!(got.get("TERM").map(String::as_str), Some("xterm-256color"));
    let opted_out = sans_ids(session_env(
        &hub,
        &ws,
        &dir.path().join("env-out"),
        Some(false),
    ));
    hub.shutdown(Duration::from_secs(5));
    drop(hub);

    let off = open(
        &dir.path().join("off"),
        BudgetConfig {
            enabled: false,
            ..on
        },
    );
    assert!(
        !dir.path().join("off/state").join(FIFO_FILE).exists(),
        "no pool with the budget off"
    );
    let ws = workspace(&off, &folder);
    let plain = sans_ids(session_env(&off, &ws, &dir.path().join("env-off"), None));
    off.shutdown(Duration::from_secs(5));
    drop(off);
    assert_eq!(
        opted_out, plain,
        "opting out leaves exactly the environment of a hub without it"
    );
    for key in VARS {
        assert_eq!(plain.get(key), theirs(key).as_ref(), "{key}");
    }

    // SAFETY: the only test in this binary; no other thread reads the
    // environment while it changes.
    unsafe {
        std::env::set_var("MAKEFLAGS", "-j2");
        std::env::set_var("CARGO_BUILD_JOBS", "5");
    }
    let hub = open(&dir.path().join("preset"), on);
    let ws = workspace(&hub, &folder);
    let preset = session_env(&hub, &ws, &dir.path().join("env-preset"), None);
    hub.shutdown(Duration::from_secs(5));
    assert_eq!(preset.get("MAKEFLAGS").map(String::as_str), Some("-j2"));
    assert_eq!(
        preset.get("CARGO_BUILD_JOBS").map(String::as_str),
        Some("5")
    );
    assert_eq!(
        preset.get("CARGO_MAKEFLAGS"),
        None,
        "no second pool beside the hub env's"
    );
    assert_eq!(
        preset.get("NEXTEST_TEST_THREADS"),
        Some(&theirs("NEXTEST_TEST_THREADS").unwrap_or_else(|| "3".to_owned()))
    );
    drop(hub);
    linked_worktrees_get_a_build_dir_and_sccache_learns_it(dir.path(), on)
}

fn git(dir: &Path, args: &[&str]) -> std::io::Result<()> {
    let ok = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()?
        .status
        .success();
    assert!(ok, "git {args:?}");
    Ok(())
}

fn linked_worktrees_get_a_build_dir_and_sccache_learns_it(
    root: &Path,
    on: BudgetConfig,
) -> std::io::Result<()> {
    let main = root.join("cargo-main");
    std::fs::create_dir_all(main.join("src"))?;
    git(&main, &["init", "-q", "-b", "main"])?;
    std::fs::write(main.join("Cargo.toml"), "[package]\nname = \"x\"\n")?;
    std::fs::write(main.join("src/lib.rs"), "")?;
    git(&main, &["add", "."])?;
    git(&main, &["commit", "-q", "-m", "c"])?;
    git(&main, &["worktree", "add", "-q", "-b", "wt", "../cargo-wt"])?;
    let linked = std::fs::canonicalize(root.join("cargo-wt"))?;
    let wt = linked.display().to_string();
    let run = |name: &str, budget: BudgetConfig, opt_in: Option<bool>| -> std::io::Result<_> {
        let hub = open(&root.join(name), budget);
        let state = std::fs::canonicalize(root.join(name).join("state"))?;
        let ws = workspace(&hub, &linked);
        let got = session_env(&hub, &ws, &root.join(format!("env-{name}")), opt_in);
        hub.shutdown(Duration::from_secs(5));
        drop(hub);
        let dir = dir_for(&state, &linked).display().to_string();
        Ok((got, dir))
    };
    let pair = |got: &BTreeMap<String, String>| {
        (
            got.get(BUILD_DIR_ENV).cloned(),
            got.get(BASEDIRS_ENV).cloned(),
        )
    };
    // SAFETY: the only test in this binary; no hub is open, so no other
    // thread reads the environment while it changes.
    unsafe {
        std::env::remove_var(BUILD_DIR_ENV);
        std::env::remove_var(BASEDIRS_ENV);
    }

    let (got, dir) = run("wt-fresh", on, None)?;
    assert_eq!(
        pair(&got),
        (Some(dir.clone()), Some(format!("{wt}:{dir}"))),
        "a linked cargo worktree gets its own build dir, and sccache both paths"
    );

    // SAFETY: as above.
    unsafe { std::env::set_var(BASEDIRS_ENV, format!("/op/cache:relative:{wt}")) };
    let (got, dir) = run("wt-merged", on, None)?;
    assert_eq!(
        pair(&got),
        (Some(dir.clone()), Some(format!("/op/cache:{wt}:{dir}"))),
        "the hub env's absolute dirs stay first; relative entries and duplicates drop"
    );

    // SAFETY: as above.
    unsafe { std::env::set_var(BUILD_DIR_ENV, "/op/build") };
    let (got, _) = run("wt-preset", on, None)?;
    assert_eq!(
        pair(&got),
        (
            Some("/op/build".to_owned()),
            Some(format!("/op/cache:relative:{wt}"))
        ),
        "a build dir in the hub env stands, and sccache keeps its own dirs"
    );

    // SAFETY: as above.
    unsafe {
        std::env::remove_var(BUILD_DIR_ENV);
        std::env::remove_var(BASEDIRS_ENV);
    }
    let (got, _) = run("wt-out", on, Some(false))?;
    assert_eq!(
        pair(&got),
        (None, None),
        "a session that opts out gets neither"
    );
    let (got, _) = run(
        "wt-off",
        BudgetConfig {
            enabled: false,
            ..on
        },
        None,
    )?;
    assert_eq!(
        pair(&got),
        (None, None),
        "a hub with the budget off adds neither"
    );
    Ok(())
}
