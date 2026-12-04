//! Specs end to end over HTTP: a spec session started by `POST
//! /api/specs` (a scripted `claude` that records its argv and env and
//! waits) calls `spec_ask` / `spec_draft` over `/api/telemetry/mcp` as
//! itself; the operator answers, discusses, sends, approves, and resumes
//! through `/api/specs/...`; what reaches the session is read off its
//! screen or queue.

use crate::support;

use flywheel_hub::specs::SpecStore;
use flywheel_hub::{Hub, HubOptions, ServerOptions, serve};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, timeout};

struct TestHub {
    dir: tempfile::TempDir,
    addr: SocketAddr,
    hub: Arc<Hub>,
    token: String,
    http: reqwest::Client,
    repo: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
}

/// The spec session as it calls the hub's tools.
struct Agent {
    headers: Value,
    env: HashMap<String, String>,
}

fn fake_claude(dir: &Path) -> PathBuf {
    let path = dir.join("claude");
    support::write_script(
        &path,
        &format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{d}.args.tmp'\n\
             env > '{d}.env.tmp'\n\
             mv '{d}.env.tmp' '{d}.env' && mv '{d}.args.tmp' '{d}.args'\n\
             sleep 600\n",
            d = path.display()
        ),
    );
    path
}

fn question(id: &str, theme: &str) -> Value {
    json!({
        "id": id, "theme": theme, "text": format!("{theme}?"), "why": "the code cannot say",
        "stakes": "low",
        "options": [
            {"label": format!("{theme} yes"), "detail": "do it", "effect": "it shows"},
            {"label": format!("{theme} no"), "detail": "skip it"}
        ],
        "recommended": 0
    })
}

fn draft() -> Value {
    json!({
        "name": "Dark mode", "size": "S", "outcome": "the hub has a dark mode",
        "scope_in": ["theme"], "scope_out": ["mobile"],
        "criteria": [{"id": "C1", "text": "dark by default", "visibility": "held-out",
                      "check": {"kind": "command", "how": "cargo test dark"}}],
        "decisions": [{"text": "default dark", "source": "operator, q1"}],
        "milestones": [{"name": "M1", "what": "all of it"}]
    })
}

