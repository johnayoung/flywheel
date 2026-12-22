use super::{TestHub, support};
use crate::specs::{Work, draft, question, spec_id};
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
             [ -e '{root}/screen' ] && cat '{root}/screen'\n\
             exec sleep 600\n",
            root = root.display()
        ),
    );
    std::fs::copy(root.join("codex"), root.join("gemini")).unwrap();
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
    let said = refused(&hub, "/api/loops", looped("gemini", "gm")).await;
    assert!(said.contains("Gemini has no accounts here"), "{said}");
    let mut plain = looped("gemini", "gm");
    plain.as_object_mut().unwrap().remove("account");
    let made = hub.ok(Method::POST, "/api/loops", Some(plain)).await;
    assert_eq!(
        (&made["kind"], &made["account"]),
        (&json!("gemini"), &Value::Null),
        "{made}"
    );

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
    for (kind, account) in [
        ("codex", json!("work")),
        ("claude", Value::Null),
        ("gemini", Value::Null),
    ] {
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

async fn new_on(hub: &TestHub, wid: &str, account: &str, prompt: &str) -> (Value, Launch) {
    let session = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(
                json!({"workspace_id": wid, "kind": "codex", "account": account,
                        "prompt": prompt, "cols": 80, "rows": 24}),
            ),
        )
        .await;
    let launch = launch_of(hub, &session).await;
    (session, launch)
}

async fn tool(hub: &TestHub, launch: &Launch, tool: &str, arguments: Value) -> String {
    let answer: Value = hub
        .http
        .post(format!("http://{}/api/telemetry/mcp", hub.addr))
        .header(
            flywheel_hub::agent::SESSION_HEADER,
            &launch.env[flywheel_hub::report::SESSION_ENV],
        )
        .header(
            flywheel_hub::agent::SECRET_HEADER,
            &launch.env[flywheel_hub::report::SECRET_ENV],
        )
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": arguments}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let result = &answer["result"];
    assert_ne!(result["isError"], true, "{tool}: {answer}");
    result["content"][0]["text"].as_str().unwrap().to_owned()
}

async fn hook(launch: &Launch, event: &str, extra: Value) {
    let mut payload = json!({"session_id": THREAD, "hook_event_name": event});
    payload
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    reported(launch, "codex", event, payload).await;
}

async fn reported(launch: &Launch, source: &str, event: &str, payload: Value) {
    let socket = launch.env[flywheel_hub::report::SOCKET_ENV].clone();
    let report = flywheel_hub::report::Report {
        session: launch.env[flywheel_hub::report::SESSION_ENV].clone(),
        secret: launch.env[flywheel_hub::report::SECRET_ENV].clone(),
        source: source.into(),
        event: event.into(),
        detail: None,
        payload: Some(payload),
    };
    tokio::task::spawn_blocking(move || {
        flywheel_hub::report::send(std::path::Path::new(&socket), &report)
    })
    .await
    .unwrap()
    .unwrap();
}

