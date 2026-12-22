use super::{TestHub, support};
use flywheel_hub::accounts::codex;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::time::Instant;

const THREAD: &str = "01a07c85-9201-7123-8801-041350ceed6a";

struct Launch {
    args: Vec<String>,
    env: HashMap<String, String>,
}

async fn start() -> (TestHub, String) {
    let hub = TestHub::start(tempfile::tempdir().unwrap(), "exec sleep 600").await;
    let root = hub.dir.path();
    std::fs::create_dir_all(root.join("launches")).unwrap();
    support::write_script(
        &root.join("codex"),
        &format!(
            "#!/bin/sh\n\
             case \"$1 $2\" in\n\
             'login status') [ -e \"$CODEX_HOME/signed-in\" ]; exit $? ;;\n\
             'logout '*) echo \"$CODEX_HOME\" >> '{root}/logouts'; rm \"$CODEX_HOME/signed-in\"; exit 0 ;;\n\
             esac\n\
             at='{root}/launches/'$FLYWHEEL_HUB_SESSION\n\
             printf '%s\\0' \"$@\" > \"$at.args\"\n\
             env -0 > \"$at.tmp\" && mv \"$at.tmp\" \"$at.env\"\n\
             exec sleep 600\n",
            root = root.display()
        ),
    );
    let wid = hub.workspace().await;
    (hub, wid)
}

fn login_home(hub: &TestHub, name: &str) -> PathBuf {
    codex::home(&hub.dir.path().join("state"), name)
}

async fn add(hub: &TestHub, name: &str, signed_in: bool) -> Value {
    let added = hub
        .ok(
            Method::POST,
            "/api/accounts/codex",
            Some(json!({ "name": name })),
        )
        .await;
    if signed_in {
        std::fs::write(login_home(hub, name).join("signed-in"), "").unwrap();
    }
    added
}

