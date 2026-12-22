use flywheel::hub_flywheel::HubFlywheel;
use flywheel_hub::hub::ViaProvider;
use flywheel_hub::specs::{Answer, Opening, SpecStore, parse_ask, parse_draft};
use flywheel_hub::state::StartPolicy;
use flywheel_hub::{Hub, HubOptions};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    _dir: tempfile::TempDir,
    state: PathBuf,
    repo: PathBuf,
    tasks: PathBuf,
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
        provider: HubFlywheel::new("/bin/fw").with_home(&home),
    }
}

fn ready_spec(f: &Fixture) -> String {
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
    let draft = parse_draft(&json!({
        "name": "Real", "outcome": "it is real",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [{"id": "C1", "text": "one"}, {"id": "C2", "text": "two"}]
    }))
    .unwrap();
    store
        .draft("session-1", &f.repo, &Opening::default(), &draft, 4)
        .unwrap();
    id
}

fn hub(f: &Fixture) -> Arc<Hub> {
    let hub = Hub::open(HubOptions::new(f.state.clone())).unwrap();
    let mut tunables = hub.tunables();
    tunables.agent_starts.policy = StartPolicy::Off;
    hub.set_tunables(tunables);
    hub
}

fn files_under(dir: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out.sort();
    out
}

#[test]
fn spec_approve_real_provider_exports_the_spec_and_writes_no_tasks() {
    let f = fixture();
    let id = ready_spec(&f);
    let hub = hub(&f);
    let view = hub
        .spec_approve(&id, &ViaProvider(&f.provider), None)
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    let export = PathBuf::from(view["spec"]["export_path"].as_str().unwrap());
    let markdown = std::fs::read_to_string(&export).unwrap();
    assert!(
        markdown.contains("## Done when\n\n- **C1**: one\n- **C2**: two\n"),
        "{markdown}"
    );
    assert!(
        view["build_error"]
            .as_str()
            .is_some_and(|e| e.contains("no workspace")),
        "a hub with no workspace for the folder starts no build session: {view}"
    );
    assert_eq!(view["build"], serde_json::Value::Null, "{view}");
    assert!(
        files_under(&f.tasks).is_empty(),
        "{:?}",
        files_under(&f.tasks)
    );
}