async fn session_where(hub: &TestHub, what: &str, is: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let listed = hub.ok(Method::GET, "/api/sessions", None).await;
        let rows = listed.as_array().or_else(|| listed["sessions"].as_array());
        if let Some(found) = rows.unwrap().iter().find(|s| is(s)) {
            return found.clone();
        }
        assert!(Instant::now() < deadline, "no {what}: {listed}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

fn runs_on(hub: &TestHub, launch: &Launch, account: &str) {
    assert_eq!(
        launch.env.get("CODEX_HOME").map(String::as_str),
        login_home(hub, account).to_str(),
    );
}

fn allow_starts(hub: &TestHub) {
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.policy = flywheel_hub::state::StartPolicy::Allowed;
    hub.hub.set_tunables(tunables);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_an_agent_starts_runs_on_the_callers_login_or_the_one_it_names() {
    let (hub, wid) = start().await;
    allow_starts(&hub);
    add(&hub, "work", true).await;
    add(&hub, "home", true).await;
    let (_, lead) = new_on(&hub, &wid, "work", "lead").await;
    for (name, asked, want) in [
        ("inherits", None, Some("work")),
        ("named", Some("home"), Some("home")),
        ("own", Some("default"), None),
    ] {
        let mut arguments = json!({"name": name, "prompt": "do it"});
        if let Some(asked) = asked {
            arguments["account"] = asked.into();
        }
        tool(&hub, &lead, "start_session", arguments).await;
        let session = session_where(&hub, name, |s| s["name"] == name).await;
        assert_eq!(session["account"].as_str(), want, "{session}");
        let launch = launch_of(&hub, &session).await;
        match want {
            Some(want) => runs_on(&hub, &launch, want),
            None => assert_ne!(
                launch.env.get("CODEX_HOME"),
                lead.env.get("CODEX_HOME"),
                "the CLI's own login"
            ),
        }
    }
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spec_keeps_its_authors_login_when_resumed_and_when_built() {
    let (hub, wid) = start().await;
    allow_starts(&hub);
    add(&hub, "work", true).await;
    let (lead, launch) = new_on(&hub, &wid, "work", "lead").await;
    tool(
        &hub,
        &launch,
        "spec_start",
        json!({"request": "add a dark mode"}),
    )
    .await;
    let author = session_where(&hub, "spec author", |s| {
        s["kind"] == "codex" && s["id"] != lead["id"]
    })
    .await;
    let launch = launch_of(&hub, &author).await;
    runs_on(&hub, &launch, "work");
    let said = tool(
        &hub,
        &launch,
        "spec_ask",
        json!({"name": "dark-mode", "request": "add a dark mode",
               "questions": [question("q1", "default")]}),
    )
    .await;
    let spec = spec_id(&said);
    hub.ok(
        Method::POST,
        &format!("/api/specs/{spec}/answer"),
        Some(json!({"qid": "q1", "choice": 0})),
    )
    .await;

    let author = author["id"].as_str().unwrap();
    hub.ok(Method::POST, &format!("/api/sessions/{author}/kill"), None)
        .await;
    hub.wait_exited(author).await;
    let resumed = hub
        .ok(
            Method::POST,
            &format!("/api/specs/{spec}/resume"),
            Some(json!({})),
        )
        .await;
    let launch = launch_of(&hub, &resumed["session"]).await;
    runs_on(&hub, &launch, "work");

    hub.ok(
        Method::POST,
        &format!("/api/specs/{spec}/submit"),
        Some(json!({})),
    )
    .await;
    tool(&hub, &launch, "spec_draft", json!({ "draft": draft() })).await;
    let (owner, work) = (std::sync::Arc::clone(&hub.hub), Work::new(hub.dir.path()));
    let approved = tokio::task::spawn_blocking(move || owner.spec_approve(&spec, &work).unwrap())
        .await
        .unwrap();
    assert!(approved.get("build_error").is_none(), "{approved}");
    let build = session_where(&hub, "build session", |s| s["name"] == "build-dark-mode").await;
    let launch = launch_of(&hub, &build).await;
    runs_on(&hub, &launch, "work");
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_auto_handoff_keeps_the_login() {
    let (hub, wid) = start().await;
    let mut tunables = hub.hub.tunables();
    tunables.handoff.soft_pct = 50;
    tunables.handoff.hard_pct = 75;
    hub.hub.set_tunables(tunables);
    add(&hub, "work", true).await;
    let hint = "Ask Codex to do anything";
    let idle = include_str!("../../../detect/fixtures/codex-idle.txt")
        .replace(hint, &format!("\x1b[2m{hint}\x1b[0m"));
    std::fs::write(hub.dir.path().join("screen"), idle).unwrap();
    let (session, launch) = new_on(&hub, &wid, "work", "land the parser").await;
    write_rollout(&hub, THREAD);
    let rollout = hub.dir.path().join(format!(
        "codex-home/sessions/2026/11/02/rollout-2026-11-02T10-00-00-{THREAD}.jsonl"
    ));
    hook(&launch, "SessionStart", json!({"source": "startup"})).await;
    hook(
        &launch,
        "UserPromptSubmit",
        json!({"prompt": "land the parser"}),
    )
    .await;
    let count = json!({"timestamp": chrono::Utc::now().to_rfc3339(), "type": "event_msg",
        "payload": {"type": "token_count", "info": {
            "total_token_usage": {"input_tokens": 90_000, "output_tokens": 10},
            "last_token_usage": {"input_tokens": 90_000, "total_tokens": 90_010},
            "model_context_window": 100_000}}});
    let before = std::fs::read_to_string(&rollout).unwrap();
    std::fs::write(&rollout, format!("{before}{count}\n")).unwrap();
    hook(
        &launch,
        "Stop",
        json!({"last_assistant_message": "half done"}),
    )
    .await;
    let warned = queue_delivers(&hub, &session).await;
    hook(&launch, "UserPromptSubmit", json!({ "prompt": warned })).await;
    hook(
        &launch,
        "Stop",
        json!({"last_assistant_message": "state saved"}),
    )
    .await;
    let next = session_where(&hub, "successor", |s| s["continues"] == session["id"]).await;
    assert_eq!(next["account"], "work", "{next}");
    let launch = launch_of(&hub, &next).await;
    runs_on(&hub, &launch, "work");
    hub.stop().await;
}

async fn queue_delivers(hub: &TestHub, session: &Value) -> String {
    let path = format!("/api/sessions/{}/queue", session["id"].as_str().unwrap());
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let queue = hub.ok(Method::GET, &path, None).await;
        let mut items = queue["items"].as_array().into_iter().flatten();
        if let Some(item) = items.find(|i| i["state"] == "delivered") {
            return item["text"].as_str().unwrap().to_owned();
        }
        assert!(Instant::now() < deadline, "never delivered: {queue}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn status_is(hub: &TestHub, session: &Value, want: &str) -> Value {
    let id = session["id"].as_str().unwrap().to_owned();
    session_where(hub, &format!("{want} status"), |s| {
        s["id"] == id.as_str() && s["agent"]["status"] == want
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_whose_stop_report_was_lost_ends_from_its_rollout() {
    let (hub, wid) = start().await;
    let (session, launch) = new_on(&hub, &wid, "default", "fix it").await;
    write_rollout(&hub, THREAD);
    let rollout = hub.dir.path().join(format!(
        "codex-home/sessions/2026/11/02/rollout-2026-11-02T10-00-00-{THREAD}.jsonl"
    ));
    let ends = |payload: Value| {
        let line = json!({"timestamp": chrono::Utc::now().to_rfc3339(), "type": "event_msg",
                          "payload": payload});
        let before = std::fs::read_to_string(&rollout).unwrap();
        std::fs::write(&rollout, format!("{before}{line}\n")).unwrap();
    };
    hook(&launch, "SessionStart", json!({"source": "startup"})).await;
    hook(&launch, "UserPromptSubmit", json!({"prompt": "fix it"})).await;
    status_is(&hub, &session, "working").await;
    ends(json!({"type": "task_complete", "last_agent_message": "Fixed it."}));
    let done = status_is(&hub, &session, "done").await;
    assert_eq!(done["answer"]["text"], "Fixed it.", "{done}");

    hook(
        &launch,
        "Stop",
        json!({"last_assistant_message": "Fixed it."}),
    )
    .await;
    hook(&launch, "UserPromptSubmit", json!({"prompt": "again"})).await;
    status_is(&hub, &session, "working").await;
    tokio::time::sleep(flywheel_hub::report::LOST_AFTER + Duration::from_secs(2)).await;
    status_is(&hub, &session, "working").await;
    ends(json!({"type": "turn_aborted", "reason": "interrupted"}));
    status_is(&hub, &session, "idle").await;
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_turn_whose_stop_report_was_lost_ends_from_its_status_line() {
    const CONVERSATION: &str = "3e7043a5-65fe-47b0-beeb-e65c36376721";
    let (hub, wid) = start().await;
    let session = hub
        .ok(
            Method::POST,
            "/api/sessions",
            Some(json!({"workspace_id": wid, "kind": "gemini", "cols": 80, "rows": 24})),
        )
        .await;
    let launch = launch_of(&hub, &session).await;
    let of = |extra: Value| {
        let mut payload =
            json!({"conversationId": CONVERSATION, "rootConversationId": CONVERSATION});
        payload
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        payload
    };
    reported(&launch, "gemini", "SessionStart", of(json!({}))).await;
    reported(
        &launch,
        "gemini",
        "PreInvocation",
        of(json!({"invocationNum": 0, "lastUserInput": "fix it"})),
    )
    .await;
    status_is(&hub, &session, "working").await;
    reported(
        &launch,
        "gemini",
        "statusline",
        json!({"agent_state": "idle", "conversation_id": CONVERSATION}),
    )
    .await;
    status_is(&hub, &session, "working").await;
    status_is(&hub, &session, "done").await;
    hub.stop().await;
}

#[tokio::test]
async fn gemini_says_it_has_no_accounts_wherever_one_is_asked_for() {
    let (hub, wid) = start().await;
    let listed = hub.ok(Method::GET, "/api/accounts", None).await;
    let gemini = listed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "gemini")
        .unwrap();
    assert_eq!(gemini["supported"], false, "{gemini}");
    let why = "Gemini has no accounts here";
    let said = refused(
        &hub,
        "/api/sessions",
        json!({"workspace_id": wid, "kind": "gemini", "account": "work", "cols": 80, "rows": 24}),
    )
    .await;
    assert!(said.contains(why), "{said}");
    let state = hub.dir.path().join("state");
    let (code, out, err) = super::cli(&hub, &["account", "ls"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains(why), "{out}");
    assert!(!state.join("gemini-accounts").exists());
    hub.stop().await;
}
