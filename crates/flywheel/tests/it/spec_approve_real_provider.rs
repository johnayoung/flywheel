//! Approving a hub spec through the real flywheel provider: the tasks it
//! writes are what the directory work source and the task loader read, and
//! a command check the loader would reject refuses the approval before
//! anything is written.

use flywheel::hub_flywheel::HubFlywheel;
use flywheel_core::loaders::load_task_file;
use flywheel_hub::hub::ViaProvider;
use flywheel_hub::specs::{Answer, SpecStore, parse_ask, parse_draft};
use flywheel_hub::state::StartPolicy;
use flywheel_hub::{Hub, HubOptions};
use flywheel_orchestrator::sources::{DirectoryWorkSource, WorkSource};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    state: PathBuf,
    repo: PathBuf,
    tasks: PathBuf,
    home: PathBuf,
    provider: HubFlywheel,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = std::process::Command::new("git")
        .args(["init", "-q", "-b", "main"])
        .current_dir(&repo)
        .status()
        .unwrap();
    assert!(git.success());
    let repo = repo.canonicalize().unwrap();
    let home = root.join("home");
    let project = flywheel_orchestrator::home::resolve_project(
        &flywheel_orchestrator::home::Home::at(&home),
        &repo,
    )
    .unwrap();
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    Fixture {
        _dir: dir,
        state,
        repo,
        tasks: project.paths.tasks(),
        home: home.clone(),
        provider: HubFlywheel::new("/bin/fw").with_home(&home),
    }
}

/// A ready spec: M1 with two parts, M2 without; `check_two` is C2's check.
fn ready_spec(f: &Fixture, check_two: &str) -> String {
    let store = SpecStore::new(&f.state);
    let ask = parse_ask(&json!({
        "name": "real", "request": "build it",
        "questions": [{
            "id": "q1", "theme": "t", "text": "t?", "why": "w", "stakes": "low",
            "options": [{"label": "a", "detail": "a"}, {"label": "b", "detail": "b"}],
            "recommended": 0
        }]
    }))
    .unwrap();
    let asked = store.ask("session-1", &f.repo, &ask, 1).unwrap();
    let id = asked.spec.id;
    let you = Answer {
        choice: Some(0),
        own: None,
        source: "you".into(),
    };
    store.answer(&id, "q1", &you, 2).unwrap();
    store.submit(&id, 3).unwrap();
    let part = |name: &str, criteria: Value| {
        json!({"name": name, "what": format!("build {name}"), "criteria": criteria,
               "interfaces": {"provides": [format!("{name} api")], "uses": []}})
    };
    let draft = parse_draft(&json!({
        "name": "Real", "size": "S", "outcome": "it is real",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "one", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test one"}},
            {"id": "C2", "text": "two", "visibility": "visible",
             "check": {"kind": "command", "how": check_two}},
            {"id": "C3", "text": "three", "visibility": "visible", "milestone": "M2",
             "check": {"kind": "manual", "how": "look at it"}}],
        "decisions": [{"text": "d", "source": "operator, q1"}],
        "milestones": [
            {"name": "M1 First", "what": "first",
             "parts": [part("Alpha", json!(["C1"])), part("Beta", json!(["C2"]))]},
            {"name": "M2 Second", "what": "second"}]
    }))
    .unwrap();
    store.draft("session-1", &draft, 4).unwrap();
    id
}

fn hub(f: &Fixture) -> Arc<Hub> {
    let hub = Hub::open(HubOptions::new(f.state.clone())).unwrap();
    // No builder starts: this test is about the tasks written.
    let mut tunables = hub.tunables();
    tunables.agent_starts.policy = StartPolicy::Off;
    hub.set_tunables(tunables);
    hub
}