impl TestHub {
    async fn start() -> Self {
        flywheel_hub::install_crypto_provider();
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        std::fs::write(dir.path().join("state/claude-version"), "2.1.322").unwrap();
        let mut options = HubOptions::new(dir.path().join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.agents.claude = fake_claude(dir.path()).to_string_lossy().into_owned();
        options.report_command = Some(vec!["/opt/flywheel/bin/fw".into(), "hub".into()]);
        options.claude_config_dir = Some(dir.path().join("claude-config"));
        options.codex_home = Some(dir.path().join("codex-home"));
        let hub = support::open_hub(options);
        // Callers start specs at once unless a test sets another policy.
        let mut tunables = hub.tunables();
        tunables.agent_starts.policy = flywheel_hub::state::StartPolicy::Allowed;
        hub.set_tunables(tunables);
        let token = hub.token().expose().to_owned();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        hub.set_agent_url(format!("http://{addr}"));
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            Arc::clone(&hub),
            ServerOptions::default(),
            async {
                let _ = stopped.await;
            },
        ));
        let me = Self {
            dir,
            addr,
            hub,
            token,
            http: reqwest::Client::new(),
            repo,
            stop: Some(stop),
            server: Some(server),
        };
        me.post(
            "/api/workspaces",
            json!({ "name": "ws", "folders": [me.repo] }),
        )
        .await;
        me
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method, format!("http://{}{path}", self.addr))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call(reqwest::Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(reqwest::Method::POST, path, Some(body)).await;
        assert!(status.is_success(), "POST {path}: {status} {answer}");
        answer
    }

    /// Start a spec session for `request`: its id and the agent as it
    /// calls tools (once its CLI launched with `needle` in its argv).
    async fn spec_session(&self, request: &str) -> (String, Agent) {
        let _ = std::fs::remove_file(self.dir.path().join("claude.args"));
        let started = self
            .post(
                "/api/specs",
                json!({ "request": request, "folder": self.repo }),
            )
            .await;
        let id = started["session"].as_str().unwrap().to_owned();
        (id, self.launched().await)
    }

    async fn launched(&self) -> Agent {
        let args_file = self.dir.path().join("claude.args");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !args_file.exists() {
            assert!(Instant::now() < deadline, "claude never launched");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let args: Vec<String> = std::fs::read_to_string(&args_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        let env = std::fs::read_to_string(self.dir.path().join("claude.env"))
            .unwrap()
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let at = args.iter().position(|a| a == "--mcp-config").unwrap();
        let mcp: Value = serde_json::from_str(&args[at + 1]).unwrap();
        Agent {
            headers: mcp["mcpServers"]["flywheel"]["headers"].clone(),
            env,
        }
    }

    /// Call `tool` as `agent`: whether it failed, and its text.
    async fn tool(&self, agent: &Agent, tool: &str, arguments: Value) -> (bool, String) {
        let mut request = self
            .http
            .post(format!("http://{}/api/telemetry/mcp", self.addr));
        for (name, value) in agent.headers.as_object().unwrap() {
            let var = value
                .as_str()
                .unwrap()
                .trim_start_matches('$')
                .trim_start_matches('{')
                .trim_end_matches('}');
            request = request.header(
                name.as_str(),
                agent.env.get(var).cloned().unwrap_or_default(),
            );
        }
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": tool, "arguments": arguments}});
        let answer: Value = request
            .json(&message)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let result = &answer["result"];
        (
            result["isError"] == json!(true),
            result["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }

    /// Wait until session `id` was given text holding every `needle`.
    async fn told(&self, id: &str, needles: &[&str]) -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let (_, screen) = self
                .call(
                    reqwest::Method::GET,
                    &format!("/api/sessions/{id}/screen?source=recent&lines=400"),
                    None,
                )
                .await;
            let (_, queue) = self
                .call(
                    reqwest::Method::GET,
                    &format!("/api/sessions/{id}/queue"),
                    None,
                )
                .await;
            let flat = format!("{screen}{queue}")
                .replace("\\n", "")
                .replace('\n', "");
            if needles.iter().all(|n| flat.contains(n)) {
                return flat;
            }
            assert!(
                Instant::now() < deadline,
                "{id} was never told {needles:?}: {flat}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn shutdown(mut self) -> tempfile::TempDir {
        let _ = self.stop.take().unwrap().send(());
        timeout(Duration::from_secs(15), self.server.take().unwrap())
            .await
            .expect("server shut down in time")
            .unwrap()
            .unwrap();
        drop(self.hub);
        self.dir
    }
}

fn spec_id(said: &str) -> String {
    let first: Value = serde_json::from_str(said.lines().next().unwrap()).unwrap();
    first["spec"].as_str().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_reach_the_session_as_one_prompt_and_survive_the_hub() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("add a dark mode").await;
    let said = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(
        said.contains("add a dark mode") && said.contains("spec_ask"),
        "{said}"
    );

    let begun = Instant::now();
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "dark-mode", "request": "add a dark mode",
                   "questions": [question("q1", "default"), question("q2", "toggle"),
                                 question("q3", "scope")]}),
        )
        .await;
    assert!(!failed, "{said}");
    assert!(begun.elapsed() < Duration::from_secs(1));
    assert!(said.contains("End your turn now"), "{said}");
    let id = spec_id(&said);
    // The first spec_ask names the session by its spec.
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["session"]["name"], "spec-dark-mode", "{view}");
    assert_eq!(view["history"], Value::Null, "no size before a draft");

    let list = hub.get("/api/specs").await;
    assert_eq!(list[0]["id"], id.as_str());
    assert_eq!(list[0]["state"], "asking");
    assert_eq!(list[0]["open"], 3);
    assert_eq!(list[0]["session"], session.as_str());
    let holds = hub.get("/api/holds?kind=spec").await;
    let hold = &holds["groups"][0]["holds"][0];
    assert_eq!(hold["id"], format!("spec:{id}"));
    assert_eq!(hold["cause"], "dark-mode");
    assert_eq!(hold["question"], "3 spec questions open");

    hub.post(
        &format!("/api/specs/{id}/answer"),
        json!({"qid": "q1", "choice": 1}),
    )
    .await;
    hub.post(
        &format!("/api/specs/{id}/answer"),
        json!({"qid": "q2", "own": "a key"}),
    )
    .await;
    let (status, refused) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/answer"),
            Some(json!({"qid": "q9", "choice": 0})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{refused}");
    let sent = hub
        .post(&format!("/api/specs/{id}/submit"), json!({}))
        .await;
    assert_eq!(sent["spec"]["state"], "writing");
    assert!(sent["delivery"]["delivered"].is_string(), "{sent}");
    hub.told(
        &session,
        &[
            "Spec answers for dark-mode, round 1:",
            "- default: default no (you)",
            "- toggle: a key (your own words)",
            "- scope: scope yes (recommended)",
        ],
    )
    .await;
    assert_eq!(hub.get("/api/holds?kind=spec").await["count"], 0);

    let dir = hub.shutdown().await;
    let kept = SpecStore::new(&dir.path().join("state")).get(&id).unwrap();
    assert_eq!(kept.batches.len(), 1);
    assert!(kept.batches[0].submitted_at.is_some());
    let answers: Vec<_> = kept
        .questions
        .iter()
        .map(|q| q.answer.as_ref().unwrap().source.as_str())
        .collect();
    assert_eq!(answers, ["you", "you", "recommended"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_discussion_reaches_the_session_as_discussion_and_the_question_stays_open() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("add a dark mode").await;
    let (_, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "dark-mode", "request": "add a dark mode",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    let id = spec_id(&said);
    let view = hub
        .post(
            &format!("/api/specs/{id}/discuss"),
            json!({"qid": "q1", "text": "what does the OS say?"}),
        )
        .await;
    assert_eq!(view["questions"][0]["answer"], Value::Null);
    assert_eq!(view["questions"][0]["messages"][0]["who"], "you");
    assert_eq!(view["spec"]["state"], "asking");
    hub.told(
        &session,
        &["Discussion on spec question q1 (default): what does the OS say?"],
    )
    .await;

    let mut reply = question("q1", "default");
    reply["reply"] = json!("follow the OS");
    let (failed, said) = hub
        .tool(&agent, "spec_ask", json!({"questions": [reply]}))
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{id}")).await;
    let messages = &view["questions"][0]["messages"];
    assert_eq!(messages[1]["who"], "agent");
    assert_eq!(messages[1]["text"], "follow the OS");
    assert_eq!(view["batches"][0]["submitted_at"], Value::Null);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_spec_session_resumes_with_every_answer_and_approval_locks_the_spec() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("add a dark mode").await;
    let (_, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "dark-mode", "request": "add a dark mode",
                   "questions": [question("q1", "default"), question("q2", "toggle"),
                                 question("q3", "scope")]}),
        )
        .await;
    let id = spec_id(&said);
    hub.post(
        &format!("/api/specs/{id}/answer"),
        json!({"qid": "q1", "choice": 1}),
    )
    .await;
    hub.post(
        &format!("/api/specs/{id}/answer"),
        json!({"qid": "q2", "own": "a key"}),
    )
    .await;
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/resume"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);

    hub.post(&format!("/api/sessions/{session}/kill"), json!({}))
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while hub.get(&format!("/api/specs/{id}")).await["session"]["live"] != json!(false) {
        assert!(Instant::now() < deadline, "the session never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let resumed = hub
        .post(&format!("/api/specs/{id}/resume"), json!({}))
        .await;
    let new_session = resumed["session"]["id"].as_str().unwrap().to_owned();
    assert_ne!(new_session, session);
    assert_eq!(resumed["spec"]["session_id"], new_session.as_str());
    let agent = hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    for needle in [
        "add a dark mode",
        "answer: default no (you)",
        "answer: a key (your own words)",
    ] {
        assert!(argv.contains(needle), "{needle:?} not in {argv}");
    }

    // The new session sends the draft; approval exports it and locks it.
    hub.post(&format!("/api/specs/{id}/submit"), json!({}))
        .await;
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": draft()}))
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["spec"]["state"], "ready");
    assert_eq!(view["draft"]["version"], 1);
    assert_eq!(view["draft"]["body"]["outcome"], "the hub has a dark mode");
    assert_eq!(
        view["history"],
        json!({"size": "S", "landed": 0, "median": null})
    );
    // This hub runs without flywheel: approving over HTTP is refused.
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/approve"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let out = hub.dir.path().join("specs");
    let approved = hub
        .hub
        .spec_approve(&id, &|_folder, slug, markdown| {
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            let path = out.join(format!("00001-FEATURE-{slug}.md"));
            std::fs::write(&path, markdown).map_err(|e| e.to_string())?;
            Ok(path)
        })
        .unwrap();
    assert_eq!(approved["spec"]["state"], "approved");
    let path = PathBuf::from(approved["spec"]["export_path"].as_str().unwrap());
    let written = std::fs::read(&path).unwrap();
    use sha2::Digest;
    let sha: String = sha2::Sha256::digest(&written)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(approved["spec"]["export_sha"], sha.as_str());
    assert!(String::from_utf8(written).unwrap().contains("| C1 |"));
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": draft()}))
        .await;
    assert!(failed && said.contains("approved"), "{said}");
    hub.shutdown().await;
}

/// A draft with `criteria` C1-C3 and the given extra keys.
fn shaped(extra: Value) -> Value {
    let mut d = json!({
        "name": "Shaped", "size": "M", "outcome": "it works",
        "criteria": [
            {"id": "C1", "text": "a", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test a"}},
            {"id": "C2", "text": "b", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test b"}},
            {"id": "C3", "text": "c", "visibility": "held-out",
             "check": {"kind": "command", "how": "cargo test c"}}
        ]
    });
    for (k, v) in extra.as_object().unwrap() {
        d[k] = v.clone();
    }
    d
}

fn spec_err(draft: &Value) -> String {
    flywheel_hub::specs::parse_draft(draft).unwrap_err()
}

#[test]
fn draft_parts_one_valid_two_invalid() {
    use flywheel_hub::specs::parse_draft;
    let valid = shaped(json!({"milestones": [
        {"name": "M1", "what": "server and view", "parts": [
            {"name": "server", "what": "the routes", "criteria": ["C1", "C3"],
             "interfaces": {"provides": ["GET /api/x"], "uses": []}},
            {"name": "view", "what": "the page", "criteria": ["C2"],
             "interfaces": {"provides": [], "uses": ["GET /api/x"]}}
        ]},
        {"name": "M2", "what": "alone", "parts": [
            {"name": "solo", "what": "one part needs no interfaces", "criteria": ["C1"]}
        ]}
    ]}));
    let draft = parse_draft(&valid).unwrap();
    assert_eq!(draft.milestones[0].parts.len(), 2);
    let md = render(&draft);
    assert!(md.contains("### Parts of M1"), "{md}");
    assert!(
        md.contains("| server | the routes | C1, C3 | GET /api/x |  |"),
        "{md}"
    );

    // A milestone with 2+ parts where one part lacks interfaces.
    let mut bare = valid.clone();
    bare["milestones"][0]["parts"][1]["interfaces"] = json!({"provides": [], "uses": []});
    let err = spec_err(&bare);
    assert!(
        err.contains("milestone M1 part view") && err.contains("interfaces"),
        "{err}"
    );
    let mut none = valid.clone();
    none["milestones"][0]["parts"][0]
        .as_object_mut()
        .unwrap()
        .remove("interfaces");
    let err = spec_err(&none);
    assert!(err.contains("milestone M1 part server"), "{err}");

    // A part naming an unknown criterion.
    let mut unknown = valid;
    unknown["milestones"][1]["parts"][0]["criteria"] = json!(["C9"]);
    let err = spec_err(&unknown);
    assert!(
        err.contains("milestone M2 part solo") && err.contains("C9"),
        "{err}"
    );
}

#[test]
fn draft_mockup_needs_interactions_mapped_to_criteria() {
    use flywheel_hub::specs::parse_draft;
    let valid = shaped(json!({
        "mockup": "/tmp/mockup/index.html",
        "interactions": [
            {"what": "click watch", "criterion": "C2"},
            {"what": "drag a row", "criterion": "out"}
        ]
    }));
    let draft = parse_draft(&valid).unwrap();
    let md = render(&draft);
    assert!(
        md.contains("## Mockup") && md.contains("| click watch | C2 |"),
        "{md}"
    );

    let mut missing = valid.clone();
    missing.as_object_mut().unwrap().remove("interactions");
    let err = spec_err(&missing);
    assert!(err.contains("interactions"), "{err}");
    let mut empty = valid.clone();
    empty["interactions"] = json!([]);
    assert!(spec_err(&empty).contains("interactions"));

    let mut unknown = valid;
    unknown["interactions"][0]["criterion"] = json!("C7");
    let err = spec_err(&unknown);
    assert!(err.contains("click watch") && err.contains("C7"), "{err}");
}

#[test]
fn draft_limits_on_an_l_spec() {
    use flywheel_hub::specs::parse_draft;
    let large = shaped(json!({"size": "L"}));
    let err = spec_err(&large);
    assert!(
        err.contains("limits") && err.contains("No limits:"),
        "{err}"
    );

    let mut marked = large.clone();
    marked["criteria"][1]["limits"] = json!(true);
    let draft = parse_draft(&marked).unwrap();
    assert!(draft.criteria[1].limits);
    assert!(render(&draft).contains("| b (limits) |"));

    let mut excused = large.clone();
    excused["decisions"] = json!([
        {"text": "No limits: one writer, one reader, tiny rows", "source": "you"}
    ]);
    parse_draft(&excused).unwrap();
    let mut elsewhere = large;
    elsewhere["decisions"] = json!([{"text": "we have no limits: none", "source": "you"}]);
    assert!(spec_err(&elsewhere).contains("limits"));
    // S and M drafts need neither.
    parse_draft(&shaped(json!({"size": "S"}))).unwrap();
}

#[test]
fn estimate_is_structured_and_history_medians_three_landed() {
    use flywheel_hub::specs::{Estimate, parse_ask, parse_draft};
    // New drafts give an object; a string is refused naming the field.
    let err = spec_err(&shaped(json!({"estimate": "about a day"})));
    assert!(err.contains("draft.estimate"), "{err}");
    let err = spec_err(&shaped(json!({"estimate": {"sessions": 2}})));
    assert!(err.contains("draft.estimate"), "{err}");
    let draft = parse_draft(&shaped(
        json!({"estimate": {"sessions": 3, "hours": 1.5, "cost_usd": 12}}),
    ))
    .unwrap();
    assert!(
        render(&draft).contains("Estimate: about 3 sessions, 1.5 h, $12"),
        "{}",
        render(&draft)
    );

    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    // A draft stored with a string estimate (before the shape) still loads.
    let ask = |name: &str| {
        parse_ask(&json!({"name": name, "request": "r", "questions": [question("q1", "t")]}))
            .unwrap()
    };
    store
        .ask("old-session", Path::new("/repo"), &ask("old"), 1)
        .unwrap();
    let mut old = draft.clone();
    old.estimate = Some(Estimate::Text("about a day".into()));
    let (spec, _) = store.draft("old-session", &old, 2).unwrap();
    let kept = store.get(&spec.id).unwrap().draft.unwrap();
    assert_eq!(
        kept.body.estimate,
        Some(Estimate::Text("about a day".into()))
    );
    assert!(
        flywheel_hub::specs::render_markdown(&spec, &kept, 3).contains("Estimate: about a day")
    );

    // 0 landed specs of a size: no median.
    let h = store.history("M").unwrap();
    assert_eq!((h.landed, h.median.clone()), (0, None));
    let refused = store.landed(&spec.id, 4, 1, 1, 1.0).unwrap_err();
    assert!(refused.to_string().contains("not approved"), "{refused}");

    // Three landed M specs (one S that must not count): the median.
    let actuals = [(2, 90, 10.0), (4, 30, 30.0), (3, 60, 20.0), (9, 900, 99.0)];
    for (i, (sessions, minutes, cost)) in actuals.into_iter().enumerate() {
        let session = format!("s{i}");
        store
            .ask(&session, Path::new("/repo"), &ask(&format!("spec-{i}")), 10)
            .unwrap();
        let mut d = draft.clone();
        if i == 3 {
            d.size = "S".into();
        }
        let (spec, version) = store.draft(&session, &d, 11).unwrap();
        store
            .approved(&spec.id, version, Path::new("/x.md"), "sha", 12)
            .unwrap();
        store.landed(&spec.id, 13, sessions, minutes, cost).unwrap();
        if i == 1 {
            let two = store.history("M").unwrap();
            assert_eq!((two.landed, two.median), (2, None), "under 3: a guess");
        }
    }
    let h = serde_json::to_value(store.history("M").unwrap()).unwrap();
    assert_eq!(
        h,
        json!({"size": "M", "landed": 3,
               "median": {"sessions": 3.0, "minutes": 60.0, "cost_usd": 20.0}})
    );
    assert_eq!(store.history("S").unwrap().landed, 1);
    assert_eq!(store.history("L").unwrap().landed, 0);
}

fn render(draft: &flywheel_hub::specs::Draft) -> String {
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    store
        .ask(
            "render",
            Path::new("/repo"),
            &flywheel_hub::specs::parse_ask(
                &json!({"name": "r", "request": "r", "questions": [question("q1", "t")]}),
            )
            .unwrap(),
            1,
        )
        .unwrap();
    let (spec, _) = store.draft("render", draft, 2).unwrap();
    let stored = store.get(&spec.id).unwrap().draft.unwrap();
    flywheel_hub::specs::render_markdown(&spec, &stored, 3)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_with_its_own_name_keeps_it_on_spec_ask() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("pin a row").await;
    let (status, body) = hub
        .call(
            reqwest::Method::PATCH,
            &format!("/api/sessions/{session}"),
            Some(json!({"name": "my-lead"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "pin-row", "request": "pin a row",
                   "questions": [question("q1", "where")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["session"]["name"], "my-lead", "{view}");
}

/// Session `agent` starts a spec for `request` with `spec_start`: the new
/// session's id and agent, once its CLI launched.
async fn start_as(hub: &TestHub, agent: &Agent, arguments: Value) -> (String, Agent) {
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub.tool(agent, "spec_start", arguments).await;
    assert!(!failed, "{said}");
    let first: Value = serde_json::from_str(said.lines().next().unwrap()).unwrap();
    (
        first["session"].as_str().unwrap().to_owned(),
        hub.launched().await,
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_tool_starts_a_spec_session_in_the_callers_folder() {
    let hub = TestHub::start().await;
    let (_, caller) = hub.spec_session("the first request").await;
    let (session, agent) = start_as(
        &hub,
        &caller,
        json!({"request": "a request from a session"}),
    )
    .await;
    let said = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(
        said.contains("a request from a session") && said.contains("spec_ask"),
        "{said}"
    );
    assert_eq!(
        agent.env.get("PWD").map(PathBuf::from),
        Some(hub.repo.clone()),
        "the caller's folder"
    );

    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "from-a-session", "request": "a request from a session",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let list = hub.get("/api/specs").await;
    assert_eq!(list[0]["session"], session.as_str(), "{list}");
    assert_eq!(list[0]["name"], "from-a-session");

    // The request is checked as POST /api/specs checks it.
    let (failed, said) = hub
        .tool(&caller, "spec_start", json!({"request": "  "}))
        .await;
    assert!(failed && said.contains("request is empty"), "{said}");
    let (failed, said) = hub
        .tool(
            &caller,
            "spec_start",
            json!({"request": "x", "folder": "/nowhere/at/all"}),
        )
        .await;
    assert!(failed && said.contains("no workspace"), "{said}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_posted_by_is_you_or_the_session_by_its_name_at_post_time() {
    let hub = TestHub::start().await;
    // From the Specs view (the hub token): you.
    let (_, viewer) = hub.spec_session("from the view").await;
    let (failed, said) = hub
        .tool(
            &viewer,
            "spec_ask",
            json!({"name": "from-view", "request": "from the view",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["spec"]["posted_by"], "you", "{view}");
    assert_eq!(view["spec"]["posted_by_session"], Value::Null);

    // From the session `viewer` (named spec-from-view): that session.
    let (_, posted) = start_as(&hub, &viewer, json!({"request": "from a session"})).await;
    let (failed, said) = hub
        .tool(
            &posted,
            "spec_ask",
            json!({"name": "from-session", "request": "from a session",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let id = spec_id(&said);
    let view = hub.get(&format!("/api/specs/{id}")).await;
    let poster = view["spec"]["posted_by_session"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(view["spec"]["posted_by"], "session", "{view}");
    assert_eq!(view["spec"]["posted_by_name"], "spec-from-view");

    // Renamed, then removed: the spec keeps the name it had.
    let (status, body) = hub
        .call(
            reqwest::Method::PATCH,
            &format!("/api/sessions/{poster}"),
            Some(json!({"name": "renamed"})),
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{poster}"),
            None,
        )
        .await;
    assert!(status.is_success(), "{status} {body}");
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["spec"]["posted_by_session"], poster.as_str());
    assert_eq!(view["spec"]["posted_by_name"], "spec-from-view", "{view}");
    hub.shutdown().await;
}

fn set_policy(hub: &TestHub, policy: flywheel_hub::state::StartPolicy) {
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.policy = policy;
    hub.hub.set_tunables(tunables);
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_obeys_policy_off() {
    let hub = TestHub::start().await;
    let (_, caller) = hub.spec_session("the first request").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Off);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub
        .tool(&caller, "spec_start", json!({"request": "refused"}))
        .await;
    assert!(
        failed && said.contains("starting sessions is off"),
        "{said}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_obeys_the_agent_starts_limits() {
    let hub = TestHub::start().await;
    let (_, caller) = hub.spec_session("the first request").await;
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.max_total = 0;
    hub.hub.set_tunables(tunables);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub
        .tool(&caller, "spec_start", json!({"request": "over the limit"}))
        .await;
    assert!(failed && said.contains("agent_starts.max_total"), "{said}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_obeys_policy_allowed_and_records_the_poster() {
    let hub = TestHub::start().await;
    let (caller_id, caller) = hub.spec_session("the first request").await;
    let (_, agent) = start_as(&hub, &caller, json!({"request": "allowed"})).await;
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "allowed-spec", "request": "allowed",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["spec"]["posted_by"], "session", "{view}");
    assert_eq!(view["spec"]["posted_by_session"], caller_id.as_str());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_obeys_policy_ask_until_the_operator_approves() {
    let hub = TestHub::start().await;
    let (caller_id, caller) = hub.spec_session("the first request").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub
        .tool(&caller, "spec_start", json!({"request": "asked"}))
        .await;
    assert!(
        !failed && said.contains("Waiting for the operator"),
        "{said}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "not started yet"
    );

    let record = hub.get(&format!("/api/sessions/{caller_id}")).await;
    let pending = record["start_requests"][0]["id"]
        .as_str()
        .expect("a pending start");
    let view = hub
        .hub
        .approve_start(&caller_id, pending, None, None)
        .unwrap();
    let agent = hub.launched().await;
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "asked-spec", "request": "asked",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let spec = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(
        spec["spec"]["session_id"],
        view.record.id.as_str(),
        "{spec}"
    );
    assert_eq!(spec["spec"]["posted_by_session"], caller_id.as_str());
    hub.shutdown().await;
}

/// A tool-started spec session is named `spec 2` while its caller is still
/// named `spec`; its first spec_ask names it by its spec all the same.
#[tokio::test(flavor = "multi_thread")]
async fn spec_start_renames_a_session_started_as_spec_2() {
    let hub = TestHub::start().await;
    let (caller_id, caller) = hub.spec_session("the first request").await;
    let (session, agent) = start_as(&hub, &caller, json!({"request": "the second"})).await;
    let record = hub.get(&format!("/api/sessions/{caller_id}")).await;
    assert_eq!(record["name"], "spec", "{record}");
    let record = hub.get(&format!("/api/sessions/{session}")).await;
    assert_eq!(record["name"], "spec 2", "{record}");

    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "the-second", "request": "the second",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["session"]["name"], "spec-the-second", "{view}");
    let record = hub.get(&format!("/api/sessions/{session}")).await;
    assert_eq!(record["name"], "spec-the-second", "{record}");
    hub.shutdown().await;
}

/// spec_start is refused, and nothing launches, when the caller's
/// account has all but used a rate-limit window.
#[tokio::test(flavor = "multi_thread")]
async fn spec_start_quota_refuses_an_account_that_is_all_but_used() {
    use flywheel_hub::report;
    let hub = TestHub::start().await;
    let (_, caller) = hub.spec_session("the first request").await;
    // The caller's status line, as Claude Code reports it.
    let resets = chrono::Utc::now().timestamp() + 3 * 86_400;
    report::send(
        Path::new(&caller.env[report::SOCKET_ENV]),
        &report::Report {
            session: caller.env[report::SESSION_ENV].clone(),
            secret: caller.env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: "statusline".into(),
            detail: None,
            payload: Some(json!({"rate_limits": {
                "seven_day": {"used_percentage": 97.0, "resets_at": resets}}})),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while hub
        .hub
        .account_quota(flywheel_hub::agent::SessionKind::Claude, None)
        .is_empty()
    {
        assert!(Instant::now() < deadline, "the reading never landed");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub
        .tool(&caller, "spec_start", json!({"request": "over quota"}))
        .await;
    assert!(
        failed
            && said.contains("the default login's seven_day window is 97% used")
            && said.contains("a new session would stop on it"),
        "{said}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    hub.shutdown().await;
}

/// The agent-starts policy is for sessions starting sessions: the
/// operator's own start from the Specs view goes ahead with it off.
#[tokio::test(flavor = "multi_thread")]
async fn specs_view_start_ignores_policy_off() {
    let hub = TestHub::start().await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Off);
    let (session, agent) = hub.spec_session("from the view, policy off").await;
    let said = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(said.contains("from the view, policy off"), "{said}");
    let record = hub.get(&format!("/api/sessions/{session}")).await;
    assert_eq!(record["name"], "spec", "{record}");
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "view-off", "request": "from the view, policy off",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["spec"]["session_id"], session.as_str(), "{view}");
    assert_eq!(view["spec"]["posted_by"], "you", "{view}");
    hub.shutdown().await;
}
