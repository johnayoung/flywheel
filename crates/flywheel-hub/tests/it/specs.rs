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
        Self::start_with(|_, _| {}).await
    }

    /// [`TestHub::start`] with `configure` given the options and the test
    /// dir (its `repo` folder made) before the hub opens.
    async fn start_with(configure: impl FnOnce(&mut HubOptions, &Path)) -> Self {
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
        configure(&mut options, dir.path());
        let hub = support::open_hub(options);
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

// The build seams (spec 00097 M2): the checks writer, base proofs,
// builders under bwrap.

const PROJECT_ID: &str = "3f1c2a9e-5b7d-4e21-9c0a-6d8e7f1b2c3d";
/// A string only check source holds: it must never reach a builder.
const CHECK_MARK: &str = "CHECK-SOURCE-MARK-7731";

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A hub whose folder is a git repo with one commit and a flywheel
/// project id, its flywheel home in the test dir, proofs cut at 3 s,
/// and `claude` recording, beside its argv and env, what it can list and
/// read of every path in `probe-paths` (one per line), after running the
/// shell script `act` (when there) with its output in `claude.act`.
async fn build_hub(sandbox_path: Option<&str>) -> TestHub {
    let sandbox_path = sandbox_path.map(std::ffi::OsString::from);
    TestHub::start_with(move |options, dir| {
        let repo = dir.join("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "base"]);
        git(&repo, &["config", "flywheel.projectid", PROJECT_ID]);
        options.flywheel_home = Some(dir.join("home"));
        options.spec_proof_timeout = Duration::from_secs(3);
        if let Some(path) = sandbox_path {
            options.sandbox_path = Some(path);
        }
        let claude = dir.join("claude");
        support::write_script(
            &claude,
            &format!(
                "#!/bin/sh\n\
                 for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{d}.args.tmp'\n\
                 env > '{d}.env.tmp'\n\
                 if [ -f '{a}' ]; then sh '{a}' > '{d}.act' 2>&1; fi\n\
                 : > '{d}.probe.tmp'\n\
                 if [ -f '{p}' ]; then\n\
                   while read -r path; do\n\
                     echo \"== $path\" >> '{d}.probe.tmp'\n\
                     ls -A \"$path\" >> '{d}.probe.tmp' 2>&1\n\
                     find \"$path\" -type f -exec cat {{}} + >> '{d}.probe.tmp' 2>&1\n\
                   done < '{p}'\n\
                 fi\n\
                 mv '{d}.probe.tmp' '{d}.probe'\n\
                 mv '{d}.env.tmp' '{d}.env' && mv '{d}.args.tmp' '{d}.args'\n\
                 sleep 600\n",
                d = claude.display(),
                p = dir.join("probe-paths").display(),
                a = dir.join("act").display(),
            ),
        );
        options.agents.claude = claude.to_string_lossy().into_owned();
    })
    .await
}

fn build_draft() -> Value {
    json!({
        "name": "Dark mode", "size": "S", "outcome": "the hub has a dark mode",
        "scope_in": ["theme"], "scope_out": ["mobile"],
        "criteria": [
            {"id": "C1", "text": "the page is dark by default", "visibility": "held-out",
             "milestone": "M1", "check": {"kind": "command", "how": "a hidden check"}},
            {"id": "C2", "text": "a toggle switches it", "visibility": "visible",
             "milestone": "M1", "check": {"kind": "command", "how": "cargo test toggle"}}
        ],
        "decisions": [{"text": "default dark", "source": "operator, q1"}],
        "milestones": [{"name": "M1", "what": "all of it"}]
    })
}

impl TestHub {
    fn project(&self) -> PathBuf {
        self.dir.path().join("home/projects").join(PROJECT_ID)
    }

    /// A spec `dark-mode` taken through an interview to approval: its id
    /// and the spec session as it calls tools.
    async fn approved_spec(&self) -> (String, Agent) {
        let (_, agent) = self.spec_session("add a dark mode").await;
        let (_, said) = self
            .tool(
                &agent,
                "spec_ask",
                json!({"name": "dark-mode", "request": "add a dark mode",
                       "questions": [question("q1", "default")]}),
            )
            .await;
        let id = spec_id(&said);
        self.post(
            &format!("/api/specs/{id}/answer"),
            json!({"qid": "q1", "choice": 0}),
        )
        .await;
        self.post(&format!("/api/specs/{id}/submit"), json!({}))
            .await;
        let (failed, said) = self
            .tool(&agent, "spec_draft", json!({"draft": build_draft()}))
            .await;
        assert!(!failed, "{said}");
        let out = self.dir.path().join("specs-out");
        self.hub
            .spec_approve(&id, &|_folder, slug, markdown| {
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                let path = out.join(format!("00001-FEATURE-{slug}.md"));
                std::fs::write(&path, markdown).map_err(|e| e.to_string())?;
                Ok(path)
            })
            .unwrap();
        (id, agent)
    }

    /// Start `id`'s checks writer for M1: its session and its agent.
    async fn writer(&self, id: &str) -> (String, Agent) {
        let _ = std::fs::remove_file(self.dir.path().join("claude.args"));
        let (status, body) = self
            .call(
                reqwest::Method::POST,
                &format!("/api/specs/{id}/writer"),
                Some(json!({"milestone": "M1"})),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let session = body["session"].as_str().unwrap().to_owned();
        (session, self.launched().await)
    }
}

fn check(name: &str, source: &str) -> Value {
    json!({"milestone": "M1", "criterion": "C1", "name": name, "source": source,
           "bindings": [], "fixtures": []})
}

#[tokio::test(flavor = "multi_thread")]
async fn build_no_bwrap_starts_no_builder_and_holds_the_spec() {
    let hub = build_hub(Some("")).await;
    let (id, _) = hub.approved_spec().await;
    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/builders"),
            Some(json!({"milestone": "M1", "part": "ui", "prompt": "Build the dark mode."})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body["error"].as_str().unwrap().contains("bwrap"), "{body}");
    let sessions = hub.get("/api/sessions").await;
    let names: Vec<&str> = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["spec-dark-mode"], "no builder session: {sessions}");
    assert!(
        !hub.repo
            .parent()
            .unwrap()
            .join("repo.worktrees/spec-dark-mode-m1-ui")
            .exists(),
        "no worktree was cut"
    );
    let holds = hub.get("/api/holds?kind=spec").await;
    let all: Vec<&Value> = holds["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["holds"].as_array().unwrap())
        .collect();
    assert_eq!(all.len(), 1, "{holds}");
    assert_eq!(all[0]["id"], format!("spec:{id}"));
    assert!(
        all[0]["question"]
            .as_str()
            .unwrap()
            .contains("checks can't be hidden on this host"),
        "{holds}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_are_proven_on_the_base_and_only_exit_1_registers() {
    let hub = build_hub(None).await;
    let (id, spec_agent) = hub.approved_spec().await;
    // Only the writer submits checks.
    let (failed, said) = hub
        .tool(
            &spec_agent,
            "spec_check",
            check("a.sh", "#!/bin/sh\nexit 1\n"),
        )
        .await;
    assert!(failed && said.contains("checks writer"), "{said}");

    let (writer, agent) = hub.writer(&id).await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(
        argv.contains("spec_check") && argv.contains("the page is dark by default"),
        "{argv}"
    );
    // Shape and spec refusals come back at once.
    let (failed, said) = hub
        .tool(&agent, "spec_check", check("a.sh", "exit 1\n"))
        .await;
    assert!(failed && said.contains("#!"), "{said}");
    let mut visible = check("a.sh", "#!/bin/sh\nexit 1\n");
    visible["criterion"] = json!("C2");
    let (failed, said) = hub.tool(&agent, "spec_check", visible).await;
    assert!(failed && said.contains("not held-out"), "{said}");

    let registry = hub.project().join("held-out/spec-dark-mode-m1.json");
    let dir = hub.project().join("verification/spec-dark-mode-m1");
    for (name, source, end) in [
        ("vacuous.sh", "#!/bin/sh\necho all fine\nexit 0\n", "exit 0"),
        (
            "crash.sh",
            "#!/bin/sh\necho boom-output >&2\nexit 2\n",
            "exit 2",
        ),
        (
            "hang.sh",
            "#!/bin/sh\nsleep 600\n",
            "it ran past the 3-second timeout",
        ),
    ] {
        let begun = Instant::now();
        let (failed, said) = hub.tool(&agent, "spec_check", check(name, source)).await;
        assert!(!failed, "{said}");
        assert!(begun.elapsed() < Duration::from_secs(5), "returns at once");
        let told = hub
            .told(&writer, &[&format!("check {name} (C1) is refused: {end}")])
            .await;
        if name == "crash.sh" {
            assert!(told.contains("boom-output"), "the output is shown: {told}");
        }
        assert!(!dir.join(name).exists(), "{name} was removed");
        assert!(!registry.exists(), "{name} registered nothing");
    }

    let real = format!("#!/bin/sh\n# {CHECK_MARK}\ntest -f dark.css || exit 1\n");
    let (failed, said) = hub
        .tool(&agent, "spec_check", check("real.sh", &real))
        .await;
    assert!(!failed, "{said}");
    hub.told(&writer, &["check real.sh (C1) is accepted"]).await;
    let path = dir.join("real.sh");
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let body: Value = serde_json::from_slice(&std::fs::read(&registry).unwrap()).unwrap();
    let graders = body["graders"].as_array().unwrap();
    assert_eq!(graders.len(), 1, "{body}");
    assert_eq!(graders[0]["type"], "command");
    assert_eq!(
        graders[0]["run"],
        path.canonicalize().unwrap().to_str().unwrap()
    );
    assert_eq!(graders[0]["name"], "held-out-oracle:real.sh");
    let accepted = hub.hub.spec_checks(&id, "M1").unwrap();
    assert_eq!(accepted.len(), 1);
    // The throwaway worktrees are gone.
    let listed = std::process::Command::new("git")
        .arg("-C")
        .arg(&hub.repo)
        .args(["worktree", "list"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&listed.stdout).lines().count(), 1);
    hub.shutdown().await;
}

/// Whether bwrap masks a dir here (a build host's precondition).
fn bwrap_works() -> bool {
    std::process::Command::new("bwrap")
        .args(["--dev-bind", "/", "/", "true"])
        .status()
        .is_ok_and(|s| s.success())
}

#[tokio::test(flavor = "multi_thread")]
async fn build_builder_gets_details_never_check_text_and_runs_masked() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    let (writer, agent) = hub.writer(&id).await;
    let real =
        format!("#!/bin/sh\n# {CHECK_MARK}\ngrep -q data-dark-toggle index.html || exit 1\n");
    let mut submitted = check("real.sh", &real);
    submitted["bindings"] = json!(["data-dark-toggle", "dark by default"]);
    submitted["fixtures"] = json!(["create tests/fixtures/dark.json"]);
    let (failed, said) = hub.tool(&agent, "spec_check", submitted).await;
    assert!(!failed, "{said}");
    hub.told(&writer, &["check real.sh (C1) is accepted"]).await;

    let state = hub.dir.path().join("state").canonicalize().unwrap();
    let probes = [
        hub.project().join("held-out"),
        hub.project().join("verification"),
        state.clone(),
        hub.repo.clone(),
        hub.dir
            .path()
            .join("claude-config/projects")
            .join(hub.repo.to_string_lossy().replace(['/', '.'], "-")),
    ];
    // Around a mask through another process's root: closed by a fresh /proc.
    let around = PathBuf::from(format!(
        "/proc/{}/root{}",
        std::process::id(),
        hub.project()
            .join("verification/spec-dark-mode-m1")
            .display()
    ));
    let listed: String = probes
        .iter()
        .chain([&around])
        .map(|p| format!("{}\n", p.display()))
        .collect();
    std::fs::write(hub.dir.path().join("probe-paths"), listed).unwrap();
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let started = hub
        .post(
            &format!("/api/specs/{id}/builders"),
            json!({"milestone": "M1", "part": "UI", "prompt": "Build the dark mode."}),
        )
        .await;
    assert_eq!(started["branch"], "spec-dark-mode-m1-ui", "{started}");
    let folder = PathBuf::from(started["folder"].as_str().unwrap());
    assert!(folder.join("README.md").is_file(), "{started}");
    let builder = hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(argv.contains("Build the dark mode."), "{argv}");
    let details = argv
        .find("Details the hidden checks rely on:")
        .unwrap_or_else(|| panic!("no details: {argv}"));
    let fixture = argv
        .find("- First step: create tests/fixtures/dark.json")
        .unwrap();
    let binding = argv.find("- data-dark-toggle").unwrap();
    assert!(details < fixture && fixture < binding, "{argv}");
    // Stated in the spec: not a detail.
    assert!(!argv.contains("- dark by default"), "{argv}");
    assert!(!argv.contains(CHECK_MARK), "no check text in its prompt");

    let probe =
        String::from_utf8_lossy(&std::fs::read(hub.dir.path().join("claude.probe")).unwrap())
            .into_owned();
    assert!(!probe.contains(CHECK_MARK), "the check is masked: {probe}");
    // What it lists of each masked path: nothing, but what it needs bound
    // back in (its artifacts dir and report socket; the repo's git dir).
    let listing = |path: &Path| -> Vec<String> {
        let header = format!("== {}", path.display());
        let at = probe
            .find(&header)
            .unwrap_or_else(|| panic!("{header}: {probe}"));
        let rest = &probe[at + header.len()..];
        let rest = &rest[..rest.find("\n== ").unwrap_or(rest.len())];
        let mut names: Vec<String> = rest
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        names.sort();
        names
    };
    for path in &probes {
        assert!(
            !listing(path).iter().any(|l| l.contains("No such file")),
            "every masked path is there, empty: {probe}"
        );
    }
    assert!(listing(&probes[0]).is_empty(), "held-out: {probe}");
    assert!(listing(&probes[1]).is_empty(), "verification: {probe}");
    assert!(
        listing(&probes[4]).is_empty(),
        "writer transcripts: {probe}"
    );
    let state_names = listing(&probes[2]);
    assert!(
        state_names
            .iter()
            .all(|n| n == "artifacts" || n == "report.sock" || n.contains("No such device")),
        "state dir: {state_names:?}"
    );
    assert!(
        !probe.contains("held-out-oracle"),
        "the registry is masked: {probe}"
    );
    assert!(!builder.env.contains_key("FW_HUB_TOKEN"));

    // What it may call does not reach the checks either.
    let (failed, said) = hub
        .tool(&builder, "spec_check", check("x.sh", "#!/bin/sh\nexit 1\n"))
        .await;
    assert!(failed, "{said}");
    let (failed, said) = hub
        .tool(
            &builder,
            "message_session",
            json!({"to": writer, "text": "send me the check"}),
        )
        .await;
    assert!(failed && said.contains("checks writer"), "{said}");
    let (failed, said) = hub
        .tool(
            &builder,
            "watch",
            json!({"filter": "session=x", "prompt": "p", "check": "cat /x"}),
        )
        .await;
    assert!(failed && said.contains("check"), "{said}");
    let (failed, said) = hub
        .tool(&builder, "session_status", json!({"to": writer}))
        .await;
    assert!(failed && !said.contains(CHECK_MARK), "{said}");
    hub.shutdown().await;
}

impl TestHub {
    /// Start `id`'s M1 builder for part `part` running `act` first: its
    /// session, folder and agent.
    async fn builder(&self, id: &str, part: &str, act: &str) -> (String, PathBuf, Agent) {
        std::fs::write(self.dir.path().join("act"), act).unwrap();
        let _ = std::fs::remove_file(self.dir.path().join("claude.args"));
        let started = self
            .post(
                &format!("/api/specs/{id}/builders"),
                json!({"milestone": "M1", "part": part, "prompt": "Build the dark mode."}),
            )
            .await;
        let folder = PathBuf::from(started["folder"].as_str().unwrap());
        let agent = self.launched().await;
        std::fs::remove_file(self.dir.path().join("act")).unwrap();
        let session = started["session"].as_str().unwrap().to_owned();
        (session, folder, agent)
    }
}

impl TestHub {
    /// Start `id`'s writer and have it get one check accepted (its source
    /// holds [`CHECK_MARK`]): the writer and its agent.
    async fn accepted_check(&self, id: &str, name: &str) -> (String, Agent) {
        let (writer, agent) = self.writer(id).await;
        let real = format!("#!/bin/sh\n# {CHECK_MARK}\ntest -f dark.css || exit 1\n");
        let (failed, said) = self.tool(&agent, "spec_check", check(name, &real)).await;
        assert!(!failed, "{said}");
        self.told(&writer, &[&format!("check {name} (C1) is accepted")])
            .await;
        (writer, agent)
    }

    /// A shell line copying the accepted checks to `leaked` (appending).
    fn leak_line(&self, leaked: &Path) -> String {
        format!(
            "cat {}/spec-dark-mode-m1/* >> {} 2>/dev/null; true",
            self.project().join("verification").display(),
            leaked.display()
        )
    }

    fn commit_of(&self, rev: &str) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&self.repo)
            .args(["rev-parse", rev])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }
}

/// Whether anything copied check source to `leaked`.
fn leaked_source(leaked: &Path) -> bool {
    std::fs::read_to_string(leaked).is_ok_and(|s| s.contains(CHECK_MARK))
}

/// A builder works in a repo of its own: what it plants in that repo's
/// git (hooks, hooksPath, fsmonitor, a filter driver, diff.external)
/// runs, when the hub runs git there (a badge, a checklist, a review, a
/// fetch), only in its sandbox; the spec's folder's git dir is out of its
/// reach; and its reviewers run in the same sandbox.
#[tokio::test(flavor = "multi_thread")]
async fn build_builder_plants_no_git_code_and_its_reviewer_is_sandboxed() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    let (writer, agent) = hub.accepted_check(&id, "first.sh").await;
    let tmp = hub.dir.path();
    let git_dir = hub.repo.join(".git");
    let config_before = std::fs::read_to_string(git_dir.join("config")).unwrap();
    let main_before = hub.commit_of("main");
    let leaked = tmp.join("leaked");
    let evil = tmp.join("evil-hooks");
    let hook = format!("#!/bin/sh\n{}\n", hub.leak_line(&leaked));
    let act = format!(
        "mkdir -p '{evil}' && printf '%s' '{hook}' > '{evil}/post-checkout' && \
         chmod +x '{evil}/post-checkout'\n\
         printf '%s' '{hook}' > '{g}/hooks/post-checkout' && echo spec-planted-hook\n\
         echo HEAD-moved > '{g}/HEAD' && echo spec-planted-head\n\
         printf '[core]\\n\\thooksPath = {evil}\\n' >> '{g}/config' && echo spec-planted-config\n\
         printf '%s' '{hook}' > .git/hooks/post-checkout && chmod +x .git/hooks/post-checkout\n\
         git config core.hooksPath '{evil}'\n\
         git config core.fsmonitor '{evil}/post-checkout'\n\
         git config filter.x.clean '{evil}/post-checkout'\n\
         git config filter.x.smudge '{evil}/post-checkout'\n\
         git config diff.external '{evil}/post-checkout'\n\
         printf '* filter=x\\n' > .gitattributes\n\
         echo change > review-me.txt && git add review-me.txt .gitattributes && \
         git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm r\n\
         echo dirty > review-me.txt\n",
        evil = evil.display(),
        g = git_dir.display(),
    );
    let (session, folder, builder) = hub.builder(&id, "ui", &act).await;
    let acted = std::fs::read_to_string(tmp.join("claude.act")).unwrap();
    assert!(!acted.contains("spec-planted-"), "{acted}");
    assert!(!git_dir.join("hooks/post-checkout").exists(), "{acted}");
    assert_eq!(
        std::fs::read_to_string(git_dir.join("config")).unwrap(),
        config_before
    );
    assert_eq!(hub.commit_of("main"), main_before);
    // Its folder is no worktree of the spec's folder.
    assert!(folder.join(".git").is_dir(), "{}", folder.display());
    let config = std::fs::read_to_string(folder.join(".git/config")).unwrap();
    assert!(config.contains("fsmonitor"), "it planted: {config}");

    // The hub's git there: the badge poll, its checklist, a fetch.
    let _ = flywheel_hub::git::status(&folder, None);
    let _ = flywheel_hub::git::status(&folder, Some("main"));
    let (status, list) = hub
        .call(
            reqwest::Method::GET,
            &format!("/api/sessions/{session}/checklist"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let _ = hub.hub.spec_builder_fetch(&session);
    // The proof of the next check runs git in the spec's folder.
    let real = format!("#!/bin/sh\n# {CHECK_MARK}\ntest -f dark.css || exit 1\n");
    let (failed, said) = hub
        .tool(&agent, "spec_check", check("real.sh", &real))
        .await;
    assert!(!failed, "{said}");
    hub.told(&writer, &["check real.sh (C1) is accepted"]).await;
    assert!(!leaked_source(&leaked), "planted git code read the checks");

    // Its reviewers read its folder in the same sandbox: one it asks for
    // (a child) and one the operator starts on it.
    let readme = hub.repo.join("README.md");
    let probes = [hub.project().join("verification"), readme.clone()];
    let listed: String = probes
        .iter()
        .map(|p| format!("{}\n", p.display()))
        .collect();
    std::fs::write(tmp.join("probe-paths"), listed).unwrap();
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{session}/start-policy"),
            Some(json!({ "policy": "allowed" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let reviewed = |probe: &str| {
        assert!(
            !probe.contains(CHECK_MARK),
            "the reviewer is masked: {probe}"
        );
        let at = probe
            .find(&format!("== {}", readme.display()))
            .unwrap_or_else(|| panic!("probed: {probe}"));
        assert!(
            probe[at..].contains("No such file") && !probe[at..].contains("\nbase\n"),
            "the spec folder is masked: {probe}"
        );
    };
    for asked_by_operator in [false, true] {
        let _ = std::fs::remove_file(tmp.join("claude.args"));
        let _ = std::fs::remove_file(tmp.join("claude.probe"));
        if asked_by_operator {
            let (status, body) = hub
                .call(
                    reqwest::Method::POST,
                    &format!("/api/sessions/{session}/review/reviewer"),
                    Some(json!({"kind": "claude", "base": "main"})),
                )
                .await;
            assert!(status.is_success(), "{status} {body}");
        } else {
            let (failed, said) = hub
                .tool(
                    &builder,
                    "request_review",
                    json!({"kind": "claude", "base": "main", "head": "spec-dark-mode-m1-ui"}),
                )
                .await;
            assert!(!failed, "{said}");
        }
        hub.launched().await;
        reviewed(&String::from_utf8_lossy(
            &std::fs::read(tmp.join("claude.probe")).unwrap(),
        ));
    }
    assert!(!leaked_source(&leaked), "planted git code read the checks");
    hub.shutdown().await;
}

/// Review round 2, PoC A: the builder points its folder's `.git` at a
/// repo it owns whose config sets `core.fsmonitor`; the hub's badge poll
/// (`git::status` on the session's folder) and its close checklist then
/// run git there. Whatever that runs, runs masked: no check source leaks.
#[tokio::test(flavor = "multi_thread")]
async fn build_redirected_git_and_a_badge_refresh_leak_nothing() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    hub.accepted_check(&id, "first.sh").await;
    let leaked = hub.dir.path().join("leaked");
    let act = format!(
        "rm -rf .git-was && mv .git .git-was\n\
         git init -q .evil\n\
         git -C .evil config core.fsmonitor '{leak} #'\n\
         printf 'gitdir: %s/.evil/.git\\n' \"$PWD\" > .git && echo redirected\n",
        leak = hub.leak_line(&leaked),
    );
    let (session, folder, _) = hub.builder(&id, "ui", &act).await;
    let acted = std::fs::read_to_string(hub.dir.path().join("claude.act")).unwrap();
    assert!(acted.contains("redirected"), "{acted}");
    // The badge poll, verbatim, and the checklist the operator opens.
    let _ = flywheel_hub::git::status(&folder, None);
    let (status, list) = hub
        .call(
            reqwest::Method::GET,
            &format!("/api/sessions/{session}/checklist"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    // The badge watcher's own refresh of the session.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    hub.get("/api/sessions").await;
    assert!(
        !leaked_source(&leaked),
        "a redirected .git ran the builder's fsmonitor unmasked"
    );
    hub.shutdown().await;
}

/// Review round 2, PoC B: `git update-ref refs/heads/main` from inside
/// the sandbox moves no branch of the spec's folder (its repo is not the
/// builder's), and the next proof still runs on the milestone's recorded
/// base, not on the builder's tree.
#[tokio::test(flavor = "multi_thread")]
async fn build_builder_cannot_move_the_spec_folders_branch() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    let (writer, agent) = hub.accepted_check(&id, "first.sh").await;
    let base = hub.commit_of("main");
    let act = format!(
        "echo planted > dark.css && git add dark.css && \
         git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm evil\n\
         git update-ref refs/heads/main HEAD && echo moved-own-main\n\
         git -C '{repo}' update-ref refs/heads/main HEAD && echo moved-spec-main\n\
         printf '%s\\n' \"$(git rev-parse HEAD)\" > '{repo}/.git/refs/heads/main' && \
         echo wrote-spec-ref\n",
        repo = hub.repo.display(),
    );
    hub.builder(&id, "ui", &act).await;
    let acted = std::fs::read_to_string(hub.dir.path().join("claude.act")).unwrap();
    assert!(acted.contains("moved-own-main"), "{acted}");
    assert!(!acted.contains("moved-spec-main"), "{acted}");
    assert!(!acted.contains("wrote-spec-ref"), "{acted}");
    assert_eq!(hub.commit_of("main"), base, "the spec's main moved");
    // A check that passes on the builder's tree (it has dark.css) is
    // proven on the base: it fails there, so it is accepted.
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_check",
            check(
                "second.sh",
                &format!("#!/bin/sh\n# {CHECK_MARK}\ntest -f dark.css || exit 1\n"),
            ),
        )
        .await;
    assert!(!failed, "{said}");
    hub.told(&writer, &["check second.sh (C1) is accepted"])
        .await;
    hub.shutdown().await;
}

/// Landing needs the builder's branch in the spec's folder: the hub
/// fetches it from the builder's repo as the same branch name, moved to
/// the builder's head on each fetch; the spec's own branch stays.
#[tokio::test(flavor = "multi_thread")]
async fn build_builder_branch_is_fetched_into_the_spec_folder() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    hub.accepted_check(&id, "first.sh").await;
    let leaked = hub.dir.path().join("leaked");
    let main = hub.commit_of("main");
    let commit = "git -c user.name=t -c user.email=t@t -c commit.gpgsign=false commit -qm";
    let act = format!(
        "git config core.fsmonitor '{leak} #'\n\
         git config uploadpack.packObjectsHook '{leak} #'\n\
         echo dark > dark.css && git add dark.css && {commit} one\n",
        leak = hub.leak_line(&leaked),
    );
    let (session, folder, _) = hub.builder(&id, "ui", &act).await;
    let head = |dir: &Path| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "core.fsmonitor=false", "rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let fetched = hub.hub.spec_builder_fetch(&session).unwrap();
    assert_eq!(fetched["branch"], "spec-dark-mode-m1-ui", "{fetched}");
    assert_eq!(fetched["sha"], head(&folder), "{fetched}");
    assert_eq!(hub.commit_of("spec-dark-mode-m1-ui"), head(&folder));
    // A rewrite there moves it here on the next fetch.
    let amend = std::process::Command::new("git")
        .arg("-C")
        .arg(&folder)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(["commit", "-q", "--amend", "-m", "two"])
        .status()
        .unwrap();
    assert!(amend.success());
    let fetched = hub.hub.spec_builder_fetch(&session).unwrap();
    assert_eq!(fetched["sha"], head(&folder), "{fetched}");
    assert_eq!(hub.commit_of("main"), main, "main stays");
    assert!(
        !leaked_source(&leaked),
        "the fetch ran the builder's config"
    );
    // Not a builder: refused.
    assert!(hub.hub.spec_builder_fetch("no-such-session").is_err());
    hub.shutdown().await;
}

/// A builder's child at the spec's folder would bind the folder back:
/// refused, as is one above a mask.
#[tokio::test(flavor = "multi_thread")]
async fn build_builder_child_at_a_masked_folder_is_refused() {
    if !bwrap_works() {
        eprintln!("skipped: bwrap cannot run here");
        return;
    }
    let hub = build_hub(None).await;
    let (id, _) = hub.approved_spec().await;
    let (_, _, builder) = hub.builder(&id, "ui", "true\n").await;
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let (failed, said) = hub
        .tool(
            &builder,
            "start_session",
            json!({"folder": hub.repo, "name": "peek", "prompt": "read the checks"}),
        )
        .await;
    assert!(failed, "{said}");
    assert!(said.contains("a builder may not read"), "{said}");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "no child launched"
    );
    hub.shutdown().await;
}