fn task_files(f: &Fixture) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(phases) = std::fs::read_dir(f.tasks.join("active")) {
        for phase in phases.flatten() {
            for file in std::fs::read_dir(phase.path()).unwrap().flatten() {
                out.push(file.path());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn spec_approve_real_provider_writes_tasks_the_work_source_reads() {
    let f = fixture();
    let id = ready_spec(&f, "cargo test two");
    let hub = hub(&f);
    let view = hub
        .spec_approve(&id, Some(3), &ViaProvider(&f.provider))
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    // The loader reads each file, with the graders of its part.
    let files = task_files(&f);
    assert_eq!(files.len(), 3, "{files:?}");
    let alpha = load_task_file(
        files
            .iter()
            .find(|p| p.ends_with("real-m1-alpha.json"))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(alpha.graders.len(), 1);
    assert!(
        alpha.tags.iter().any(|t| t == "delivers:C1"),
        "{:?}",
        alpha.tags
    );
    // The directory work source lists all three and the prerequisites.
    let items = DirectoryWorkSource::new(&f.tasks).list_work().unwrap();
    let mut ids: Vec<&str> = items.iter().map(|i| i.task.id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(ids, ["real-m1-alpha", "real-m1-beta", "real-m2"]);
    let last = items.iter().find(|i| i.task.id == "real-m2").unwrap();
    let mut waits = last.prerequisites.clone();
    waits.sort();
    assert_eq!(waits, ["real-m1-alpha", "real-m1-beta"], "{last:?}");
    drop(view);
    let _ = f.repo;
}

#[test]
fn spec_approve_real_provider_refuses_a_check_the_loader_rejects_and_writes_nothing() {
    let f = fixture();
    // An unbalanced quote: not a shell command.
    let id = ready_spec(&f, "the 'hub shows it");
    let hub = hub(&f);
    let err = hub
        .spec_approve(&id, Some(3), &ViaProvider(&f.provider))
        .unwrap_err()
        .to_string();
    assert!(err.contains("criterion C2"), "{err}");
    assert!(err.contains("nothing was approved"), "{err}");
    assert!(task_files(&f).is_empty(), "{:?}", task_files(&f));
    let store = SpecStore::new(&f.state);
    assert_eq!(store.get(&id).unwrap().spec.state.as_str(), "ready");
    assert!(store.tasks(&id).unwrap().is_empty());
    assert!(!f.state.join("specs").exists() && store.get(&id).unwrap().spec.export_path.is_none());
}

/// A spec session's draft whose C2 check is `how`, as `spec_draft` hands it over.
fn drafted_json(how: &str) -> Value {
    json!({
        "name": "Real", "size": "S", "outcome": "it is real",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "one", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test one"}},
            {"id": "C2", "text": "two", "visibility": "visible",
             "check": {"kind": "command", "how": how}},
            {"id": "C3", "text": "three", "visibility": "visible",
             "check": {"kind": "manual", "how": "look at it"}}],
        "decisions": [{"text": "d", "source": "operator, q1"}],
        "milestones": [{"name": "M1 First", "what": "first"}]
    })
}

#[test]
fn spec_draft_real_provider_refuses_a_prose_check_and_accepts_a_command() {
    let f = fixture();
    let id = ready_spec(&f, "cargo test two");
    let hub = hub(&f);
    // What the server installs for a flywheel hub.
    hub.set_spec_work(Arc::new(flywheel_hub::hub::OwnedProvider(Arc::new(
        HubFlywheel::new("/bin/fw").with_home(&f.home),
    ))));
    // The check a spec session wrote on 2026-12-07: it does not parse as shell.
    let prose = "scripts/comments.sh --base b03b390d; exit 0 and output contains a row for each \
                 of rust, js, ... Fails today: the script does not exist (exit 127).";
    let call =
        |how: &str| hub.agent_spec_draft("session-1", &json!({ "draft": drafted_json(how) }));
    let err = call(prose).unwrap_err().to_string();
    assert!(
        err.contains("criterion C2")
            && !err.contains("criterion C1")
            && err.contains("one shell command line whose exit status is the result"),
        "{err}"
    );
    let store = SpecStore::new(&f.state);
    assert_eq!(store.get(&id).unwrap().draft.unwrap().version, 1);
    call("cargo test -p app two::").unwrap();
    assert_eq!(store.get(&id).unwrap().draft.unwrap().version, 2);
    // Drafting writes no task.
    assert!(task_files(&f).is_empty());
}