async fn launch_of(hub: &TestHub, session: &Value) -> Launch {
    let id = session["id"].as_str().unwrap();
    let at = hub.dir.path().join("launches").join(id);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !at.with_extension("env").exists() {
        assert!(Instant::now() < deadline, "{id} never launched");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let read = |extension: &str| {
        let raw = std::fs::read_to_string(at.with_extension(extension)).unwrap();
        raw.split_terminator('\0')
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    Launch {
        args: read("args"),
        env: read("env")
            .iter()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
    }
}

async fn refused(hub: &TestHub, path: &str, body: Value) -> String {
    let (status, said) = hub.call(Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    said["error"].as_str().unwrap().to_owned()
}

async fn hold_thread(hub: &TestHub, session: &Value, launch: &Launch, thread: &str) {
    let id = session["id"].as_str().unwrap();
    flywheel_hub::report::send(
        std::path::Path::new(&launch.env[flywheel_hub::report::SOCKET_ENV]),
        &flywheel_hub::report::Report {
            session: id.to_owned(),
            secret: launch.env[flywheel_hub::report::SECRET_ENV].clone(),
            source: "codex".into(),
            event: "notify".into(),
            detail: None,
            payload: Some(json!({
                "type": "agent-turn-complete", "thread-id": thread, "turn-id": "t1",
                "last-assistant-message": "done",
            })),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let now = hub
            .ok(Method::GET, &format!("/api/sessions/{id}"), None)
            .await;
        if now["agent_session_id"] == thread {
            return;
        }
        assert!(Instant::now() < deadline, "{now}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn write_rollout(hub: &TestHub, thread: &str) {
    let day = hub.dir.path().join("codex-home/sessions/2026/11/02");
    std::fs::create_dir_all(&day).unwrap();
    let meta = json!({"timestamp": "2026-11-02T10:00:00Z", "type": "session_meta",
        "payload": {"id": thread, "cwd": hub.repo(), "timestamp": "2026-11-02T10:00:00Z"}});
    let said = json!({"timestamp": "2026-11-02T10:00:01Z", "type": "event_msg",
        "payload": {"type": "user_message", "message": "fix it"}});
    std::fs::write(
        day.join(format!("rollout-2026-11-02T10-00-00-{thread}.jsonl")),
        format!("{meta}\n{said}\n"),
    )
    .unwrap();
}

#[tokio::test]
async fn a_codex_login_is_added_checked_and_removed_without_touching_the_shared_home() {
    let (hub, _) = start().await;
    let shared = hub.dir.path().join("codex-home");
    std::fs::create_dir_all(shared.join("skills")).unwrap();
    std::fs::write(shared.join("skills/mine.md"), "keep").unwrap();
    std::fs::write(shared.join("signed-in"), "").unwrap();
    let added = add(&hub, "work", false).await;
    let home = login_home(&hub, "work");
    assert_eq!(added["signed_in"], false, "{added}");
    assert_eq!(
        added["login_command"],
        format!("CODEX_HOME={} codex login", home.display())
    );
    std::fs::write(home.join("signed-in"), "").unwrap();
    let checked = hub.ok(Method::GET, "/api/accounts/codex/work", None).await;
    assert_eq!(checked["signed_in"], true, "{checked}");
    let (status, said) = hub
        .call(
            Method::POST,
            "/api/accounts/codex",
            Some(json!({"name": "work"})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");

    let listed = hub.ok(Method::GET, "/api/accounts", None).await;
    let agents = listed["agents"].as_array().unwrap();
    let names = |kind: &str| {
        let agent = agents.iter().find(|a| a["kind"] == kind).unwrap();
        assert_eq!(agent["supported"], true, "{agent}");
        agent["accounts"].as_array().unwrap().len()
    };
    assert_eq!((names("claude"), names("codex")), (0, 1));
    let old = hub.ok(Method::GET, "/api/claude-accounts", None).await;
    assert_eq!(old["accounts"], json!([]), "{old}");
    for no_such in ["/api/accounts/shell", "/api/accounts/nope"] {
        let (status, said) = hub
            .call(Method::POST, no_such, Some(json!({"name": "x"})))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{said}");
    }

    hub.ok(Method::DELETE, "/api/accounts/codex/work", None)
        .await;
    assert!(!home.exists());
    assert!(shared.join("skills/mine.md").exists());
    assert!(shared.join("signed-in").exists());
    let logouts = std::fs::read_to_string(hub.dir.path().join("logouts")).unwrap();
    assert_eq!(logouts.trim(), home.to_str().unwrap());
    hub.stop().await;
}

#[tokio::test]
async fn a_session_runs_on_its_login_and_never_on_another_agents() {
    let (hub, wid) = start().await;
    let state = hub.dir.path().join("state");
    flywheel_hub::accounts::add(&state, "tok", "sk-ant-oat01-x", false).unwrap();
    add(&hub, "work", true).await;
    add(&hub, "new", false).await;
    let new = |kind: &str, account: &str| json!({"workspace_id": wid, "kind": kind, "account": account, "cols": 80, "rows": 24});

    let session = hub
        .ok(Method::POST, "/api/sessions", Some(new("codex", "work")))
        .await;
    assert_eq!(session["account"], "work", "{session}");
    let launch = launch_of(&hub, &session).await;
    assert_eq!(
        launch.env["CODEX_HOME"],
        login_home(&hub, "work").to_str().unwrap()
    );
    for outranks in codex::OUTRANKING_ENV {
        assert!(!launch.env.contains_key(*outranks), "{outranks}");
    }

    let own = hub
        .ok(Method::POST, "/api/sessions", Some(new("codex", "default")))
        .await;
    assert!(own.get("account").is_none(), "{own}");
    let own = launch_of(&hub, &own).await;
    assert_ne!(own.env.get("CODEX_HOME"), launch.env.get("CODEX_HOME"));

    let said = refused(&hub, "/api/sessions", new("codex", "new")).await;
    assert!(
        said.contains("not signed in") && said.contains("codex login"),
        "{said}"
    );
    let said = refused(&hub, "/api/sessions", new("codex", "tok")).await;
    assert!(said.contains("no Codex login \"tok\""), "{said}");
    let said = refused(&hub, "/api/sessions", new("claude", "work")).await;
    assert!(said.contains("no Claude account \"work\""), "{said}");
    let (status, _) = hub
        .call(Method::DELETE, "/api/accounts/codex/work", None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "in use");
    hub.stop().await;
}

#[tokio::test]
async fn a_codex_conversation_stays_on_its_login() {
    let (hub, wid) = start().await;
    add(&hub, "work", true).await;
    add(&hub, "home", true).await;
    let new = |extra: Value| {
        let mut body = json!({"workspace_id": wid, "kind": "codex", "cols": 80, "rows": 24});
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let first = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(new(json!({"account": "work"}))),
        )
        .await;
    let launch = launch_of(&hub, &first).await;
    write_rollout(&hub, THREAD);
    hold_thread(&hub, &first, &launch, THREAD).await;
    let id = first["id"].as_str().unwrap().to_owned();

    let (status, said) = hub
        .call(
            Method::POST,
            "/api/sessions",
            Some(new(json!({"resume": THREAD}))),
        )
        .await;
    assert!(
        status.is_client_error(),
        "one live session a thread: {said}"
    );

    hub.ok(Method::POST, &format!("/api/sessions/{id}/kill"), None)
        .await;
    hub.wait_exited(&id).await;
    for other in ["home", "default"] {
        let said = refused(
            &hub,
            "/api/sessions",
            new(json!({"resume": THREAD, "account": other})),
        )
        .await;
        assert!(
            said.contains("held under login work") && said.contains("fw hub continue"),
            "{said}"
        );
    }
    let resumed = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(new(json!({"resume": THREAD}))),
        )
        .await;
    assert_eq!(resumed["account"], "work", "{resumed}");
    let launch = launch_of(&hub, &resumed).await;
    assert!(launch.args.ends_with(&["resume".into(), THREAD.into()]));
    assert_eq!(
        launch.env["CODEX_HOME"],
        login_home(&hub, "work").to_str().unwrap()
    );
    for old in ["args", "env"] {
        let file = hub.dir.path().join("launches").join(&id);
        std::fs::remove_file(file.with_extension(old)).unwrap();
    }
    let path = format!("/api/sessions/{id}/relaunch");
    let again = hub.ok(Method::POST, &path, Some(json!({}))).await;
    let launch = launch_of(&hub, &again).await;
    assert!(!launch.args.contains(&"resume".to_owned()), "a new thread");
    assert_eq!(
        launch.env["CODEX_HOME"],
        login_home(&hub, "work").to_str().unwrap()
    );

    let resumed = resumed["id"].as_str().unwrap();
    let onward = hub
        .ok(
            Method::POST,
            &format!("/api/sessions/{resumed}/continue"),
            Some(json!({"prompt": "carry on", "account": "home"})),
        )
        .await;
    assert_eq!(onward["account"], "home", "{onward}");
    let launch = launch_of(&hub, &onward).await;
    assert!(!launch.args.contains(&"resume".to_owned()));
    assert_eq!(
        launch.env["CODEX_HOME"],
        login_home(&hub, "home").to_str().unwrap()
    );
    hub.stop().await;
}

#[tokio::test]
async fn loops_and_reviews_take_the_login_of_their_own_agent() {
    let (hub, wid) = start().await;
    add(&hub, "work", true).await;
    let looped = |kind: &str, name: &str| {
        json!({"name": name, "goal": "Write found.md.", "workspace_id": wid, "kind": kind,
               "account": "work", "checks": [{"id": "D-1", "command": "test -f found.md"}]})
    };
    let made = hub
        .ok(Method::POST, "/api/loops", Some(looped("codex", "cx")))
        .await;
    assert_eq!(made["account"], "work", "{made}");
    let said = refused(&hub, "/api/loops", looped("claude", "cc")).await;
    assert!(said.contains("no Claude account \"work\""), "{said}");

    let author = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(
                json!({"workspace_id": wid, "kind": "codex", "account": "work",
                        "cols": 80, "rows": 24, "worktree": {"task": "topic"}}),
            ),
        )
        .await;
    let launch = launch_of(&hub, &author).await;
    let tree = PathBuf::from(&launch.env["PWD"]);
    std::fs::write(tree.join("new.txt"), "x\n").unwrap();
    super::git(&tree, &["add", "."]);
    super::git(&tree, &["commit", "-q", "-m", "change"]);
    let id = author["id"].as_str().unwrap();
    for (kind, account) in [("codex", json!("work")), ("claude", Value::Null)] {
        let launched = hub
            .ok(
                Method::POST,
                &format!("/api/sessions/{id}/review/reviewer"),
                Some(json!({"kind": kind})),
            )
            .await;
        let reviewer = &launched["reviewer"];
        assert_eq!(reviewer["kind"], kind, "{launched}");
        assert_eq!(reviewer["account"], account, "{launched}");
    }
    hub.stop().await;
}

#[tokio::test]
async fn each_login_shows_the_quota_its_own_sessions_read() {
    let (hub, wid) = start().await;
    add(&hub, "work", true).await;
    add(&hub, "home", true).await;
    let session = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(
                json!({"workspace_id": wid, "kind": "codex", "account": "work",
                        "cols": 80, "rows": 24}),
            ),
        )
        .await;
    let launch = launch_of(&hub, &session).await;
    write_rollout(&hub, THREAD);
    let now = chrono::Utc::now();
    let window = |used: f64, minutes: u64| json!({"used_percent": used, "window_minutes": minutes, "resets_at": now.timestamp() + 3600});
    let count = json!({"timestamp": now.to_rfc3339(), "type": "event_msg", "payload": {
        "type": "token_count",
        "info": {"total_token_usage": {"input_tokens": 9, "cached_input_tokens": 0, "output_tokens": 1}},
        "rate_limits": {"primary": window(61.0, 300), "secondary": window(12.0, 10080)},
    }});
    let rollout = hub.dir.path().join(format!(
        "codex-home/sessions/2026/11/02/rollout-2026-11-02T10-00-00-{THREAD}.jsonl"
    ));
    let before = std::fs::read_to_string(&rollout).unwrap();
    std::fs::write(&rollout, format!("{before}{count}\n")).unwrap();
    hold_thread(&hub, &session, &launch, THREAD).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let work = hub.ok(Method::GET, "/api/accounts/codex/work", None).await;
        if work["quota"][0]["used_pct"] == 61.0 {
            break;
        }
        assert!(Instant::now() < deadline, "{work}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let home = hub.ok(Method::GET, "/api/accounts/codex/home", None).await;
    assert!(home.get("quota").is_none(), "{home}");
    hub.stop().await;
}
