use super::{TestHub, support};
use crate::specs::{Work, draft, question, spec_id};
use flywheel_hub::accounts::codex;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

const THREAD: &str = "01a07c85-9201-7123-8801-041350ceed6a";

struct Launch {
    args: Vec<String>,
    env: HashMap<String, String>,
}

async fn start() -> (TestHub, String) {
    let hub = TestHub::start_new().await;
    let root = hub.dir.path();
    support::write(&root.join("launches/.keep"), "");
    let script = format!(
        "#!/bin/sh\n\
             case \"$1 $2\" in\n\
             'login status') [ -e \"$CODEX_HOME/signed-in\" ]; exit $? ;;\n\
             'debug models') cat \"$CODEX_HOME/models.json\" || exit 4; exit 0 ;;\n\
             'logout '*) echo \"$CODEX_HOME\" >> '{root}/logouts'; rm \"$CODEX_HOME/signed-in\"; exit 0 ;;\n\
             esac\n\
             at='{root}/launches/'$FLYWHEEL_HUB_SESSION\n\
             printf '%s\\0' \"$@\" > \"$at.args\"\n\
             env -0 > \"$at.tmp\" && mv \"$at.tmp\" \"$at.env\"\n\
             [ -e '{root}/screen' ] && cat '{root}/screen'\n\
             exec sleep 600\n",
        root = root.display()
    );
    for agent in ["claude", "codex", "gemini"] {
        support::write_script(&root.join(agent), &script);
    }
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
        support::write(&login_home(hub, name).join("signed-in"), "");
    }
    added
}

async fn launch_of(hub: &TestHub, session: &Value) -> Launch {
    let at = hub
        .dir
        .path()
        .join("launches")
        .join(support::text(session, "id"));
    let env = support::eventually_async("the launch", support::WAIT, async || {
        std::fs::read_to_string(at.with_extension("env")).ok()
    })
    .await;
    let args = support::typed(&at.with_extension("args"));
    Launch {
        args: args.split_terminator('\0').map(str::to_owned).collect(),
        env: env
            .split_terminator('\0')
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect(),
    }
}

async fn refused(hub: &TestHub, path: &str, body: Value) -> String {
    let (status, said) = hub.call(Method::POST, path, Some(body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    support::text(&said, "error").to_owned()
}

async fn hold_thread(hub: &TestHub, session: &Value, launch: &Launch, thread: &str) {
    let done = json!({"type": "agent-turn-complete", "thread-id": thread, "turn-id": "t1",
                      "last-assistant-message": "done"});
    support::report(&launch.env, "codex", "notify", done).await;
    let path = format!("/api/sessions/{}", support::text(session, "id"));
    support::eventually_async("the thread", support::WAIT, async || {
        let now = hub.ok(Method::GET, &path, None).await;
        if now["agent_session_id"] == thread {
            Ok(())
        } else {
            Err(now)
        }
    })
    .await;
}

fn rollout(hub: &TestHub, thread: &str) -> PathBuf {
    hub.dir.path().join(format!(
        "codex-home/sessions/2026/11/02/rollout-2026-11-02T10-00-00-{thread}.jsonl"
    ))
}

fn write_rollout(hub: &TestHub, thread: &str) {
    let meta = json!({"timestamp": "2026-11-02T10:00:00Z", "type": "session_meta",
        "payload": {"id": thread, "cwd": hub.repo(), "timestamp": "2026-11-02T10:00:00Z"}});
    let said = json!({"timestamp": "2026-11-02T10:00:01Z", "type": "event_msg",
        "payload": {"type": "user_message", "message": "fix it"}});
    support::write(&rollout(hub, thread), &format!("{meta}\n{said}\n"));
}

fn add_to_rollout(hub: &TestHub, payload: &Value) {
    let path = rollout(hub, THREAD);
    let line = json!({"timestamp": chrono::Utc::now().to_rfc3339(), "type": "event_msg",
                      "payload": payload});
    support::write(&path, &format!("{}{line}\n", support::typed(&path)));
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
    let path = format!("/api/sessions/{id}/relaunch");
    let (status, held) = hub.call(Method::POST, &path, Some(json!({}))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{held}");
    assert!(
        support::text(&held, "error").contains("its conversation is open in session"),
        "{held}"
    );
    let other = resumed["id"].as_str().unwrap();
    hub.ok(Method::POST, &format!("/api/sessions/{other}/kill"), None)
        .await;
    hub.wait_exited(other).await;
    for old in ["args", "env"] {
        let file = hub.dir.path().join("launches").join(&id);
        std::fs::remove_file(file.with_extension(old)).unwrap();
    }
    let again = hub.ok(Method::POST, &path, Some(json!({}))).await;
    let launch = launch_of(&hub, &again).await;
    assert!(launch.args.ends_with(&["resume".into(), THREAD.into()]));
    assert_eq!(
        launch.env["CODEX_HOME"],
        login_home(&hub, "work").to_str().unwrap()
    );

    let onward = hub
        .ok(
            Method::POST,
            &format!("/api/sessions/{id}/continue"),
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
    let count = json!({
        "type": "token_count",
        "info": {"total_token_usage": {"input_tokens": 9, "cached_input_tokens": 0, "output_tokens": 1}},
        "rate_limits": {"primary": window(61.0, 300), "secondary": window(12.0, 10080)},
    });
    add_to_rollout(&hub, &count);
    hold_thread(&hub, &session, &launch, THREAD).await;
    support::eventually_async("the quota", support::WAIT, async || {
        let work = hub.ok(Method::GET, "/api/accounts/codex/work", None).await;
        if work["quota"][0]["used_pct"] == 61.0 {
            Ok(())
        } else {
            Err(work)
        }
    })
    .await;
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
    let secret = |name: &str| launch.env[name].clone();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": tool, "arguments": arguments}});
    let request = hub
        .http
        .post(format!("http://{}/api/telemetry/mcp", hub.addr))
        .header(
            flywheel_hub::agent::SESSION_HEADER,
            secret(flywheel_hub::report::SESSION_ENV),
        )
        .header(
            flywheel_hub::agent::SECRET_HEADER,
            secret(flywheel_hub::report::SECRET_ENV),
        );
    let (_, answer) = super::answer(request.json(&body)).await;
    let result = &answer["result"];
    assert_ne!(result["isError"], true, "{tool}: {answer}");
    support::text(&result["content"][0], "text").to_owned()
}

async fn hook(launch: &Launch, event: &str, extra: Value) {
    let mut payload = json!({"session_id": THREAD, "hook_event_name": event});
    for (key, value) in extra.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    support::report(&launch.env, "codex", event, payload).await;
}

async fn session_where(hub: &TestHub, what: &str, is: impl Fn(&Value) -> bool) -> Value {
    support::eventually_async(what, support::WAIT, async || {
        let listed = hub.ok(Method::GET, "/api/sessions", None).await;
        let found = listed["sessions"]
            .as_array()
            .and_then(|all| all.iter().find(|s| is(s)).cloned());
        found.ok_or(listed)
    })
    .await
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

const TOKEN: &str = "sk-ant-oat01-spec";
const TOKEN_ENV: &str = "CLAUDE_CODE_OAUTH_TOKEN";

async fn account(hub: &TestHub, kind: &str, name: &str) {
    if kind == "codex" {
        add(hub, name, true).await;
    } else {
        let state = hub.dir.path().join("state");
        let added = flywheel_hub::accounts::add(&state, name, TOKEN, false);
        assert!(added.is_ok(), "{added:?}");
    }
}

fn on_login(hub: &TestHub, kind: &str, launch: &Launch, account: Option<&str>) {
    if kind == "codex" {
        let home = launch.env.get("CODEX_HOME").map(PathBuf::from);
        assert_eq!(home == Some(login_home(hub, "work")), account.is_some());
    } else {
        let token = launch.env.get(TOKEN_ENV).map(String::as_str);
        assert_eq!(token == Some(TOKEN), account.is_some());
    }
}

async fn end(hub: &TestHub, id: &str) {
    hub.ok(Method::POST, &format!("/api/sessions/{id}/kill"), None)
        .await;
    hub.wait_exited(id).await;
}

async fn asked_spec(hub: &TestHub, wid: &str, kind: &str, login: Option<&str>) -> (String, String) {
    let mut lead = json!({"workspace_id": wid, "kind": kind, "prompt": "lead",
                          "cols": 80, "rows": 24});
    if let Some(login) = login {
        lead["account"] = login.into();
    }
    let lead = hub.ok(Method::POST, "/api/sessions", Some(lead)).await;
    let launch = launch_of(hub, &lead).await;
    let request = json!({"request": "add a dark mode"});
    tool(hub, &launch, "spec_start", request).await;
    let author = session_where(hub, "spec author", |s| {
        s["kind"] == kind && s["id"] != lead["id"]
    })
    .await;
    end(hub, support::text(&lead, "id")).await;
    assert_eq!(author["account"].as_str(), login, "{author}");
    let launch = launch_of(hub, &author).await;
    on_login(hub, kind, &launch, login);
    let said = tool(
        hub,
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
    let author = support::text(&author, "id").to_owned();
    end(hub, &author).await;
    (spec, author)
}

async fn drafted(hub: &TestHub, spec: &str, launch: &Launch) {
    let submit = format!("/api/specs/{spec}/submit");
    hub.ok(Method::POST, &submit, Some(json!({}))).await;
    tool(hub, launch, "spec_draft", json!({ "draft": draft() })).await;
}

async fn approve(hub: &TestHub, spec: &str) -> Value {
    let (owner, work) = (std::sync::Arc::clone(&hub.hub), Work::new(hub.dir.path()));
    let spec = spec.to_owned();
    let approved = tokio::task::spawn_blocking(move || {
        owner
            .spec_approve(&spec, &work, None)
            .map_err(|e| e.to_string())
    })
    .await;
    let Ok(Ok(view)) = approved else {
        panic!("not approved: {approved:?}");
    };
    view
}

async fn spec_stays_on(kind: &str, login: Option<&str>) {
    let (hub, wid) = start().await;
    allow_starts(&hub);
    account(&hub, kind, "work").await;
    let (spec, _) = asked_spec(&hub, &wid, kind, login).await;
    let resume = format!("/api/specs/{spec}/resume");
    let resumed = hub.ok(Method::POST, &resume, Some(json!({}))).await;
    let launch = launch_of(&hub, &resumed["session"]).await;
    on_login(&hub, kind, &launch, login);
    drafted(&hub, &spec, &launch).await;
    let approved = approve(&hub, &spec).await;
    assert!(approved.get("build_error").is_none(), "{approved}");
    let build = session_where(&hub, "build session", |s| s["name"] == "build-dark-mode").await;
    assert_eq!(build["account"].as_str(), login, "{build}");
    on_login(&hub, kind, &launch_of(&hub, &build).await, login);
    hub.stop().await;
}

async fn spec_says_its_account_is_gone(kind: &str) {
    let (hub, wid) = start().await;
    allow_starts(&hub);
    account(&hub, kind, "work").await;
    let (spec, author) = asked_spec(&hub, &wid, kind, Some("work")).await;
    let remove = format!("/api/accounts/{kind}/work");
    hub.ok(Method::DELETE, &remove, None).await;
    let resume = format!("/api/specs/{spec}/resume");
    let said = refused(&hub, &resume, json!({})).await;
    assert!(
        said.contains("no other login is used") && said.contains("\"work\""),
        "{said}"
    );
    let view = hub
        .ok(Method::GET, &format!("/api/specs/{spec}"), None)
        .await;
    assert_eq!(view["spec"]["session_id"], author.as_str(), "{view}");

    account(&hub, kind, "work").await;
    let resumed = hub.ok(Method::POST, &resume, Some(json!({}))).await;
    let launch = launch_of(&hub, &resumed["session"]).await;
    drafted(&hub, &spec, &launch).await;
    end(&hub, support::text(&resumed["session"], "id")).await;
    hub.ok(Method::DELETE, &remove, None).await;
    let approved = approve(&hub, &spec).await;
    let said = support::text(&approved, "build_error");
    assert!(
        said.contains("no other login is used") && said.contains("\"work\""),
        "{said}"
    );
    let listed = hub.ok(Method::GET, "/api/sessions", None).await;
    let unbuilt = listed["sessions"]
        .as_array()
        .is_some_and(|all| all.iter().all(|s| s["name"] != "build-dark-mode"));
    assert!(unbuilt, "{listed}");
    hub.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_spec_keeps_its_authors_account_when_resumed_and_when_built() {
    spec_stays_on("claude", Some("work")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_spec_keeps_its_authors_login_when_resumed_and_when_built() {
    spec_stays_on("codex", Some("work")).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_spec_on_the_default_login_stays_there() {
    spec_stays_on("claude", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_spec_on_the_default_login_stays_there() {
    spec_stays_on("codex", None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_spec_whose_account_was_removed_says_so_and_starts_nothing() {
    spec_says_its_account_is_gone("claude").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_spec_whose_login_was_removed_says_so_and_starts_nothing() {
    spec_says_its_account_is_gone("codex").await;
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
    hook(&launch, "SessionStart", json!({"source": "startup"})).await;
    hook(
        &launch,
        "UserPromptSubmit",
        json!({"prompt": "land the parser"}),
    )
    .await;
    let count = json!({"type": "token_count", "info": {
        "total_token_usage": {"input_tokens": 320_000, "output_tokens": 10},
        "last_token_usage": {"input_tokens": 320_000, "total_tokens": 320_010},
        "model_context_window": 475_000}});
    add_to_rollout(&hub, &count);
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
    let path = format!("/api/sessions/{}/queue", support::text(session, "id"));
    support::eventually_async("the delivery", support::WAIT, async || {
        let queue = hub.ok(Method::GET, &path, None).await;
        let mut items = queue["items"].as_array().into_iter().flatten();
        let item = items.find(|i| i["state"] == "delivered");
        item.map(|i| support::text(i, "text").to_owned())
            .ok_or_else(|| queue.clone())
    })
    .await
}

async fn status_is(hub: &TestHub, session: &Value, want: &str) -> Value {
    session_where(hub, want, |s| {
        s["id"] == session["id"] && s["agent"]["status"] == want
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_whose_stop_report_was_lost_ends_from_its_rollout() {
    let (hub, wid) = start().await;
    let (session, launch) = new_on(&hub, &wid, "default", "fix it").await;
    write_rollout(&hub, THREAD);
    hook(&launch, "SessionStart", json!({"source": "startup"})).await;
    hook(&launch, "UserPromptSubmit", json!({"prompt": "fix it"})).await;
    status_is(&hub, &session, "working").await;
    add_to_rollout(
        &hub,
        &json!({"type": "task_complete", "last_agent_message": "Fixed it."}),
    );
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
    add_to_rollout(
        &hub,
        &json!({"type": "turn_aborted", "reason": "interrupted"}),
    );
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
    support::report(&launch.env, "gemini", "SessionStart", of(json!({}))).await;
    support::report(
        &launch.env,
        "gemini",
        "PreInvocation",
        of(json!({"invocationNum": 0, "lastUserInput": "fix it"})),
    )
    .await;
    status_is(&hub, &session, "working").await;
    support::report(
        &launch.env,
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

#[tokio::test(flavor = "multi_thread")]
async fn models_are_listed_per_login_and_a_cli_that_cannot_list_says_so() {
    let (hub, _) = start().await;
    add(&hub, "work", true).await;
    support::write(
        &login_home(&hub, "work").join("models.json"),
        r#"{"models":[{"slug":"gpt-work","display_name":"GPT-Work","visibility":"list","priority":1,
            "supported_reasoning_levels":[{"effort":"low"},{"effort":"persistent"}]}]}"#,
    );
    let listed = hub
        .ok(Method::GET, "/api/models?kind=codex&account=work", None)
        .await;
    let work = &listed["agents"][0];
    assert_eq!(work["account"], "work");
    assert_eq!(
        work["models"],
        json!([{ "id": "gpt-work", "label": "GPT-Work", "efforts": ["low"] }])
    );
    assert!(work["fetched_at"].is_string() && work.get("error").is_none());

    std::fs::remove_file(hub.dir.path().join("gemini")).unwrap();
    let every = hub.ok(Method::GET, "/api/models", None).await;
    let every = every["agents"].as_array().unwrap();
    assert_eq!(every.len(), 3);
    for agent in every {
        assert_eq!(agent["models"], json!([]), "{agent}");
        let error = agent["error"].as_str().unwrap();
        assert_eq!(error.contains("not installed"), agent["kind"] == "gemini");
    }

    for refused in [
        "/api/models?kind=codex&account=nobody",
        "/api/models?kind=gemini&account=work",
        "/api/models?kind=shell",
        "/api/models?kind=nope",
        "/api/models?account=work",
    ] {
        let (status, _) = hub.call(Method::GET, refused, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    }
}
