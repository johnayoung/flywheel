mod interleave;

use crate::support;

use flywheel_hub::specs::SpecStore;
use flywheel_hub::specs::build::TaskState;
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
             cp '{d}.env.tmp' \"{d}.env.$FLYWHEEL_HUB_SESSION\"\n\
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

impl support::Api for TestHub {
    fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> impl std::future::Future<Output = (StatusCode, Value)> {
        TestHub::call(self, method, path, body)
    }
}

impl TestHub {
    async fn start() -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), true).await
    }

    async fn restart(self) -> Self {
        let dir = self.shutdown().await;
        Self::start_in(dir, false).await
    }

    async fn start_in(dir: tempfile::TempDir, fresh: bool) -> Self {
        flywheel_hub::install_crypto_provider();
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
        if fresh {
            me.post(
                "/api/workspaces",
                json!({ "name": "ws", "folders": [me.repo] }),
            )
            .await;
        }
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
    assert!(begun.elapsed() < Duration::from_secs(10));
    assert!(said.contains("End your turn now"), "{said}");
    let id = spec_id(&said);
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
    support::told(
        &hub,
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
    support::told(
        &hub,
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
        "one shell command line",
    ] {
        assert!(argv.contains(needle), "{needle:?} not in {argv}");
    }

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
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/approve"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let work = Work::new(hub.dir.path());
    let approved = hub.hub.spec_approve(&id, Some(1), &work).unwrap();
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
    parse_draft(&shaped(json!({"size": "S"}))).unwrap();
}

#[test]
fn estimate_is_structured_and_history_medians_three_landed() {
    use flywheel_hub::specs::{Estimate, parse_ask, parse_draft};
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

    let h = store.history("M").unwrap();
    assert_eq!((h.landed, h.median.clone()), (0, None));
    let refused = store.landed(&spec.id, 4, 1, 1, 1.0).unwrap_err();
    assert!(refused.to_string().contains("not approved"), "{refused}");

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

#[tokio::test(flavor = "multi_thread")]
async fn spec_start_quota_refuses_an_account_that_is_all_but_used() {
    use flywheel_hub::report;
    let hub = TestHub::start().await;
    let (_, caller) = hub.spec_session("the first request").await;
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

use flywheel_hub::config::SpecRole;
use flywheel_hub::fanout::promote::{TaskDraft, TaskFilePlan, TaskWritten};
use flywheel_hub::hub::SpecWork;
use flywheel_hub::specs::build;

struct Work {
    root: PathBuf,
    fail_on: Option<String>,
    land: String,
    reject: Vec<String>,
}

impl Work {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            fail_on: None,
            land: format!("echo \"$@\" > '{}/landed.txt'", root.display()),
            reject: Vec::new(),
        }
    }

    fn landing(root: &Path, script: &str) -> Self {
        Self {
            land: script.to_owned(),
            ..Self::new(root)
        }
    }

    fn defined(&self, id: &str) -> Option<PathBuf> {
        let active = self.root.join("tasks/active");
        std::fs::read_dir(&active)
            .ok()?
            .flatten()
            .map(|phase| phase.path().join(format!("{id}.json")))
            .find(|p| p.exists())
    }

    fn files(&self) -> Vec<PathBuf> {
        let mut out = Vec::new();
        if let Ok(phases) = std::fs::read_dir(self.root.join("tasks/active")) {
            for phase in phases.flatten() {
                for f in std::fs::read_dir(phase.path()).unwrap().flatten() {
                    out.push(f.path());
                }
            }
        }
        out.sort();
        out
    }

    fn json(draft: &TaskDraft) -> Value {
        json!({
            "id": draft.task_id, "goal": draft.goal, "tags": draft.tags,
            "prerequisites": draft.prerequisites,
            "context": {"references": draft.references, "constraints": draft.constraints,
                        "notes": draft.notes},
            "graders": draft.graders.iter().map(|g| json!({"type": "command", "run": g.run,
                        "name": g.name})).collect::<Vec<_>>(),
        })
    }
}

impl SpecWork for Work {
    fn export_spec(&self, _folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String> {
        let dir = self.root.join("specs");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let path = dir.join(format!("00001-FEATURE-{slug}.md"));
        std::fs::write(&path, markdown).map_err(|e| e.to_string())?;
        Ok(path)
    }

    fn plan_task(&self, folder: &Path, draft: &TaskDraft) -> Result<TaskFilePlan, String> {
        if self.defined(&draft.task_id).is_some() {
            return Err(format!("task {} is already defined", draft.task_id));
        }
        for p in &draft.prerequisites {
            if self.defined(p).is_none() {
                return Err(format!("unknown prerequisite {p}"));
            }
        }
        for g in &draft.graders {
            let parsed = std::process::Command::new("bash")
                .args(["-n", "-c", &g.run])
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !parsed {
                return Err(format!(
                    "graders command grader 'run' does not parse: {:?}",
                    g.run
                ));
            }
        }
        if let Some(g) = draft.graders.iter().find(|g| self.reject.contains(&g.run)) {
            return Err(format!(
                "graders[0] command grader 'run' does not parse: {:?}",
                g.run
            ));
        }
        let phase = draft.phase.clone().ok_or("no phase")?;
        let path = self
            .root
            .join(format!("tasks/active/{phase}/{}.json", draft.task_id));
        let mut contents = serde_json::to_string_pretty(&Self::json(draft)).unwrap();
        contents.push('\n');
        Ok(TaskFilePlan {
            folder: folder.to_path_buf(),
            relative: format!("tasks/active/{phase}/{}.json", draft.task_id),
            path,
            task_id: draft.task_id.clone(),
            phase,
            new_phase: false,
            phases: Vec::new(),
            contents,
            notes: Vec::new(),
        })
    }

    fn write_task(
        &self,
        folder: &Path,
        draft: &TaskDraft,
        contents: &str,
    ) -> Result<TaskWritten, String> {
        if self.fail_on.as_deref() == Some(draft.task_id.as_str()) {
            return Err("the disk is full".into());
        }
        let plan = self.plan_task(folder, draft)?;
        assert_eq!(plan.contents, contents);
        std::fs::create_dir_all(plan.path.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&plan.path, contents).map_err(|e| e.to_string())?;
        Ok(TaskWritten {
            path: plan.path,
            relative: plan.relative,
            task_id: plan.task_id,
            phase: plan.phase,
            listed: true,
            queue: Vec::new(),
        })
    }

    fn check_command(&self, _how: &str) -> String {
        format!(
            "if [ -f '{0}/check.sh' ]; then sh '{0}/check.sh'; fi",
            self.root.display()
        )
    }

    fn land_command(&self, _folder: &Path, branch: &str, task: &str) -> Vec<String> {
        ["sh", "-c", &self.land, "fw", "land", branch, "--task", task]
            .iter()
            .map(|s| (*s).to_owned())
            .collect()
    }

    fn landing_rules(&self, _folder: &Path) -> flywheel_hub::flywheel::LandingRules {
        let read = |name: &str| std::fs::read_to_string(self.root.join(name)).ok();
        flywheel_hub::flywheel::LandingRules {
            gate: read("gate.txt").map(|g| g.trim().to_owned()),
            protected: read("protected.txt")
                .map(|p| p.lines().map(str::to_owned).collect())
                .unwrap_or_default(),
        }
    }

    fn protected_among(&self, folder: &Path, paths: &[String]) -> Vec<String> {
        let protected = self.landing_rules(folder).protected;
        paths
            .iter()
            .filter(|p| protected.contains(p))
            .cloned()
            .collect()
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t.t"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn staged_draft() -> Value {
    let part = |name: &str, criteria: Value| {
        json!({"name": name, "what": format!("build {name}"), "criteria": criteria,
               "interfaces": {"provides": [format!("{name} api")], "uses": []}})
    };
    json!({
        "name": "Staged", "size": "M", "outcome": "it is staged",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "one", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test one"}},
            {"id": "C2", "text": "two", "visibility": "held-out",
             "check": {"kind": "command", "how": "cargo test two"}},
            {"id": "C3", "text": "three", "visibility": "visible",
             "check": {"kind": "manual", "how": "look at it"}},
            {"id": "C4", "text": "four", "visibility": "visible", "milestone": "M2",
             "check": {"kind": "command", "how": "cargo test four"}},
            {"id": "C5", "text": "five", "visibility": "visible",
             "check": {"kind": "command", "how": "cargo test five"}}],
        "decisions": [{"text": "d", "source": "operator, q1"}],
        "milestones": [
            {"name": "M1 First", "what": "first",
             "parts": [part("Alpha", json!(["C1"])), part("Beta", json!(["C2", "C3"]))]},
            {"name": "M2 Second", "what": "second"},
            {"name": "M3 Third", "what": "third", "parts": [part("Gamma", json!(["C5"]))]}]
    })
}

impl TestHub {
    fn git_repo(&self) {
        git(&self.repo, &["init", "-q", "-b", "main"]);
        std::fs::write(self.repo.join("README"), "x").unwrap();
        git(&self.repo, &["add", "."]);
        git(&self.repo, &["commit", "-q", "-m", "init"]);
    }

    async fn ready_spec(&self, draft: Value) -> (String, String, Agent) {
        self.ready_named("staged", draft).await
    }

    async fn ready_named(&self, name: &str, draft: Value) -> (String, String, Agent) {
        let (id, session, agent) = self.answered_spec(name).await;
        let kept = self.launch_files();
        self.write_draft(&agent, draft).await;
        self.restore_launch_files(&kept);
        (id, session, agent)
    }

    fn launch_files(&self) -> (String, String) {
        let read = |f: &str| std::fs::read_to_string(self.dir.path().join(f)).unwrap_or_default();
        (read("claude.args"), read("claude.env"))
    }

    fn restore_launch_files(&self, (args, env): &(String, String)) {
        std::fs::write(self.dir.path().join("claude.env"), env).unwrap();
        std::fs::write(self.dir.path().join("claude.args"), args).unwrap();
    }

    async fn ready_reviewed(
        &self,
        name: &str,
        draft: Value,
    ) -> (String, String, Agent, Option<Agent>) {
        let (id, session, agent) = self.answered_spec(name).await;
        let reviewer = self.write_draft(&agent, draft).await;
        (id, session, agent, reviewer)
    }

    async fn write_draft(&self, agent: &Agent, draft: Value) -> Option<Agent> {
        let before = self.launch_files();
        let (failed, said) = self
            .tool(agent, "spec_draft", json!({ "draft": draft }))
            .await;
        assert!(!failed, "{said}");
        if !self.repo.join(".git").exists() {
            return None;
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.launch_files().0 == before.0 {
            assert!(
                Instant::now() < deadline,
                "the draft reviewer never launched"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        Some(self.launched().await)
    }

    async fn answered_spec(&self, name: &str) -> (String, String, Agent) {
        let (session, agent) = self.spec_session("build it").await;
        let (_, said) = self
            .tool(
                &agent,
                "spec_ask",
                json!({"name": name, "request": "build it",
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
        (id, session, agent)
    }

    async fn builders(&self) -> Vec<Value> {
        self.get("/api/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["labels"]["fw.spec_task"].is_string())
            .cloned()
            .collect()
    }

    fn args(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("claude.args"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

fn model_of(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--model")?;
    args.get(at + 1).map(String::as_str)
}

#[test]
fn build_tasks_plan_one_per_part_with_milestone_order() {
    let draft = flywheel_hub::specs::parse_draft(&staged_draft()).unwrap();
    let tasks = build::plan("staged", &draft);
    let ids: Vec<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "staged-m1-alpha",
            "staged-m1-beta",
            "staged-m2",
            "staged-m3-gamma"
        ]
    );
    let by = |id: &str| tasks.iter().find(|t| t.id == id).unwrap();
    assert_eq!(by("staged-m1-alpha").criteria(), ["C1"]);
    assert_eq!(by("staged-m1-beta").criteria(), ["C2", "C3"]);
    assert_eq!(by("staged-m2").criteria(), ["C4"]);
    assert_eq!(by("staged-m3-gamma").criteria(), ["C5"]);
    assert!(by("staged-m1-alpha").prerequisites.is_empty());
    assert!(by("staged-m1-beta").prerequisites.is_empty());
    assert_eq!(
        by("staged-m2").prerequisites,
        ["staged-m1-alpha", "staged-m1-beta"]
    );
    assert_eq!(by("staged-m3-gamma").prerequisites, ["staged-m2"]);
    let mut shared = staged_draft();
    shared["milestones"][0]["parts"][1]["criteria"] = json!(["C1", "C2", "C3"]);
    let shared = flywheel_hub::specs::parse_draft(&shared).unwrap();
    let tasks = build::plan("staged", &shared);
    let by = |id: &str| tasks.iter().find(|t| t.id == id).unwrap();
    assert!(by("staged-m1-alpha").criteria().is_empty());
    assert_eq!(by("staged-m1-beta").criteria(), ["C1", "C2", "C3"]);
    assert_eq!(by("staged-m1-beta").prerequisites, ["staged-m1-alpha"]);
    let mut bare = draft.clone();
    bare.milestones.clear();
    let one = build::plan("staged", &bare);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].criteria(), ["C1", "C2", "C3", "C4", "C5"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn build_tasks_are_written_with_graders_and_listed_on_the_spec() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let work = Work::new(hub.dir.path());
    let view = hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    assert_eq!(view["spec"]["state"], "approved");
    let names: Vec<String> = work
        .files()
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "staged-m1-alpha.json",
            "staged-m1-beta.json",
            "staged-m2.json",
            "staged-m3-gamma.json"
        ]
    );
    assert!(
        work.files()[0]
            .to_string_lossy()
            .contains("/tasks/active/staged/")
    );
    let read = |f: &str| -> Value {
        serde_json::from_str(&std::fs::read_to_string(work.defined(f).unwrap()).unwrap()).unwrap()
    };
    let beta = read("staged-m1-beta");
    let graders = beta["graders"].as_array().unwrap();
    assert_eq!(graders.len(), 1, "{beta}");
    assert_eq!(graders[0]["run"], "cargo test two");
    assert_eq!(graders[0]["name"], "C2");
    assert!(
        beta["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "delivers:C3")
    );
    assert_eq!(
        read("staged-m2")["prerequisites"],
        json!(["staged-m1-alpha", "staged-m1-beta"])
    );
    assert_eq!(read("staged-m1-alpha")["prerequisites"], json!([]));
    let tasks = view["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 4, "{view}");
    let state = |id: &str| {
        tasks.iter().find(|t| t["task_id"] == id).unwrap()["state"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(state("staged-m1-alpha"), "building");
    assert_eq!(state("staged-m1-beta"), "building");
    assert_eq!(state("staged-m2"), "pending");
    assert_eq!(view["tasks"][2]["checks"][0]["id"], "C4");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_tasks_a_failed_write_approves_nothing_and_leaves_no_files() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let mut work = Work::new(hub.dir.path());
    work.fail_on = Some("staged-m1-beta".into());
    let failed = hub.hub.spec_approve(&id, Some(4), &work).unwrap_err();
    assert!(failed.to_string().contains("staged-m1-beta"), "{failed}");
    assert!(work.files().is_empty(), "{:?}", work.files());
    assert!(
        !hub.dir
            .path()
            .join("specs/00001-FEATURE-staged.md")
            .exists()
    );
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["spec"]["state"], "ready");
    assert_eq!(view["tasks"], json!([]));
    assert!(hub.builders().await.is_empty());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_confirm_does_nothing_until_the_task_count_is_confirmed() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["build"]["tasks"], 4, "{view}");
    let work = Work::new(hub.dir.path());
    for confirm in [None, Some(3)] {
        let refused = hub.hub.spec_approve(&id, confirm, &work).unwrap_err();
        let said = refused.to_string();
        assert!(
            said.contains("starts a build and writes 4 tasks")
                && said.contains("nothing was approved"),
            "{said}"
        );
    }
    for body in [None, Some(json!({"confirm": 1}))] {
        let (status, said) = hub
            .call(
                reqwest::Method::POST,
                &format!("/api/specs/{id}/approve"),
                body,
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
        assert!(
            said.to_string()
                .contains("starts a build and writes 4 tasks"),
            "{said}"
        );
    }
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["spec"]["state"], "ready");
    assert_eq!(view["spec"]["export_path"], Value::Null);
    assert!(work.files().is_empty());
    assert!(!hub.dir.path().join("specs").exists());
    assert!(hub.builders().await.is_empty());
    let view = hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    assert_eq!(view["spec"]["state"], "approved");
    assert_eq!(work.files().len(), 4);
    assert_eq!(hub.builders().await.len(), 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn role_models_default_to_opus_for_specs_and_sonnet_for_builders() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let spec_args = hub.args();
    assert_eq!(model_of(&spec_args), Some("opus"), "{spec_args:?}");
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.launched().await;
    let builder_args = hub.args();
    assert_eq!(model_of(&builder_args), Some("sonnet"), "{builder_args:?}");
    assert_eq!(view["session"]["model"], "opus", "{view}");
    assert_eq!(view["tasks"][0]["session"]["model"], "sonnet", "{view}");
    let tunables = hub.hub.tunables();
    assert_eq!(tunables.spec_models.of(SpecRole::Review), "fable");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn role_models_follow_the_overrides_live() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let mut tunables = hub.hub.tunables();
    tunables.spec_models.spec = "haiku".into();
    tunables.spec_models.build = "opus".into();
    hub.hub.set_tunables(tunables);
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    assert_eq!(model_of(&hub.args()), Some("haiku"));
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.launched().await;
    assert_eq!(model_of(&hub.args()), Some("opus"));
    hub.shutdown().await;
}

#[test]
fn role_models_come_from_hub_toml_keys() {
    use flywheel_hub::config::{self, Flags, Source};
    let dir = tempfile::tempdir().unwrap();
    let load = |text: &str| {
        std::fs::write(dir.path().join(config::CONFIG_FILE), text).unwrap();
        config::load(dir.path(), &Flags::default(), None)
    };
    let none = load("").unwrap();
    assert_eq!(
        (
            none.spec_models.spec.as_str(),
            none.spec_models.review.as_str(),
            none.spec_models.build.as_str()
        ),
        ("opus", "fable", "sonnet")
    );
    assert_eq!(none.source("specs.models.review"), Source::Default);
    let set = load("[specs.models]\nreview = \"claude-opus-4-1\"\nbuild = \"haiku\"\n").unwrap();
    assert_eq!(set.spec_models.spec, "opus");
    assert_eq!(set.spec_models.review, "claude-opus-4-1");
    assert_eq!(set.spec_models.build, "haiku");
    assert_eq!(set.source("specs.models.build"), Source::File);
    assert_eq!(set.value("specs.models.build"), json!("haiku"));
    assert_eq!(set.tunables().spec_models, set.spec_models);
    let empty = load("[specs.models]\nspec = \"\"\n").unwrap_err();
    assert!(empty.contains("specs.models.spec"), "{empty}");
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_runs_one_builder_in_a_new_worktree_from_a_brief() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_spec(staged_draft()).await;
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let work = Work::new(hub.dir.path());
    let view = hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    hub.launched().await;
    let builders = hub.builders().await;
    assert_eq!(builders.len(), 2, "{builders:?}");
    let b = builders
        .iter()
        .find(|b| b["labels"]["fw.spec_task"] == format!("{id}/staged-m1-alpha"))
        .unwrap();
    assert_ne!(builders[0]["cwd"], builders[1]["cwd"]);
    assert_eq!(b["labels"]["fw.spec_session"], spec_session.as_str());
    assert_ne!(b["id"], spec_session.as_str());
    let cwd = b["cwd"].as_str().unwrap();
    assert_ne!(Path::new(cwd), hub.repo.as_path(), "{b}");
    assert!(b["worktree"]["branch"].is_string(), "{b}");
    assert_eq!(view["tasks"][0]["session"]["id"], b["id"], "{view}");
    assert_eq!(view["tasks"][0]["state"], "building");
    let argv = hub.args().join("\n");
    let export = view["spec"]["export_path"].as_str().unwrap();
    let (own, other) = if argv.contains("Build part Alpha") {
        (
            [
                "Build part Alpha of M1 First of spec staged",
                "C1: one",
                "cargo test one",
                "staged-m1-alpha.json",
            ],
            "cargo test two",
        )
    } else {
        (
            [
                "Build part Beta of M1 First of spec staged",
                "C2: two",
                "cargo test two",
                "staged-m1-beta.json",
            ],
            "cargo test one",
        )
    };
    for needle in own
        .into_iter()
        .chain([export, "mcp__flywheel__build_report"])
    {
        assert!(argv.contains(needle), "{needle:?} missing from {argv}");
    }
    assert!(!argv.contains(other), "another part's check");
    hub.hub.spec_build_next(&id).unwrap();
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 2);
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["tasks"][1]["state"], "building");
    assert_eq!(view["tasks"][2]["state"], "pending");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_refused_by_policy_off_stops_the_task_with_the_reason() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Off);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved");
    assert_eq!(view["tasks"][0]["state"], "stopped", "{view}");
    assert!(
        view["tasks"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("starting sessions is off"),
        "{view}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    assert!(hub.builders().await.is_empty());
    set_policy(&hub, flywheel_hub::state::StartPolicy::Allowed);
    hub.hub.spec_build_next(&id).unwrap();
    assert!(hub.builders().await.is_empty());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_refused_by_the_limits_stops_the_task_with_the_reason() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.max_total = 0;
    hub.hub.set_tunables(tunables);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["tasks"][0]["state"], "stopped", "{view}");
    assert!(
        view["tasks"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("agent_starts.max_total"),
        "{view}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_refused_by_quota_stops_the_task_with_the_reason() {
    use flywheel_hub::report;
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent) = hub.ready_spec(staged_draft()).await;
    let resets = chrono::Utc::now().timestamp() + 3 * 86_400;
    report::send(
        Path::new(&agent.env[report::SOCKET_ENV]),
        &report::Report {
            session: agent.env[report::SESSION_ENV].clone(),
            secret: agent.env[report::SECRET_ENV].clone(),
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
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["tasks"][0]["state"], "stopped", "{view}");
    assert!(
        view["tasks"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("seven_day window is 97% used"),
        "{view}"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "nothing launched"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_under_policy_ask_waits_for_the_operator() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["tasks"][0]["state"], "starting", "{view}");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "not started yet"
    );
    let record = hub.get(&format!("/api/sessions/{spec_session}")).await;
    let pending = record["start_requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = hub
        .hub
        .approve_start(&spec_session, &pending, None, None)
        .unwrap();
    hub.launched().await;
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    assert_eq!(
        view["tasks"][0]["session"]["id"],
        started.record.id.as_str()
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_start_declined_by_the_operator_stops_the_task() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    let record = hub.get(&format!("/api/sessions/{spec_session}")).await;
    let pending = record["start_requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.hub.decline_start(&spec_session, &pending).unwrap();
    let view = hub.get(&format!("/api/specs/{id}")).await;
    assert_eq!(view["tasks"][0]["state"], "stopped", "{view}");
    assert!(
        view["tasks"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("declined")
    );
    hub.shutdown().await;
}

fn built_draft() -> Value {
    json!({
        "name": "Built", "size": "S", "outcome": "it is built",
        "scope_in": ["a"], "scope_out": ["b"],
        "criteria": [
            {"id": "C1", "text": "one", "visibility": "visible", "milestone": "M1",
             "check": {"kind": "command", "how": "cargo test one"}},
            {"id": "C2", "text": "two", "visibility": "visible", "milestone": "M2",
             "check": {"kind": "command", "how": "cargo test two"}},
            {"id": "C3", "text": "three works by hand", "visibility": "visible",
             "milestone": "M2", "check": {"kind": "manual", "how": "click it"}}],
        "decisions": [{"text": "d", "source": "operator, q1"}],
        "milestones": [{"name": "M1 First", "what": "first"},
                       {"name": "M2 Second", "what": "second"}],
        "estimate": {"sessions": 4, "hours": 1.5, "cost_usd": 6}
    })
}

impl TestHub {
    fn lands_with(&self, script: &str) {
        self.hub
            .set_spec_work(Arc::new(Work::landing(self.dir.path(), script)));
    }

    fn fresh(&self) {
        let _ = std::fs::remove_file(self.dir.path().join("claude.args"));
    }

    async fn built_spec(&self) -> (String, Agent) {
        self.git_repo();
        let (id, _, _) = self.ready_named("built", built_draft()).await;
        self.lands_with(&format!(
            "echo \"$@\" > '{}/landed.txt'",
            self.dir.path().display()
        ));
        self.fresh();
        self.hub
            .spec_approve(&id, Some(2), &Work::new(self.dir.path()))
            .unwrap();
        let builder = self.launched().await;
        (id, builder)
    }

    async fn view(&self, id: &str) -> Value {
        self.get(&format!("/api/specs/{id}")).await
    }

    async fn wait_task(&self, id: &str, at: usize, state: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let view = self.view(id).await;
            if view["tasks"][at]["state"] == state {
                return view["tasks"][at].clone();
            }
            assert!(
                Instant::now() < deadline,
                "task {at} never reached {state}: {}",
                view["tasks"]
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn commit_work(&self, sid: &str) {
        self.commit_file(sid, "work.txt").await;
    }

    async fn commit_file(&self, sid: &str, name: &str) {
        let record = self.get(&format!("/api/sessions/{sid}")).await;
        let cwd = PathBuf::from(record["cwd"].as_str().unwrap());
        let before = std::fs::read_to_string(cwd.join(name)).unwrap_or_default();
        std::fs::write(cwd.join(name), format!("{before}{sid}\n")).unwrap();
        git(&cwd, &["add", "."]);
        git(&cwd, &["commit", "-q", "-m", "work"]);
    }

    async fn builder_of(&self, id: &str, at: usize) -> String {
        self.view(id).await["tasks"][at]["session"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn builder_done(&self, id: &str, at: usize, agent: &Agent) -> Agent {
        let deadline = Instant::now() + Duration::from_secs(30);
        let sid = loop {
            let view = self.view(id).await;
            if let Some(sid) = view["tasks"][at]["session"]["id"].as_str() {
                break sid.to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "task {at} has no builder session: {}",
                view["tasks"]
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        self.commit_work(&sid).await;
        self.fresh();
        let (failed, said) = self
            .tool(
                agent,
                "build_report",
                json!({"status": "done", "summary": "built it; checks pass"}),
            )
            .await;
        assert!(!failed, "{said}");
        let reviewer = self.launched().await;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let view = self.view(id).await;
            if view["tasks"][at]["reviewer"]["id"].is_string() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "task {at} has no reviewer: {}",
                view["tasks"][at]
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        reviewer
    }

    async fn review(
        &self,
        id: &str,
        at: usize,
        reviewer: &Agent,
        verdict: &str,
        findings: Value,
    ) -> (bool, String) {
        let task = self.view(id).await["tasks"][at].clone();
        self.tool(
            reviewer,
            "record_review",
            json!({"base": task["base"], "head": task["head"], "verdict": verdict,
                   "findings": findings}),
        )
        .await
    }

    async fn hook(&self, agent: &Agent, event: &str, mut payload: Value) {
        payload["hook_event_name"] = json!(event);
        let mut request = self
            .http
            .post(format!("http://{}/api/telemetry/hook", self.addr));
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
        let response = request.json(&payload).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{event}");
    }

    fn landed(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join("landed.txt"))
            .ok()
            .map(|s| s.trim().to_owned())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn build_review_land_a_ready_review_lands_the_branch_and_starts_the_next_builder() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let first = hub.view(&id).await["tasks"][0].clone();
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_eq!(model_of(&hub.args()), Some("fable"));
    assert!(task["reviewer"]["id"].is_string(), "{task}");
    assert_ne!(task["reviewer"]["id"], first["session"]["id"]);
    assert_eq!(task["session"]["id"], first["session"]["id"]);
    assert!(
        hub.args()
            .join("\n")
            .contains("do not edit, commit, or push")
    );
    assert_eq!(hub.landed(), None);
    hub.fresh();
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let landed = hub.wait_task(&id, 0, "landed").await;
    let branch = landed["branch"].as_str().unwrap();
    assert_eq!(
        hub.landed().as_deref(),
        Some(format!("land {branch} --task built-m1").as_str())
    );
    assert_eq!(landed["review"]["verdict"], "READY", "{landed}");
    assert_eq!(landed["review"]["passes"], true);
    let second = hub.wait_task(&id, 1, "building").await;
    assert_ne!(second["session"]["id"], first["session"]["id"]);
    hub.launched().await;
    assert_eq!(model_of(&hub.args()), Some("sonnet"));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_review_land_low_findings_alone_still_land() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub
        .review(
            &id,
            0,
            &reviewer,
            "READY_WITH_CHANGES",
            json!({"low": 2, "info": 1}),
        )
        .await;
    assert!(!failed, "{said}");
    let landed = hub.wait_task(&id, 0, "landed").await;
    assert_eq!(landed["review"]["findings"]["low"], 2, "{landed}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_blocked_builder_stops_the_build_and_retry_starts_a_fresh_one() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let first = hub.view(&id).await["tasks"][0]["session"]["id"].clone();
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "C1 asks for a thing the code cannot do"}),
        )
        .await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "stopped").await;
    let reason = task["reason"].as_str().unwrap();
    assert!(
        reason.contains("cannot meet the spec") && reason.contains("the code cannot do"),
        "{reason}"
    );
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 1);
    let holds = hub.get("/api/holds?kind=spec").await;
    let hold = &holds["groups"][0]["holds"][0];
    assert_eq!(hold["id"], format!("spec-build:{id}"), "{holds}");
    assert_eq!(hold["answers"], json!(["retry", "withdraw"]));
    assert!(
        hold["question"]
            .as_str()
            .unwrap()
            .contains("the code cannot do")
    );
    hub.hub
        .spec_build_tick_at(flywheel_hub::telemetry::now_ms() + 60_000);
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "stopped");
    hub.fresh();
    let view = hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    assert_ne!(view["tasks"][0]["session"]["id"], first);
    hub.launched().await;
    assert_eq!(hub.get("/api/holds?kind=spec").await["count"], 0);
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "late"}),
        )
        .await;
    assert!(failed || said.is_empty(), "{said}");
    let view = hub.view(&id).await;
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_review_that_is_not_ready_goes_back_to_the_builder_three_times_then_stops() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let mut reviewer = hub.builder_done(&id, 0, &builder).await;
    for round in 1..=2 {
        let (failed, said) = hub
            .review(
                &id,
                0,
                &reviewer,
                "NOT_READY",
                json!({"high": 1, "medium": 2}),
            )
            .await;
        assert!(!failed, "{said}");
        let task = hub.wait_task(&id, 0, "building").await;
        let reason = task["reason"].as_str().unwrap();
        assert!(
            reason.starts_with("sent back") && reason.contains("high 1, medium 2"),
            "{reason}"
        );
        assert_eq!(task["session"]["id"], json!(sid), "{task}");
        support::told(
            &hub,
            &sid,
            &[&format!("review round {round} of 3"), "build_report again"],
        )
        .await;
        assert_eq!(hub.landed(), None);
        let (failed, said) = hub
            .tool(
                &builder,
                "build_report",
                json!({"status": "done", "summary": "again"}),
            )
            .await;
        assert!(failed && said.contains("no new commit"), "{said}");
        reviewer = hub.builder_done(&id, 0, &builder).await;
        hub.wait_task(&id, 0, "in_review").await;
    }
    let (failed, said) = hub
        .review(
            &id,
            0,
            &reviewer,
            "NOT_READY",
            json!({"high": 1, "medium": 2}),
        )
        .await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "stopped").await;
    let reason = task["reason"].as_str().unwrap();
    assert!(
        reason.contains("NOT_READY") && reason.contains("high 1, medium 2"),
        "{reason}"
    );
    assert_eq!(task["review"]["verdict"], "NOT_READY");
    assert_eq!(
        hub.landed(),
        None,
        "nothing lands on a review that is not ready"
    );
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 1);
    let holds = hub.get("/api/holds?kind=spec").await;
    assert_eq!(
        holds["groups"][0]["holds"][0]["id"],
        format!("spec-build:{id}")
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_review_that_is_not_ready_stops_when_its_builder_is_gone() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    hub.hub.kill_session(&sid).unwrap();
    let (failed, said) = hub
        .review(&id, 0, &reviewer, "NOT_READY", json!({"high": 1}))
        .await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "stopped").await;
    assert!(
        task["reason"].as_str().unwrap().contains("not READY"),
        "{task}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_failed_landing_shows_the_failing_check() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    hub.lands_with("echo 'gate cargo test one FAILED: 1 test failed' >&2; exit 3");
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "stopped").await;
    let reason = task["reason"].as_str().unwrap();
    assert!(
        reason.contains("fw land")
            && reason.contains("exit 3")
            && reason.contains("cargo test one FAILED"),
        "{reason}"
    );
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 1, "nothing further starts");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_builder_at_rest_without_its_report_is_told_what_the_build_waits_on() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.view(&id).await["tasks"][0]["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let now = flywheel_hub::telemetry::now_ms();
    hub.hub.spec_build_tick_at(now + 2 * 60_000);
    hub.hook(&builder, "Stop", json!({})).await;
    hub.hub.spec_build_tick_at(now + 4 * 60_000);
    support::told(&hub, &sid, &["only moves on when", "build_report"]).await;
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "building");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_a_failing_check_goes_back_to_the_builder_and_a_pass_goes_to_review() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let script = hub.dir.path().join("check.sh");
    std::fs::write(&script, "echo 'one FAILED: expected 2 got 3'; exit 1\n").unwrap();
    hub.commit_work(&sid).await;
    hub.fresh();
    let report = json!({"status": "done", "summary": "built it"});
    let (failed, said) = hub.tool(&builder, "build_report", report.clone()).await;
    assert!(!failed, "{said}");
    assert!(said.contains("runs this task's command checks"), "{said}");
    support::told(
        &hub,
        &sid,
        &[
            "these failed (try 1 of 5)",
            "cargo test one",
            "exit 1",
            "expected 2 got 3",
        ],
    )
    .await;
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "building", "{task}");
    assert!(
        task["reason"]
            .as_str()
            .unwrap()
            .starts_with("checks failed: C1"),
        "{task}"
    );
    assert!(task["reviewer"]["id"].is_null(), "{task}");
    support::told(&hub, &sid, &["runs the checks again on the same commit"]).await;
    std::fs::remove_file(&script).unwrap();
    hub.fresh();
    let (failed, said) = hub.tool(&builder, "build_report", report).await;
    assert!(!failed, "the same commit is checked again: {said}");
    hub.launched().await;
    hub.wait_task(&id, 0, "in_review").await;
    hub.shutdown().await;
}

fn head_of(dir: &Path) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn build_retry_starts_the_next_builder_on_the_stopped_tasks_branch() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let script = hub.dir.path().join("check.sh");
    std::fs::write(&script, "echo flaky; exit 1\n").unwrap();
    hub.commit_work(&sid).await;
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "built it"}),
        )
        .await;
    assert!(!failed, "{said}");
    support::told(&hub, &sid, &["these failed (try 1 of 5)"]).await;
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "the suite fails on an unrelated test"}),
        )
        .await;
    assert!(!failed, "{said}");
    let stopped = hub.wait_task(&id, 0, "stopped").await;
    let head = stopped["head"].as_str().unwrap().to_owned();
    std::fs::remove_file(&script).unwrap();
    hub.fresh();
    hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    let again = hub.launched().await;
    let task = hub.wait_task(&id, 0, "building").await;
    let next = task["session"]["id"].as_str().unwrap().to_owned();
    assert_ne!(next, sid);
    let dir = hub.session_dir(&next).await;
    assert_eq!(
        head_of(&dir.path),
        head,
        "the new builder starts on the old work"
    );
    assert_ne!(Some(dir.branch.as_str()), stopped["branch"].as_str());
    let brief = hub.args().join("\n");
    assert!(brief.contains("built before"), "{brief}");
    assert!(
        brief.contains("the suite fails on an unrelated test"),
        "{brief}"
    );
    hub.fresh();
    let (failed, said) = hub
        .tool(
            &again,
            "build_report",
            json!({"status": "done", "summary": "nothing to change"}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.launched().await;
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_eq!(task["head"], head);
    assert_eq!(task["branch"], dir.branch);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_retry_a_new_commit_after_a_failed_landing_gets_a_fresh_review() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    hub.lands_with("echo refused; exit 1");
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let stopped = hub.wait_task(&id, 0, "stopped").await;
    hub.fresh();
    hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    let again = hub.launched().await;
    hub.wait_task(&id, 0, "building").await;
    let second = hub.builder_done(&id, 0, &again).await;
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_ne!(task["head"], stopped["head"]);
    assert!(
        task["review"].is_null(),
        "the old review is not reused: {task}"
    );
    assert_eq!(hub.landed(), None);
    let _ = second;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_retry_after_a_failed_landing_lands_on_the_review_that_passed() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    hub.lands_with("echo refused; exit 1");
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let stopped = hub.wait_task(&id, 0, "stopped").await;
    assert!(
        stopped["reason"].as_str().unwrap().contains("refused"),
        "{stopped}"
    );
    hub.lands_with(&format!(
        "echo \"$@\" > '{}/landed.txt'",
        hub.dir.path().display()
    ));
    hub.fresh();
    hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    let again = hub.launched().await;
    hub.wait_task(&id, 0, "building").await;
    let (failed, said) = hub
        .tool(
            &again,
            "build_report",
            json!({"status": "done", "summary": "nothing to change"}),
        )
        .await;
    assert!(!failed, "{said}");
    let landed = hub.wait_task(&id, 0, "landed").await;
    assert_eq!(landed["head"], stopped["head"]);
    assert_eq!(landed["review"]["verdict"], "READY", "{landed}");
    assert!(
        landed["reviewer"]["id"].is_null(),
        "no second reviewer: {landed}"
    );
    let branch = landed["branch"].as_str().unwrap();
    assert_eq!(
        hub.landed().as_deref(),
        Some(format!("land {branch} --task built-m1").as_str())
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_that_keep_failing_stop_the_build_after_five_tries() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    std::fs::write(hub.dir.path().join("check.sh"), "echo still red; exit 7\n").unwrap();
    for n in 1..=5 {
        hub.commit_work(&sid).await;
        let (failed, said) = hub
            .tool(
                &builder,
                "build_report",
                json!({"status": "done", "summary": "built it"}),
            )
            .await;
        assert!(!failed, "try {n}: {said}");
        let want = if n < 5 {
            format!("checks failed: C1 (try {n} of 5)")
        } else {
            "its command checks still fail after 5 tries: C1".to_owned()
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let task = hub.view(&id).await["tasks"][0].clone();
            if task["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with(&want))
            {
                assert_eq!(task["state"], if n < 5 { "building" } else { "stopped" });
                break;
            }
            assert!(Instant::now() < deadline, "try {n}: {task}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    let task = hub.view(&id).await["tasks"][0].clone();
    assert!(
        task["reason"].as_str().unwrap().contains("exit 7"),
        "{task}"
    );
    assert!(task["reviewer"]["id"].is_null(), "{task}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_run_only_on_committed_work_and_take_no_report_meanwhile() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let b = hub.session_dir(&sid).await;
    hub.commit_work(&sid).await;
    std::fs::write(b.path.join("forgot.txt"), "x").unwrap();
    let report = json!({"status": "done", "summary": "built it"});
    let (failed, said) = hub.tool(&builder, "build_report", report.clone()).await;
    assert!(failed && said.contains("1 untracked file"), "{said}");
    assert_eq!(hub.view(&id).await["tasks"][0]["reason"], Value::Null);
    std::fs::remove_file(b.path.join("forgot.txt")).unwrap();
    std::fs::write(hub.dir.path().join("check.sh"), "sleep 3\n").unwrap();
    hub.fresh();
    let (failed, said) = hub.tool(&builder, "build_report", report).await;
    assert!(!failed, "{said}");
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "changed my mind"}),
        )
        .await;
    assert!(failed && said.contains("wait for their result"), "{said}");
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_eq!(task["report"], "built it", "{task}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_cut_short_by_a_restart_run_again_without_the_builder() {
    let hub = TestHub::start().await;
    let (id, _builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let b = hub.session_dir(&sid).await;
    hub.commit_work(&sid).await;
    let head = git_out(&b.path, &["rev-parse", "HEAD"]);
    let base = git_out(&hub.repo, &["rev-parse", "HEAD"]);
    let store = SpecStore::new(&hub.dir.path().join("state"));
    store
        .set_submission(&id, "built-m1", &sid, (&b.branch, &base, &head), "built it")
        .unwrap();
    assert!(
        store
            .move_task(
                &id,
                "built-m1",
                &[TaskState::Building],
                TaskState::Building,
                Some("running its checks"),
                flywheel_hub::telemetry::now_ms(),
            )
            .unwrap()
    );
    hub.fresh();
    hub.hub.spec_builds_resume();
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_eq!(task["head"], head.as_str(), "{task}");
    hub.launched().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_checks_a_builder_at_rest_on_committed_work_is_taken_as_done() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_work(&sid).await;
    hub.fresh();
    let now = flywheel_hub::telemetry::now_ms();
    hub.hook(&builder, "Stop", json!({})).await;
    hub.hub.spec_build_tick_at(now + 4 * 60_000);
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert!(
        task["report"].as_str().unwrap().contains("no report"),
        "{task}"
    );
    hub.launched().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_builder_quiet_for_thirty_minutes_is_stopped() {
    let hub = TestHub::start().await;
    let (id, _builder) = hub.built_spec().await;
    let now = flywheel_hub::telemetry::now_ms();
    hub.hub.spec_build_tick_at(now + 29 * 60_000);
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "building");
    hub.hub.spec_build_tick_at(now + 31 * 60_000);
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "stopped", "{task}");
    assert!(
        task["reason"]
            .as_str()
            .unwrap()
            .contains("quiet for 30 minutes"),
        "{task}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_withdraw_removes_the_unlanded_task_files_and_starts_nothing() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let work = Work::new(hub.dir.path());
    assert_eq!(work.files().len(), 2);
    let (_, _) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "cannot"}),
        )
        .await;
    hub.wait_task(&id, 0, "stopped").await;
    let view = hub
        .post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    assert_eq!(view["tasks"][0]["state"], "withdrawn", "{view}");
    assert_eq!(view["tasks"][1]["state"], "withdrawn");
    assert!(work.files().is_empty(), "{:?}", work.files());
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 1);
    assert_eq!(hub.get("/api/holds?kind=spec").await["count"], 0);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_actuals_show_sessions_minutes_and_cost_and_feed_the_history() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    hub.hook(
        &builder,
        "statusline",
        json!({"cost": {"total_cost_usd": 1.25}}),
    )
    .await;
    hub.hook(
        &reviewer,
        "statusline",
        json!({"cost": {"total_cost_usd": 0.5}}),
    )
    .await;
    hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    hub.wait_task(&id, 0, "landed").await;
    let mid = hub.view(&id).await;
    assert_eq!(mid["built"], Value::Null, "{mid}");
    hub.fresh();
    let builder2 = hub.launched().await;
    let reviewer2 = hub.builder_done(&id, 1, &builder2).await;
    hub.hook(
        &builder2,
        "statusline",
        json!({"cost": {"total_cost_usd": 2.0}}),
    )
    .await;
    hub.review(&id, 1, &reviewer2, "READY", json!({})).await;
    hub.wait_task(&id, 1, "landed").await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let view = loop {
        let view = hub.view(&id).await;
        if view["built"].is_object() {
            break view;
        }
        assert!(Instant::now() < deadline, "never built: {view}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let built = &view["built"];
    assert_eq!(built["sessions"], 4, "{built}");
    let spec = &view["spec"];
    let (approved, landed) = (
        spec["approved_at"].as_i64().unwrap(),
        spec["landed_at"].as_i64().unwrap(),
    );
    assert_eq!(
        built["minutes"].as_i64().unwrap(),
        (landed - approved + 30_000) / 60_000
    );
    let cost = built["cost_usd"].as_f64().unwrap();
    assert!((cost - 3.75).abs() < 1e-9, "{built}");
    assert_eq!(view["draft"]["body"]["estimate"]["sessions"], 4);
    assert_eq!(built["manual"][0]["id"], "C3");
    assert_eq!(built["manual"][0]["how"], "click it");
    let list = hub.get("/api/specs").await;
    assert_eq!(list[0]["built"], true);
    assert_eq!(view["history"]["size"], "S");
    assert_eq!(view["history"]["landed"], 1, "{view}");
    hub.hub.spec_build_next(&id).unwrap();
    assert_eq!(hub.builders().await.len(), 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_keeps_a_landing_going_and_starts_the_next_builder() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let _reviewer = hub.builder_done(&id, 0, &builder).await;
    let before = hub.view(&id).await;
    assert_eq!(before["tasks"][0]["state"], "in_review");
    let hub = hub.restart().await;
    hub.lands_with(&format!(
        "echo \"$@\" > '{}/landed.txt'",
        hub.dir.path().display()
    ));
    hub.hub.spec_builds_resume();
    let after = hub.view(&id).await;
    assert_eq!(after["tasks"][0]["state"], "in_review", "{after}");
    assert_eq!(
        after["tasks"][0]["reviewer"]["id"],
        before["tasks"][0]["reviewer"]["id"]
    );
    assert_eq!(after["tasks"][0]["branch"], before["tasks"][0]["branch"]);
    assert_eq!(after["tasks"][1]["state"], "pending");
    let rid = after["tasks"][0]["reviewer"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.fresh();
    hub.post(&format!("/api/sessions/{rid}/relaunch"), json!({}))
        .await;
    let reviewer = hub.launched().await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "landed").await;
    assert!(hub.landed().is_some());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_redrives_a_landing_the_restart_cut_short() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let _ = hub.builder_done(&id, 0, &builder).await;
    let task = hub.view(&id).await["tasks"][0].clone();
    let dir = hub.shutdown().await;
    SpecStore::new(&dir.path().join("state"))
        .move_task(
            &id,
            "built-m1",
            &[TaskState::Review],
            TaskState::Landing,
            None,
            1,
        )
        .unwrap();
    let hub = TestHub::start_in(dir, false).await;
    assert_eq!(hub.landed(), None);
    hub.lands_with(&format!(
        "echo \"$@\" > '{}/landed.txt'",
        hub.dir.path().display()
    ));
    hub.fresh();
    hub.hub.spec_builds_resume();
    let landed = hub.wait_task(&id, 0, "landed").await;
    assert_eq!(
        hub.landed().as_deref(),
        Some(format!("land {} --task built-m1", task["branch"].as_str().unwrap()).as_str())
    );
    assert_eq!(landed["state"], "landed");
    hub.wait_task(&id, 1, "building").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_builder_or_reviewer_that_no_longer_exists_counts_as_stopped() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.view(&id).await["tasks"][0]["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.hub.remove_session(&sid).unwrap();
    let hub = hub.restart().await;
    hub.hub.spec_builds_resume();
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "stopped", "{task}");
    let reason = task["reason"].as_str().unwrap();
    assert!(reason.contains("no longer exists"), "{reason}");
    hub.hub.set_spec_work(Arc::new(Work::new(hub.dir.path())));
    hub.fresh();
    hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    let builder2 = hub.launched().await;
    let _ = builder;
    let reviewer = hub.builder_done(&id, 0, &builder2).await;
    let _ = reviewer;
    let rid = hub.view(&id).await["tasks"][0]["reviewer"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.hub.remove_session(&rid).unwrap();
    hub.hub.spec_builds_resume();
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "stopped", "{task}");
    assert!(
        task["reason"].as_str().unwrap().contains("reviewer"),
        "{task}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_start_request_whose_holder_is_gone_counts_as_stopped() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "starting");
    hub.hub.remove_session(&spec_session).unwrap();
    hub.hub.spec_builds_resume();
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "stopped", "{task}");
    let reason = task["reason"].as_str().unwrap();
    assert!(reason.contains("start request is gone"), "{reason}");
    set_policy(&hub, flywheel_hub::state::StartPolicy::Allowed);
    hub.fresh();
    let view = hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    hub.launched().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_only_the_builder_the_hub_started_can_report() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, spec_agent) = hub.ready_named("built", built_draft()).await;
    hub.lands_with("true");
    hub.fresh();
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    let builder = hub.launched().await;
    let report = json!({"status": "done", "summary": "done it"});
    let (failed, said) = hub.tool(&spec_agent, "build_report", report.clone()).await;
    assert!(
        failed && said.contains("not the builder the hub started"),
        "{said}"
    );
    let _ = spec_session;
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "building");
    let sid = hub.view(&id).await["tasks"][0]["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.commit_work(&sid).await;
    hub.fresh();
    let (failed, said) = hub.tool(&builder, "build_report", report.clone()).await;
    assert!(!failed, "{said}");
    let reviewer = hub.launched().await;
    hub.wait_task(&id, 0, "in_review").await;
    let (failed, said) = hub.tool(&builder, "build_report", report.clone()).await;
    assert!(failed && said.contains("reports once"), "{said}");
    let (failed, said) = hub.tool(&reviewer, "build_report", report).await;
    assert!(failed && said.contains("record_review"), "{said}");
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "maybe", "summary": "x"}),
        )
        .await;
    assert!(failed && said.contains("done or blocked"), "{said}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_a_label_cannot_link_a_session_to_a_task() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "starting");
    let workspace = hub.get("/api/workspaces").await["workspaces"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let ask = |label: &str| flywheel_hub::CreateSession {
        workspace_id: workspace.clone(),
        repo: Some(hub.repo.clone()),
        name: Some("other".into()),
        kind: flywheel_hub::agent::SessionKind::Claude,
        opened_by: Some(spec_session.clone()),
        labels: [(label.to_owned(), format!("{id}/built-m1"))].into(),
        ..Default::default()
    };
    let hard = hub.hub.open_session(ask("fw.spec_task"));
    assert!(hard.is_err(), "fw.* labels are the hub's");
    hub.hub.open_session(ask("spec.task")).unwrap();
    let record = hub.get(&format!("/api/sessions/{spec_session}")).await;
    let requests = record["start_requests"].as_array().unwrap();
    let other = requests
        .iter()
        .find(|r| r["labels"]["spec.task"].is_string())
        .expect("the other request is held");
    hub.hub
        .approve_start(&spec_session, other["id"].as_str().unwrap(), None, None)
        .unwrap();
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "starting", "{task}");
    assert_eq!(task["session"], Value::Null);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_two_clients_acting_at_once_yield_one_effect_and_one_refusal() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_named("built", built_draft()).await;
    hub.lands_with("true");
    hub.fresh();
    let results: Vec<Result<Value, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| {
                    hub.hub
                        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(
        results.iter().filter(|r| r.is_ok()).count(),
        1,
        "{results:?}"
    );
    let refusal = results.iter().find_map(|r| r.as_ref().err()).unwrap();
    assert!(refusal.contains("approved already"), "{refusal}");
    let builder = hub.launched().await;
    assert_eq!(hub.builders().await.len(), 1);
    assert_eq!(Work::new(hub.dir.path()).files().len(), 2);
    let (status, said) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/reopen"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert!(
        said["error"]
            .as_str()
            .unwrap_or_default()
            .contains("a builder"),
        "{said}"
    );
    let (_, _) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "no"}),
        )
        .await;
    hub.wait_task(&id, 0, "stopped").await;
    hub.fresh();
    let path = format!("/api/specs/{id}/retry");
    let (a, b) = tokio::join!(
        hub.call(reqwest::Method::POST, &path, Some(json!({}))),
        hub.call(reqwest::Method::POST, &path, Some(json!({}))),
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "{a:?} {b:?}"
    );
    hub.launched().await;
    assert_eq!(hub.builders().await.len(), 2, "one fresh builder, not two");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_one_builder_per_spec_and_each_approved_spec_runs_its_own() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (a, _, _) = hub.ready_named("alpha", built_draft()).await;
    let (b, _, _) = hub.ready_named("beta", built_draft()).await;
    hub.lands_with("true");
    let work = Work::new(hub.dir.path());
    hub.hub.spec_approve(&a, Some(2), &work).unwrap();
    hub.hub.spec_approve(&b, Some(2), &work).unwrap();
    for _ in 0..3 {
        hub.hub.spec_build_next(&a).unwrap();
        hub.hub.spec_build_next(&b).unwrap();
    }
    let builders = hub.builders().await;
    assert_eq!(builders.len(), 2, "{builders:?}");
    let labels: Vec<&str> = builders
        .iter()
        .map(|s| s["labels"]["fw.spec_task"].as_str().unwrap())
        .collect();
    assert!(
        labels.contains(&format!("{a}/alpha-m1").as_str()),
        "{labels:?}"
    );
    assert!(
        labels.contains(&format!("{b}/beta-m1").as_str()),
        "{labels:?}"
    );
    assert_eq!(hub.view(&a).await["tasks"][1]["state"], "pending");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_refuses_a_check_the_loader_would_reject_naming_the_criterion() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_named("built", built_draft()).await;
    let mut work = Work::new(hub.dir.path());
    work.reject = vec!["cargo test two".into()];
    let err = hub
        .hub
        .spec_approve(&id, Some(2), &work)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("criterion C2") && err.contains("nothing was approved"),
        "{err}"
    );
    assert!(work.files().is_empty());
    assert!(!hub.dir.path().join("specs").exists(), "nothing exported");
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_a_builder_start_does_not_need_the_specs_session() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    hub.hub.remove_session(&spec_session).unwrap();
    hub.fresh();
    let view = hub
        .hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    hub.launched().await;
    assert_eq!(model_of(&hub.args()), Some("sonnet"));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_review_land_a_commit_after_the_review_lands_nothing() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_file(&sid, "later.txt").await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "stopped").await;
    let reason = task["reason"].as_str().unwrap();
    assert!(reason.contains("moved since the review"), "{reason}");
    assert_eq!(hub.landed(), None, "nothing landed");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_review_land_a_worktree_off_its_branch_is_refused_at_the_report() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_work(&sid).await;
    let record = hub.get(&format!("/api/sessions/{sid}")).await;
    let cwd = PathBuf::from(record["cwd"].as_str().unwrap());
    git(&cwd, &["checkout", "-q", "--detach"]);
    git(&cwd, &["commit", "-q", "--allow-empty", "-m", "off branch"]);
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "done"}),
        )
        .await;
    assert!(failed && said.contains("not on its branch"), "{said}");
    assert_eq!(hub.landed(), None);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_a_ready_from_another_session_or_for_another_head_lands_nothing() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let task = hub.view(&id).await["tasks"][0].clone();
    let (_, said) = hub
        .tool(
            &builder,
            "record_review",
            json!({"base": task["base"], "head": task["head"], "verdict": "READY",
                   "findings": {}}),
        )
        .await;
    let _ = said;
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "in_review");
    assert_eq!(hub.landed(), None);
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_file(&sid, "later.txt").await;
    let record = hub.get(&format!("/api/sessions/{sid}")).await;
    let cwd = PathBuf::from(record["cwd"].as_str().unwrap());
    let tip = String::from_utf8(
        std::process::Command::new("git")
            .arg("-C")
            .arg(&cwd)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let _ = hub
        .tool(
            &reviewer,
            "record_review",
            json!({"base": task["base"], "head": tip.trim(), "verdict": "READY",
                   "findings": {}}),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "in_review");
    assert_eq!(hub.landed(), None);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_landing_that_finished_before_the_restart_reads_landed() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let _ = hub.builder_done(&id, 0, &builder).await;
    let task = hub.view(&id).await["tasks"][0].clone();
    git(
        &hub.repo,
        &["merge", "-q", "--ff-only", task["branch"].as_str().unwrap()],
    );
    SpecStore::new(&hub.dir.path().join("state"))
        .move_task(
            &id,
            "built-m1",
            &[TaskState::Review],
            TaskState::Landing,
            None,
            1,
        )
        .unwrap();
    let hub = hub.restart().await;
    hub.lands_with("echo 'task claim is held' >&2; exit 1");
    hub.fresh();
    hub.hub.spec_builds_resume();
    hub.wait_task(&id, 0, "landed").await;
    hub.wait_task(&id, 1, "building").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_failed_land_of_a_branch_that_did_land_reads_landed() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    hub.lands_with(&format!(
        "git -C '{}' merge -q --ff-only \"$2\"; exit 1",
        hub.repo.display()
    ));
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "landed").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_review_recorded_before_the_crash_is_acted_on() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    hub.hub.kill_session(&sid).unwrap();
    let (failed, said) = hub
        .review(&id, 0, &reviewer, "NOT_READY", json!({"high": 1}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "stopped").await;
    let store = SpecStore::new(&hub.dir.path().join("state"));
    forge_task_state(
        &hub.dir.path().join("state"),
        &id,
        "built-m1",
        TaskState::Review,
    );
    assert_eq!(store.tasks(&id).unwrap()[0].state, TaskState::Review);
    assert!(store.tasks(&id).unwrap()[0].review_id.is_some());
    hub.hub.spec_builds_resume();
    let task = hub.wait_task(&id, 0, "stopped").await;
    assert!(
        task["reason"].as_str().unwrap().contains("not READY"),
        "{task}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_retry_clears_the_old_builder_from_the_task() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let old = hub.builder_of(&id, 0).await;
    let (failed, _) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "cannot"}),
        )
        .await;
    assert!(!failed);
    hub.wait_task(&id, 0, "stopped").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let view = hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    let task = &view["tasks"][0];
    assert_ne!(task["state"], "building", "{view}");
    assert!(
        task["session"].is_null() || task["session"]["id"] != json!(old),
        "{task}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_a_plan_failure_that_is_not_a_check_names_no_criterion() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_named("built", built_draft()).await;
    let work = Work::new(hub.dir.path());
    let phase = hub.dir.path().join("tasks/active/p");
    std::fs::create_dir_all(&phase).unwrap();
    std::fs::write(phase.join("built-m1.json"), "{}").unwrap();
    let err = hub
        .hub
        .spec_approve(&id, Some(2), &work)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("already defined") && !err.contains("criterion C1"),
        "{err}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_tick_while_the_reviewer_starts_waits_then_starts_a_lost_one_again() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let _ = hub.builder_done(&id, 0, &builder).await;
    let store = SpecStore::new(&hub.dir.path().join("state"));
    rusqlite::Connection::open(
        hub.dir
            .path()
            .join("state")
            .join(flywheel_hub::specs::SPECS_FILE),
    )
    .unwrap()
    .execute(
        "UPDATE spec_tasks SET reviewer_id = NULL WHERE spec_id = ?1 AND task_id = 'built-m1'",
        rusqlite::params![id],
    )
    .unwrap();
    assert!(
        store
            .set_start(
                &id,
                "built-m1",
                TaskState::Review,
                Some("reviewer:in-flight")
            )
            .unwrap()
    );
    let now = flywheel_hub::telemetry::now_ms();
    hub.fresh();
    hub.hub.spec_build_tick_at(now);
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "in_review");
    assert!(!hub.dir.path().join("claude.args").exists());
    hub.hub.spec_build_tick_at(now + 120_000);
    hub.launched().await;
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "in_review", "{task}");
    assert!(task["reviewer"]["id"].is_string(), "{task}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_limits_a_gone_spec_session_under_ask_names_the_value_hub_toml_accepts() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    hub.hub.remove_session(&spec_session).unwrap();
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "stopped", "{task}");
    let reason = task["reason"].as_str().unwrap();
    assert!(
        reason.contains("no one can be asked") && reason.contains("agent_starts.policy to allowed"),
        "{reason}"
    );
    set_policy(&hub, flywheel_hub::state::StartPolicy::Allowed);
    hub.fresh();
    let view = hub.post(&format!("/api/specs/{id}/retry"), json!({})).await;
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_land_refused_for_a_held_claim_stays_landing_and_lands_later() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let attempts = hub.dir.path().join("land-attempts");
    hub.lands_with(&format!(
        "echo x >> '{}'; echo 'the task claim for built-m1 is held by worker w1' >&2; exit 1",
        attempts.display()
    ));
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    let now = flywheel_hub::telemetry::now_ms();
    support::eventually_async("a second refused land attempt", support::WAIT, async || {
        hub.hub.spec_build_tick_at(now);
        let tried = std::fs::read_to_string(&attempts)
            .unwrap_or_default()
            .lines()
            .count();
        (tried >= 2).then_some(())
    })
    .await;
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "landing");
    hub.lands_with(&format!(
        "echo \"$@\" > '{}/landed.txt'",
        hub.dir.path().display()
    ));
    support::eventually_async("the task to land", support::WAIT, async || {
        hub.hub.spec_build_tick_at(now + 10_000);
        let task = hub.view(&id).await["tasks"][0].clone();
        if task["state"] == "landed" {
            Ok(())
        } else {
            Err(task.to_string())
        }
    })
    .await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_stops_a_claim_held_for_hours_stops_the_task() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    hub.lands_with("echo 'the task claim for built-m1 is held by worker w1' >&2; exit 1");
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, _) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed);
    hub.wait_task(&id, 0, "landing").await;
    SpecStore::new(&hub.dir.path().join("state"))
        .move_task(
            &id,
            "built-m1",
            &[TaskState::Landing],
            TaskState::Landing,
            None,
            1,
        )
        .unwrap();
    let task = support::eventually_async("the task to stop", support::WAIT, async || {
        hub.hub
            .spec_build_tick_at(flywheel_hub::telemetry::now_ms());
        let task = hub.view(&id).await["tasks"][0].clone();
        if task["state"] == "stopped" {
            Ok(task)
        } else {
            Err(task.to_string())
        }
    })
    .await;
    assert!(
        task["reason"].as_str().unwrap().contains("held by"),
        "{task}"
    );
    hub.shutdown().await;
}

fn approve_under_ticks(hub: &TestHub, from: &str, pending: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let stop = Arc::new(AtomicBool::new(false));
    let ticker = {
        let hub = Arc::clone(&hub.hub);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                hub.spec_build_tick_at(flywheel_hub::telemetry::now_ms());
            }
        })
    };
    let started = hub.hub.approve_start(from, pending, None, None);
    stop.store(true, Ordering::Relaxed);
    ticker.join().unwrap();
    started.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_builder_approved_under_ask_is_not_stopped_while_it_starts() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "starting");
    let record = hub.get(&format!("/api/sessions/{spec_session}")).await;
    let pending = record["start_requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    approve_under_ticks(&hub, &spec_session, &pending);
    let task = hub.wait_task(&id, 0, "building").await;
    assert!(task["session"]["id"].is_string(), "{task}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_a_reviewer_approved_minutes_later_is_not_stopped_while_it_starts() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_work(&sid).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "built it"}),
        )
        .await;
    assert!(!failed, "{said}");
    let task = hub.wait_task(&id, 0, "in_review").await;
    assert_eq!(task["state"], "in_review", "{task}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while !hub.view(&id).await["tasks"][0]["reason"]
        .as_str()
        .is_some_and(|r| r.contains("waiting for you to allow"))
    {
        assert!(
            Instant::now() < deadline,
            "the reviewer's start never waited"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    SpecStore::new(&hub.dir.path().join("state"))
        .move_task(
            &id,
            "built-m1",
            &[TaskState::Review],
            TaskState::Review,
            None,
            1,
        )
        .unwrap();
    let spec_session = hub.view(&id).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let record = hub.get(&format!("/api/sessions/{spec_session}")).await;
    let pending = record["start_requests"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.fresh();
    approve_under_ticks(&hub, &spec_session, &pending);
    let reviewer = hub.launched().await;
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "in_review", "{task}");
    assert!(task["reviewer"]["id"].is_string(), "{task}");
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "landed").await;
    hub.shutdown().await;
}

struct Ticker {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Ticker {
    fn start(hub: &TestHub) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let hub = Arc::clone(&hub.hub);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    hub.spec_build_tick_at(flywheel_hub::telemetry::now_ms());
                }
            })
        };
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl TestHub {
    async fn all_tasks(&self, id: &str, state: &str) {
        let view = self.view(id).await;
        let tasks = view["tasks"].as_array().unwrap();
        assert!(!tasks.is_empty(), "{view}");
        for t in tasks {
            assert_eq!(t["state"], state, "{view}");
        }
    }

    async fn first_request(&self, session: &str) -> Option<String> {
        self.get(&format!("/api/sessions/{session}")).await["start_requests"][0]["id"]
            .as_str()
            .map(str::to_owned)
    }

    async fn request_named(&self, session: &str, prefix: &str) -> String {
        let record = self.get(&format!("/api/sessions/{session}")).await;
        record["start_requests"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"].as_str().is_some_and(|n| n.starts_with(prefix)))
            .unwrap_or_else(|| panic!("no request named {prefix}: {record}"))["id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn nothing_runs(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let sessions = self.get("/api/sessions").await;
            let running: Vec<&Value> = sessions["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| {
                    let name = s["name"].as_str().unwrap_or_default();
                    (name.starts_with("build-") || name.starts_with("review-"))
                        && s["state"] == "running"
                })
                .collect();
            if running.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "still running: {}",
                running
                    .iter()
                    .map(|s| s["name"].to_string())
                    .collect::<String>()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_stops_a_running_builder_and_keeps_its_worktree() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let cwd = PathBuf::from(
        hub.get(&format!("/api/sessions/{sid}")).await["cwd"]
            .as_str()
            .unwrap(),
    );
    let work = Work::new(hub.dir.path());
    assert_eq!(work.files().len(), 2);
    let builders = hub.builders().await;
    assert!(
        builders.iter().any(|b| b["id"] == sid.as_str()),
        "{builders:?}"
    );
    let view = {
        let _ticking = Ticker::start(&hub);
        hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
            .await
    };
    assert_eq!(view["spec"]["state"], "withdrawn", "{view}");
    hub.all_tasks(&id, "withdrawn").await;
    let list = hub.get("/api/specs").await;
    assert_eq!(list[0]["state"], "withdrawn", "{list}");
    assert_eq!(hub.get("/api/holds?kind=spec").await["count"], 0);
    hub.nothing_runs().await;
    assert!(cwd.exists(), "worktree kept");
    assert!(work.files().is_empty(), "{:?}", work.files());
    hub.hub.spec_build_next(&id).unwrap();
    hub.hub
        .spec_build_tick_at(flywheel_hub::telemetry::now_ms());
    let builders = hub.builders().await;
    assert!(
        builders.iter().all(|b| b["id"] == sid.as_str()),
        "{builders:?}"
    );
    hub.all_tasks(&id, "withdrawn").await;
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "built"}),
        )
        .await;
    assert!(failed || said.is_empty(), "{said}");
    hub.all_tasks(&id, "withdrawn").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_stops_a_reviewer_and_keeps_what_landed() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    hub.fresh();
    let (_, _) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    hub.wait_task(&id, 0, "landed").await;
    let builder2 = hub.launched().await;
    let reviewer2 = hub.builder_done(&id, 1, &builder2).await;
    hub.wait_task(&id, 1, "in_review").await;
    {
        let _ticking = Ticker::start(&hub);
        hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
            .await;
    }
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "withdrawn", "{view}");
    assert_eq!(view["tasks"][0]["state"], "landed", "{view}");
    assert_eq!(view["tasks"][1]["state"], "withdrawn", "{view}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let task = hub.view(&id).await["tasks"][1].clone();
        if task["session"]["live"] == false && task["reviewer"]["live"] == false {
            break;
        }
        assert!(Instant::now() < deadline, "still running: {task}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = hub.review(&id, 1, &reviewer2, "READY", json!({})).await;
    hub.all_tasks_at(&id, 1, "withdrawn").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_during_a_landing_is_refused_and_the_landing_finishes() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    hub.lands_with(&format!(
        "sleep 3; echo \"$@\" > '{}/landed.txt'",
        hub.dir.path().display()
    ));
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "landing").await;
    let (status, said) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/withdraw"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert!(
        said["error"].as_str().unwrap().contains("landing"),
        "{said}"
    );
    hub.wait_task(&id, 0, "landed").await;
    hub.wait_task(&id, 1, "building").await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "approved");
    assert!(hub.landed().is_some());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_under_ask_drops_the_waiting_start() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.all_tasks_at(&id, 0, "starting").await;
    let pending = hub.first_request(&session).await.expect("a start waits");
    {
        let _ticking = Ticker::start(&hub);
        hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
            .await;
    }
    hub.all_tasks(&id, "withdrawn").await;
    assert_eq!(hub.first_request(&session).await, None);
    assert!(
        hub.hub
            .approve_start(&session, &pending, None, None)
            .is_err()
    );
    assert!(Work::new(hub.dir.path()).files().is_empty());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_a_start_made_as_the_spec_is_withdrawn_is_hung_up() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    let pending = hub.first_request(&session).await.expect("a start waits");
    let gate = Arc::new(std::sync::Barrier::new(2));
    let approve = {
        let (hub, gate, session) = (Arc::clone(&hub.hub), Arc::clone(&gate), session.clone());
        std::thread::spawn(move || {
            gate.wait();
            let _ = hub.approve_start(&session, &pending, None, None);
        })
    };
    let withdraw = {
        let (hub, gate, id) = (Arc::clone(&hub.hub), Arc::clone(&gate), id.clone());
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_withdraw(&id)
        })
    };
    approve.join().unwrap();
    withdraw.join().unwrap().unwrap();
    hub.all_tasks(&id, "withdrawn").await;
    hub.nothing_runs().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_and_retry_at_once_leave_one_state() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let (_, _) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "no"}),
        )
        .await;
    hub.wait_task(&id, 0, "stopped").await;
    hub.hub.kill_session(&hub.builder_of(&id, 0).await).unwrap();
    hub.fresh();
    let retry = format!("/api/specs/{id}/retry");
    let withdraw = format!("/api/specs/{id}/withdraw");
    let (a, b) = tokio::join!(
        hub.call(reqwest::Method::POST, &retry, Some(json!({}))),
        hub.call(reqwest::Method::POST, &withdraw, Some(json!({}))),
    );
    assert_eq!(b.0, StatusCode::OK, "{a:?} {b:?}");
    assert!(
        a.0 == StatusCode::OK || a.0 == StatusCode::CONFLICT,
        "{a:?}"
    );
    hub.all_tasks(&id, "withdrawn").await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "withdrawn");
    hub.nothing_runs().await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_a_withdrawn_spec_takes_nothing_more() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, agent) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    for verb in ["withdraw", "reopen", "resume", "retry", "submit"] {
        let (status, said) = hub
            .call(
                reqwest::Method::POST,
                &format!("/api/specs/{id}/{verb}"),
                None,
            )
            .await;
        assert!(status.is_client_error(), "{verb}: {status} {said}");
    }
    let (status, said) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/withdraw"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert!(
        said["error"].as_str().unwrap().contains("withdrawn"),
        "{said}"
    );
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": staged_draft() }))
        .await;
    assert!(failed && said.contains("withdrawn"), "{said}");
    assert!(
        hub.hub
            .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
            .is_err()
    );
    assert_eq!(hub.view(&id).await["spec"]["state"], "withdrawn");
    let _ = session;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_reopen_returns_to_the_session_and_approving_again_rewrites_both() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, agent) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let work = Work::new(hub.dir.path());
    hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    let export = PathBuf::from(hub.view(&id).await["spec"]["export_path"].as_str().unwrap());
    assert!(export.exists());
    assert_eq!(work.files().len(), 4);
    let pending = hub.first_request(&session).await.expect("a start waits");
    let view = {
        let _ticking = Ticker::start(&hub);
        hub.post(&format!("/api/specs/{id}/reopen"), json!({}))
            .await
    };
    assert_eq!(view["spec"]["state"], "writing", "{view}");
    assert_eq!(view["tasks"], json!([]), "{view}");
    assert_eq!(view["spec"]["export_path"], Value::Null);
    assert!(!export.exists(), "the export is removed");
    assert!(work.files().is_empty(), "{:?}", work.files());
    assert_eq!(hub.first_request(&session).await, None);
    assert!(
        hub.hub
            .approve_start(&session, &pending, None, None)
            .is_err()
    );
    assert!(hub.builders().await.is_empty());
    assert!(
        view["delivery"]["delivered"] == "sent" || view["delivery"]["delivered"] == "queued",
        "{view}"
    );
    support::told(&hub, &session, &["reopened"]).await;
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": staged_draft() }))
        .await;
    assert!(!failed, "{said}");
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    let view = hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    assert_eq!(view["tasks"][0]["state"], "starting", "{view}");
    assert_eq!(work.files().len(), 4);
    assert!(Path::new(view["spec"]["export_path"].as_str().unwrap()).exists());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_reopen_is_refused_once_a_builder_started() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let work = Work::new(hub.dir.path());
    let reopen = format!("/api/specs/{id}/reopen");
    let (status, said) = hub.call(reqwest::Method::POST, &reopen, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert!(
        said["error"].as_str().unwrap().contains("builder"),
        "{said}"
    );
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    assert_eq!(view["tasks"][0]["state"], "building", "{view}");
    assert_eq!(work.files().len(), 2);
    let (_, _) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "no"}),
        )
        .await;
    hub.wait_task(&id, 0, "stopped").await;
    let (status, said) = hub.call(reqwest::Method::POST, &reopen, None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    assert_eq!(hub.view(&id).await["spec"]["state"], "approved");
    assert_eq!(work.files().len(), 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_reopen_after_a_refused_start_is_allowed() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Off);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.all_tasks_at(&id, 0, "stopped").await;
    let view = hub
        .post(&format!("/api/specs/{id}/reopen"), json!({}))
        .await;
    assert_eq!(view["spec"]["state"], "writing", "{view}");
    assert!(Work::new(hub.dir.path()).files().is_empty());
    hub.shutdown().await;
}

fn forge_task_state(state_dir: &Path, spec: &str, task: &str, to: TaskState) {
    forge_task_row(state_dir, spec, task, &format!("state = '{}'", to.as_str()));
}

fn forge_task_row(state_dir: &Path, spec: &str, task: &str, sets: &str) {
    let db = rusqlite::Connection::open(state_dir.join(flywheel_hub::specs::SPECS_FILE)).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    let trigger: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = 'spec_task_state_moves'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    db.execute_batch("DROP TRIGGER spec_task_state_moves")
        .unwrap();
    db.execute(
        &format!("UPDATE spec_tasks SET {sets} WHERE spec_id = ?1 AND task_id = ?2"),
        rusqlite::params![spec, task],
    )
    .unwrap();
    db.execute_batch(&trigger).unwrap();
}

#[test]
fn withdraw_reopen_a_stale_stop_keeps_the_start_of_a_task_that_moved_on() {
    use flywheel_hub::specs::build::PlannedTask;
    let dir = tempfile::tempdir().unwrap();
    let store = SpecStore::new(dir.path());
    let task = PlannedTask {
        id: "t1".into(),
        milestone: "M1".into(),
        part: None,
        goal: "g".into(),
        notes: String::new(),
        checks: Vec::new(),
        prerequisites: Vec::new(),
    };
    store.set_tasks("s", &[(task, "p".into())], 1).unwrap();
    assert!(
        store
            .move_task(
                "s",
                "t1",
                &[TaskState::Pending],
                TaskState::Building,
                None,
                1
            )
            .unwrap()
    );
    assert!(
        store
            .set_start("s", "t1", TaskState::Building, Some("builder:abc"))
            .unwrap()
    );
    assert!(
        !store
            .stop_task("s", "t1", &[TaskState::Starting], (None, None), "gone", 2)
            .unwrap()
    );
    assert!(store.task_of_start("builder:abc").unwrap().is_some());
    assert!(
        !store
            .stop_task(
                "s",
                "t1",
                &[TaskState::Building],
                (Some("builder:zzz"), None),
                "gone",
                2
            )
            .unwrap()
    );
    assert!(store.task_of_start("builder:abc").unwrap().is_some());
    assert!(
        store
            .stop_task(
                "s",
                "t1",
                &[TaskState::Building],
                (Some("builder:abc"), None),
                "gone",
                2
            )
            .unwrap()
    );
    assert!(store.task_of_start("builder:abc").unwrap().is_none());
}

impl TestHub {
    async fn all_tasks_at(&self, id: &str, at: usize, state: &str) {
        let view = self.view(id).await;
        assert_eq!(view["tasks"][at]["state"], state, "{view}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_a_withdrawn_spec_stays_withdrawn_across_a_restart() {
    let hub = TestHub::start().await;
    let (id, _) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    let hub = hub.restart().await;
    hub.hub.spec_builds_resume();
    hub.hub.spec_build_next(&id).unwrap();
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "withdrawn", "{view}");
    hub.all_tasks(&id, "withdrawn").await;
    assert_eq!(hub.get("/api/specs").await[0]["state"], "withdrawn");
    assert!(
        hub.builders().await.iter().all(|b| b["id"] == sid.as_str()),
        "nothing new started"
    );
    assert_eq!(hub.get("/api/holds?kind=spec").await["count"], 0);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_withdraw_drops_a_reviewers_start_that_waits() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let spec_session = hub.view(&id).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_work(&sid).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "built it"}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "in_review").await;
    let deadline = Instant::now() + Duration::from_secs(30);
    let pending = loop {
        if let Some(pending) = hub.first_request(&spec_session).await {
            break pending;
        }
        assert!(Instant::now() < deadline, "the reviewer's start waits");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    {
        let _ticking = Ticker::start(&hub);
        hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
            .await;
    }
    hub.all_tasks(&id, "withdrawn").await;
    assert_eq!(hub.first_request(&spec_session).await, None);
    assert!(
        hub.hub
            .approve_start(&spec_session, &pending, None, None)
            .is_err()
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_a_withdraw_between_the_report_and_the_reviewers_start_leaves_no_request() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let spec_session = hub.view(&id).await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sid = hub.builder_of(&id, 0).await;
    hub.commit_work(&sid).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let path = format!("/api/specs/{id}/withdraw");
    let (reported, withdrawn) = tokio::join!(
        hub.tool(
            &builder,
            "build_report",
            json!({"status": "done", "summary": "built it"}),
        ),
        hub.call(reqwest::Method::POST, &path, Some(json!({}))),
    );
    let _ = reported;
    assert_eq!(withdrawn.0, StatusCode::OK, "{withdrawn:?}");
    hub.all_tasks(&id, "withdrawn").await;
    assert_eq!(hub.first_request(&spec_session).await, None);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_reopen_and_the_approval_of_the_first_start_at_once_leave_one_state() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _) = hub.ready_spec(staged_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    let work = Work::new(hub.dir.path());
    hub.hub.spec_approve(&id, Some(4), &work).unwrap();
    let pending = hub.first_request(&session).await.expect("a start waits");
    let gate = Arc::new(std::sync::Barrier::new(2));
    let approve = {
        let (hub, gate, session) = (Arc::clone(&hub.hub), Arc::clone(&gate), session.clone());
        std::thread::spawn(move || {
            gate.wait();
            hub.approve_start(&session, &pending, None, None).is_ok()
        })
    };
    let reopen = {
        let (hub, gate, id) = (Arc::clone(&hub.hub), Arc::clone(&gate), id.clone());
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_reopen(&id).is_ok()
        })
    };
    let (approved, reopened) = (approve.join().unwrap(), reopen.join().unwrap());
    assert!(
        approved != reopened,
        "approved {approved}, reopened {reopened}"
    );
    let view = hub.view(&id).await;
    if reopened {
        assert_eq!(view["spec"]["state"], "writing", "{view}");
        hub.nothing_runs().await;
        let (failed, _) = hub
            .tool(
                &hub.launched().await,
                "spec_draft",
                json!({ "draft": staged_draft() }),
            )
            .await;
        assert!(!failed);
        hub.hub.spec_approve(&id, Some(4), &work).unwrap();
        let again = hub.request_named(&session, "build-").await;
        hub.hub.approve_start(&session, &again, None, None).unwrap();
        hub.wait_task(&id, 0, "building").await;
    } else {
        assert_eq!(view["spec"]["state"], "approved", "{view}");
        assert_eq!(view["tasks"][0]["state"], "building", "{view}");
        assert!(view["tasks"][0]["session"]["id"].is_string(), "{view}");
        assert_eq!(view["reopenable"], false);
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_approve_and_withdraw_at_once_leave_one_state() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.ready_spec(staged_draft()).await;
    let work = Arc::new(Work::new(hub.dir.path()));
    let gate = Arc::new(std::sync::Barrier::new(2));
    let approve = {
        let (hub, gate, id, work) = (
            Arc::clone(&hub.hub),
            Arc::clone(&gate),
            id.clone(),
            Arc::clone(&work),
        );
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_approve(&id, Some(4), work.as_ref()).is_ok()
        })
    };
    let withdraw = {
        let (hub, gate, id) = (Arc::clone(&hub.hub), Arc::clone(&gate), id.clone());
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_withdraw(&id).is_ok()
        })
    };
    let (approved, withdrawn) = (approve.join().unwrap(), withdraw.join().unwrap());
    assert!(approved);
    let view = hub.view(&id).await;
    if withdrawn {
        assert_eq!(view["spec"]["state"], "withdrawn", "{view}");
        hub.all_tasks(&id, "withdrawn").await;
        assert!(work.files().is_empty());
        hub.nothing_runs().await;
    } else {
        assert_eq!(view["spec"]["state"], "approved", "{view}");
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn withdraw_reopen_a_failed_landing_is_not_run_again_by_a_ticking_hub() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let count = hub.dir.path().join("lands.txt");
    hub.lands_with(&format!("echo x >> '{}'; exit 1", count.display()));
    {
        let _ticking = Ticker::start(&hub);
        let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
        assert!(!failed, "{said}");
        hub.wait_task(&id, 0, "stopped").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let runs = std::fs::read_to_string(&count).unwrap().lines().count();
    assert_eq!(runs, 1);
    hub.shutdown().await;
}

fn finding(kind: &str, criterion: &str, text: &str) -> Value {
    json!({"kind": kind, "criterion": criterion, "text": text, "evidence": "ran it"})
}

impl TestHub {
    async fn reviews(&self, id: &str) -> Vec<Value> {
        self.view(id).await["draft_reviews"]
            .as_array()
            .unwrap()
            .clone()
    }

    async fn wait_review(&self, id: &str, version: i64, state: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let reviews = self.reviews(id).await;
            if let Some(r) = reviews.iter().find(|r| r["version"] == version)
                && r["state"] == state
            {
                return r.clone();
            }
            assert!(
                Instant::now() < deadline,
                "review v{version} never reached {state}: {reviews:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn redraft(&self, agent: &Agent, draft: Value) {
        let (failed, said) = self
            .tool(agent, "spec_draft", json!({ "draft": draft }))
            .await;
        assert!(!failed, "{said}");
    }
}

fn running_names(sessions: &Value, prefix: &str) -> usize {
    sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| {
            s["name"].as_str().unwrap_or_default().starts_with(prefix) && s["state"] == "running"
        })
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_ready_draft_starts_one_read_only_reviewer_whose_findings_show_on_the_spec()
{
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, spec_agent, reviewer) = hub.ready_reviewed("reviewed", staged_draft()).await;
    let reviewer = reviewer.expect("the reviewer launched");
    let args = hub.args();
    assert_eq!(model_of(&args), Some("fable"), "{args:?}");
    let prompt = args.join("\n");
    assert!(prompt.contains("read-only reviewer"), "{prompt}");
    assert!(prompt.contains("cargo test one"), "{prompt}");
    let review = hub.wait_review(&id, 1, "reviewing").await;
    assert_eq!(review["superseded"], false, "{review}");
    assert_eq!(review["session"]["model"], "fable", "{review}");
    let sid = review["session"]["id"].as_str().unwrap();
    let record = hub.get(&format!("/api/sessions/{sid}")).await;
    assert_ne!(record["cwd"].as_str().unwrap(), hub.repo.to_str().unwrap());
    hub.hub
        .spec_build_tick_at(flywheel_hub::telemetry::now_ms());
    assert_eq!(
        running_names(&hub.get("/api/sessions").await, "draft-review-"),
        1
    );
    let (failed, said) = hub
        .tool(
            &spec_agent,
            "spec_review",
            json!({"verdict": "no_findings"}),
        )
        .await;
    assert!(failed && said.contains("not the draft reviewer"), "{said}");
    let (failed, said) = hub
        .tool(
            &reviewer,
            "spec_review",
            json!({"verdict": "findings", "summary": "ran the checks",
                   "findings": [
                       finding("already_passes", "C1", "cargo test one passes today"),
                       finding("manual_could_be_command", "C3", "look at it: grep it"),
                       finding("wrong_fact", "C2", "there is no such module")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["verdict"], "findings", "{review}");
    let kinds: Vec<&str> = review["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["already_passes", "manual_could_be_command", "wrong_fact"]
    );
    assert_eq!(review["findings"][0]["criterion"], "C1");
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(failed && said.contains("already"), "{said}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_findings_go_back_to_the_spec_session_twice_then_wait_on_the_operator() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, spec_agent, reviewer) = hub.ready_reviewed("sentback", staged_draft()).await;
    let found = json!({"verdict": "findings",
                       "findings": [finding("wrong_fact", "C2", "there is no such module")]});
    let mut reviewer = reviewer.unwrap();
    for version in 1..=2 {
        hub.wait_review(&id, version, "reviewing").await;
        let (failed, said) = hub.tool(&reviewer, "spec_review", found.clone()).await;
        assert!(!failed, "{said}");
        let review = hub.wait_review(&id, version, "done").await;
        assert_eq!(review["reason"], "revising", "{review}");
        let view = hub.view(&id).await;
        assert_eq!(view["spec"]["state"], "writing", "{view}");
        let refused = hub
            .hub
            .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
            .unwrap_err()
            .to_string();
        assert!(refused.contains("being revised"), "{refused}");
        support::told(&hub, &session, &["there is no such module", "spec_draft"]).await;
        hub.fresh();
        reviewer = hub
            .write_draft(&spec_agent, staged_draft())
            .await
            .expect("the revised draft's reviewer");
        let view = hub.view(&id).await;
        assert_eq!(view["spec"]["state"], "ready", "{view}");
    }
    hub.wait_review(&id, 3, "reviewing").await;
    let (failed, said) = hub.tool(&reviewer, "spec_review", found).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 3, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "ready", "{view}");
    hub.fresh();
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_findings_stay_beside_approve_when_approved_first_or_no_session_runs() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let found = json!({"verdict": "findings",
                       "findings": [finding("wrong_fact", "C2", "there is no such module")]});
    let (id, _, _, reviewer) = hub.ready_reviewed("first", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.fresh();
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    let (failed, said) = hub.tool(&reviewer, "spec_review", found.clone()).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    assert_eq!(hub.view(&id).await["spec"]["state"], "approved");
    hub.fresh();
    let (id, session, _, reviewer) = hub.ready_reviewed("gone", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.hub.kill_session(&session).unwrap();
    let (failed, said) = hub.tool(&reviewer, "spec_review", found).await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["reason"], Value::Null, "{review}");
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_no_findings_reads_as_such_and_a_malformed_report_is_refused() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _, reviewer) = hub.ready_reviewed("clean", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    for bad in [
        json!({"verdict": "maybe"}),
        json!({"verdict": "findings"}),
        json!({"verdict": "no_findings", "findings": [finding("wrong_fact", "C1", "x")]}),
        json!({"verdict": "findings", "findings": [finding("style", "C1", "x")]}),
        json!({"verdict": "findings", "findings": [finding("wrong_fact", "C99", "x")]}),
    ] {
        let (failed, said) = hub.tool(&reviewer, "spec_review", bad.clone()).await;
        assert!(failed, "{bad} was taken: {said}");
    }
    assert_eq!(hub.reviews(&id).await[0]["state"], "reviewing");
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    let review = hub.wait_review(&id, 1, "done").await;
    assert_eq!(review["verdict"], "no_findings", "{review}");
    assert_eq!(review["findings"].as_array().unwrap().len(), 0);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_newer_draft_supersedes_the_older_review_and_gets_its_own() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, spec_agent, first) = hub.ready_reviewed("newer", staged_draft()).await;
    let first = first.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.fresh();
    let second = hub
        .write_draft(&spec_agent, staged_draft())
        .await
        .expect("a second reviewer");
    let reviews = hub.reviews(&id).await;
    assert_eq!(reviews.len(), 2, "{reviews:?}");
    assert_eq!(reviews[0]["superseded"], true, "{reviews:?}");
    assert_eq!(reviews[1]["superseded"], false, "{reviews:?}");
    hub.wait_review(&id, 2, "reviewing").await;
    hub.wait_review(&id, 1, "superseded").await;
    let (failed, said) = hub
        .tool(&first, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(failed && said.contains("superseded"), "{said}");
    let reviews = hub.reviews(&id).await;
    assert_eq!(
        reviews[0]["verdict"],
        serde_json::Value::Null,
        "{reviews:?}"
    );
    let (failed, said) = hub
        .tool(&second, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 2, "done").await;
    hub.fresh();
    hub.write_draft(&spec_agent, staged_draft()).await.unwrap();
    let reviews = hub.reviews(&id).await;
    assert_eq!(reviews[1]["state"], "done", "{reviews:?}");
    assert_eq!(reviews[1]["superseded"], true, "{reviews:?}");
    assert_eq!(reviews[2]["superseded"], false, "{reviews:?}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_approve_is_never_blocked_by_a_review_that_is_running() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _, reviewer) = hub.ready_reviewed("approved", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.fresh();
    let view = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    hub.wait_task(&id, 0, "building").await;
    support::told(
        &hub,
        &session,
        &["Your part is done", "ask the operator nothing more"],
    )
    .await;
    let review = hub.reviews(&id).await[0].clone();
    assert_eq!(review["state"], "reviewing", "{review}");
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_under_policy_ask_waits_and_approve_goes_ahead_meanwhile() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, agent) = hub.answered_spec("asked").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.fresh();
    hub.redraft(&agent, staged_draft()).await;
    let review = hub.wait_review(&id, 1, "starting").await;
    assert!(
        review["reason"]
            .as_str()
            .unwrap()
            .contains("allow the reviewer"),
        "{review}"
    );
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    let pending = hub.request_named(&session, "draft-review-").await;
    hub.hub
        .spec_build_tick_at(flywheel_hub::telemetry::now_ms());
    assert_eq!(hub.reviews(&id).await[0]["state"], "starting");
    approve_under_ticks(&hub, &session, &pending);
    let review = hub.wait_review(&id, 1, "reviewing").await;
    assert_eq!(review["session"]["model"], "fable", "{review}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_declined_under_ask_reads_no_review_and_approve_still_works() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, agent) = hub.answered_spec("declined").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.redraft(&agent, staged_draft()).await;
    hub.wait_review(&id, 1, "starting").await;
    let pending = hub.request_named(&session, "draft-review-").await;
    {
        let _ticks = Ticker::start(&hub);
        hub.hub.decline_start(&session, &pending).unwrap();
    }
    let review = hub.wait_review(&id, 1, "none").await;
    assert!(
        review["reason"].as_str().unwrap().contains("declined"),
        "{review}"
    );
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "ready", "{view}");
    let approved = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(approved["spec"]["state"], "approved", "{approved}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_refused_start_reads_no_review_not_a_stopped_spec() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent) = hub.answered_spec("refused").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Off);
    hub.redraft(&agent, staged_draft()).await;
    let review = hub.wait_review(&id, 1, "none").await;
    assert!(
        review["reason"].as_str().unwrap().contains("off"),
        "{review}"
    );
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "ready", "{view}");
    hub.hub
        .spec_build_tick_at(flywheel_hub::telemetry::now_ms());
    assert_eq!(hub.reviews(&id).await[0]["state"], "none");
    set_policy(&hub, flywheel_hub::state::StartPolicy::Allowed);
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.max_hub = 0;
    hub.hub.set_tunables(tunables);
    hub.redraft(&agent, staged_draft()).await;
    let review = hub.wait_review(&id, 2, "none").await;
    assert!(
        review["reason"].as_str().unwrap().contains("max_hub"),
        "{review}"
    );
    let approved = hub
        .hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(approved["spec"]["state"], "approved", "{approved}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_folder_that_is_no_git_repo_reads_no_review() {
    let hub = TestHub::start().await;
    let (id, _, _, reviewer) = hub.ready_reviewed("plain", staged_draft()).await;
    assert!(reviewer.is_none());
    let review = hub.wait_review(&id, 1, "none").await;
    assert!(
        review["reason"]
            .as_str()
            .unwrap()
            .contains("could not start"),
        "{review}"
    );
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_draft_with_questions_open_waits_for_its_answers() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (session, agent) = hub.spec_session("build it").await;
    let (_, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "open", "request": "build it",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    let id = spec_id(&said);
    let _ = session;
    hub.fresh();
    hub.redraft(&agent, staged_draft()).await;
    assert!(hub.reviews(&id).await.is_empty());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        running_names(&hub.get("/api/sessions").await, "draft-review-"),
        0
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_reviewer_gone_or_quiet_ends_the_review_and_the_tick_picks_up_an_unstarted_one()
 {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent, _) = hub.ready_reviewed("gone", staged_draft()).await;
    let now = flywheel_hub::telemetry::now_ms();
    hub.hub.spec_build_tick_at(now + 29 * 60_000);
    assert_eq!(hub.reviews(&id).await[0]["state"], "reviewing");
    hub.hub.spec_build_tick_at(now + 31 * 60_000);
    let review = hub.reviews(&id).await[0].clone();
    assert_eq!(review["state"], "none", "{review}");
    assert!(
        review["reason"].as_str().unwrap().contains("quiet"),
        "{review}"
    );
    hub.fresh();
    hub.write_draft(&agent, staged_draft()).await.unwrap();
    let sid = hub.wait_review(&id, 2, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.hub.remove_session(&sid).unwrap();
    hub.hub.spec_builds_resume();
    let review = hub.wait_review(&id, 2, "none").await;
    assert!(
        review["reason"]
            .as_str()
            .unwrap()
            .contains("no longer exists"),
        "{review}"
    );
    hub.fresh();
    let bound = SpecStore::new(&hub.dir.path().join("state"))
        .get(&id)
        .unwrap()
        .spec
        .session_id
        .unwrap();
    SpecStore::new(&hub.dir.path().join("state"))
        .draft(
            &bound,
            &flywheel_hub::specs::parse_draft(&staged_draft()).unwrap(),
            1,
        )
        .unwrap();
    assert_eq!(hub.reviews(&id).await[2]["state"], "starting");
    hub.hub.spec_builds_resume();
    hub.launched().await;
    hub.wait_review(&id, 3, "reviewing").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_survives_a_restart_and_a_lost_request_reads_no_review() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, agent) = hub.answered_spec("restarted").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.redraft(&agent, staged_draft()).await;
    hub.wait_review(&id, 1, "starting").await;
    hub.hub.remove_session(&session).unwrap();
    let hub = hub.restart().await;
    hub.hub.spec_builds_resume();
    let review = hub.wait_review(&id, 1, "none").await;
    assert!(
        review["reason"]
            .as_str()
            .unwrap()
            .contains("request is gone"),
        "{review}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_an_approval_before_the_claim_ends_the_review_and_a_reopen_starts_none_until_the_next_draft()
 {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.answered_spec("race").await;
    let (id2, session2, _) = hub.answered_spec("reopened").await;
    let dir = hub.shutdown().await;
    let store = SpecStore::new(&dir.path().join("state"));
    assert_eq!(
        store.get(&id2).unwrap().spec.session_id.as_deref(),
        Some(session2.as_str())
    );
    for (spec, export) in [(&id, "a.md"), (&id2, "b.md")] {
        let bound = store.get(spec).unwrap().spec.session_id.unwrap();
        store
            .draft(
                &bound,
                &flywheel_hub::specs::parse_draft(&staged_draft()).unwrap(),
                1,
            )
            .unwrap();
        store
            .approved(spec, 1, &dir.path().join(export), "sha", 2)
            .unwrap();
    }
    drop(store);
    let hub = TestHub::start_in(dir, false).await;
    hub.fresh();
    hub.hub.spec_builds_resume();
    let review = hub.wait_review(&id, 1, "none").await;
    assert!(
        review["reason"].as_str().unwrap().contains("approved"),
        "{review}"
    );
    hub.wait_review(&id2, 1, "none").await;
    assert!(!hub.dir.path().join("claude.args").exists());
    hub.hub.spec_reopen(&id2).unwrap();
    hub.hub.spec_builds_resume();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!hub.dir.path().join("claude.args").exists());
    assert_eq!(hub.reviews(&id2).await[0]["state"], "none");
    hub.post(&format!("/api/sessions/{session2}/relaunch"), json!({}))
        .await;
    let agent2 = hub.launched().await;
    hub.write_draft(&agent2, staged_draft()).await.unwrap();
    hub.wait_review(&id2, 2, "reviewing").await;
    assert_eq!(hub.reviews(&id2).await[0]["superseded"], true);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_reopen_leaves_a_running_review_to_report() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _, reviewer) = hub.ready_reviewed("reopen", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    let _ = session;
    hub.hub.spec_reopen(&id).unwrap();
    let review = hub.reviews(&id).await[0].clone();
    assert_eq!(review["state"], "reviewing", "{review}");
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_withdraw_leaves_a_running_review_to_report() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _, reviewer) = hub.ready_reviewed("withdraw", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    hub.wait_review(&id, 1, "reviewing").await;
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    hub.wait_task(&id, 0, "building").await;
    hub.hub.spec_withdraw(&id).unwrap();
    assert_eq!(hub.reviews(&id).await[0]["state"], "reviewing");
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_restart_while_reviewing_goes_on_and_the_relaunched_reviewer_reports() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _, _) = hub.ready_reviewed("restart", staged_draft()).await;
    let rid = hub.wait_review(&id, 1, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let hub = hub.restart().await;
    hub.hub.spec_builds_resume();
    assert_eq!(hub.reviews(&id).await[0]["state"], "reviewing");
    hub.fresh();
    hub.post(&format!("/api/sessions/{rid}/relaunch"), json!({}))
        .await;
    let reviewer = hub.launched().await;
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_the_reviewer_cannot_write_a_draft() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _, reviewer) = hub.ready_reviewed("readonly", staged_draft()).await;
    let reviewer = reviewer.unwrap();
    let (failed, said) = hub
        .tool(&reviewer, "spec_draft", json!({ "draft": staged_draft() }))
        .await;
    assert!(failed && said.contains("no spec"), "{said}");
    let (failed, _) = hub
        .tool(&reviewer, "spec_ask", json!({"questions": []}))
        .await;
    assert!(failed);
    assert_eq!(hub.view(&id).await["draft"]["version"], 1);
    assert_eq!(hub.reviews(&id).await.len(), 1);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_a_hub_that_is_stopping_begins_nothing() {
    let hub = TestHub::start().await;
    let (id, _, _) = hub.answered_spec("stopping").await;
    let (built, builder) = hub.built_spec().await;
    let _ = hub.builder_done(&built, 0, &builder).await;
    hub.hub.shutdown(Duration::from_secs(5));
    let store = SpecStore::new(&hub.dir.path().join("state"));
    let bound = store.get(&id).unwrap().spec.session_id.unwrap();
    store
        .draft(
            &bound,
            &flywheel_hub::specs::parse_draft(&staged_draft()).unwrap(),
            1,
        )
        .unwrap();
    store
        .move_task(
            &built,
            "built-m1",
            &[TaskState::Review],
            TaskState::Landing,
            None,
            1,
        )
        .unwrap();
    hub.fresh();
    let now = flywheel_hub::telemetry::now_ms();
    hub.hub.spec_build_tick_at(now);
    hub.hub.spec_builds_resume();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(hub.landed(), None);
    assert!(!hub.dir.path().join("claude.args").exists());
    assert_eq!(store.tasks(&built).unwrap()[0].state, TaskState::Landing);
    let reviews = store.draft_reviews(&id).unwrap();
    assert_eq!(
        (reviews[0].state.as_str(), reviews[0].session_id.clone()),
        ("starting", None)
    );
    let _ = hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_review_approve_against_a_reviewer_start_leaves_one_state() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, _) = hub.answered_spec("raced").await;
    let store = SpecStore::new(&hub.dir.path().join("state"));
    let bound = store.get(&id).unwrap().spec.session_id.unwrap();
    store
        .draft(
            &bound,
            &flywheel_hub::specs::parse_draft(&staged_draft()).unwrap(),
            1,
        )
        .unwrap();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let dir = hub.dir.path().to_path_buf();
    let approve = {
        let (hub, gate, id) = (Arc::clone(&hub.hub), Arc::clone(&gate), id.clone());
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_approve(&id, Some(4), &Work::new(&dir)).is_ok()
        })
    };
    let drive = {
        let (hub, gate) = (Arc::clone(&hub.hub), Arc::clone(&gate));
        std::thread::spawn(move || {
            gate.wait();
            hub.spec_builds_resume();
        })
    };
    assert!(approve.join().unwrap(), "Approve is never blocked");
    drive.join().unwrap();
    hub.hub.spec_builds_resume();
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    assert_eq!(view["tasks"].as_array().unwrap().len(), 4, "{view}");
    let review = view["draft_reviews"][0].clone();
    match review["state"].as_str().unwrap() {
        "reviewing" => {}
        "none" => assert!(
            review["reason"].as_str().unwrap().contains("approved"),
            "{review}"
        ),
        other => panic!("review left {other}: {review}"),
    }
    hub.shutdown().await;
}

fn prose_checks_draft() -> Value {
    let mut draft = built_draft();
    draft["criteria"][0]["check"]["how"] =
        json!("scripts/comments.sh --base b03b390d; exit 0 and output has a row (exit 127).");
    draft["criteria"][1]["check"]["how"] = json!("the hub's log has no error");
    draft
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_checks_refuse_what_does_not_parse_naming_every_criterion_and_change_nothing() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent, _) = hub.ready_reviewed("built", built_draft()).await;
    hub.hub.set_spec_work(Arc::new(Work::new(hub.dir.path())));
    let before = hub.view(&id).await;
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": prose_checks_draft()}))
        .await;
    assert!(
        failed
            && said.contains("criterion C1")
            && said.contains("criterion C2")
            && !said.contains("criterion C3")
            && said.contains("one shell command line whose exit status is the result")
            && said.contains("a script or test the work adds")
            && said.contains("prose that happens to parse is not caught here"),
        "{said}"
    );
    let after = hub.view(&id).await;
    assert_eq!(after["draft"], before["draft"]);
    assert_eq!(after["draft"]["version"], 1);
    assert_eq!(after["draft_reviews"], before["draft_reviews"]);
    assert_eq!(after["spec"]["state"], before["spec"]["state"]);
    let mut fixed = prose_checks_draft();
    fixed["criteria"][0]["check"]["how"] = json!("cargo test one");
    fixed["criteria"][1]["check"]["how"] = json!("cargo test two");
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": fixed}))
        .await;
    assert!(!failed, "{said}");
    assert_eq!(hub.view(&id).await["draft"]["version"], 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_checks_refuse_a_check_that_runs_the_projects_landing_gate() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent, _) = hub.ready_reviewed("built", built_draft()).await;
    hub.hub.set_spec_work(Arc::new(Work::new(hub.dir.path())));
    std::fs::write(hub.dir.path().join("gate.txt"), "scripts/check.sh\n").unwrap();
    let mut draft = built_draft();
    draft["criteria"][1]["check"]["how"] =
        json!("bash -o pipefail -c 'CHECK_FULL=1 scripts/check.sh | grep gate >/dev/null'");
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": draft.clone()}))
        .await;
    assert!(
        failed
            && said.contains("criterion C2")
            && !said.contains("criterion C1")
            && said.contains("runs the project's landing gate (scripts/check.sh)"),
        "{said}"
    );
    assert_eq!(hub.view(&id).await["draft"]["version"], 1);
    draft["criteria"][1]["check"]["how"] = json!("cargo test two");
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": draft}))
        .await;
    assert!(!failed, "{said}");
    assert_eq!(hub.view(&id).await["draft"]["version"], 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_report_refuses_a_branch_that_changes_a_protected_path() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let sid = hub.builder_of(&id, 0).await;
    let rules = hub.dir.path().join("protected.txt");
    std::fs::write(&rules, "work.txt\n").unwrap();
    hub.commit_work(&sid).await;
    hub.fresh();
    let report = json!({"status": "done", "summary": "built it"});
    let (failed, said) = hub.tool(&builder, "build_report", report.clone()).await;
    assert!(
        failed && said.contains("changes protected path(s) work.txt") && said.contains("blocked"),
        "{said}"
    );
    let task = hub.view(&id).await["tasks"][0].clone();
    assert_eq!(task["state"], "building", "{task}");
    assert!(task["head"].is_null(), "nothing was submitted: {task}");
    assert!(!hub.dir.path().join("claude.args").exists());
    std::fs::remove_file(&rules).unwrap();
    let (failed, said) = hub.tool(&builder, "build_report", report).await;
    assert!(!failed, "{said}");
    hub.launched().await;
    hub.wait_task(&id, 0, "in_review").await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_checks_a_failure_no_check_explains_leaves_the_draft_accepted() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, agent, _) = hub.ready_reviewed("built", built_draft()).await;
    let work = Work::new(hub.dir.path());
    let taken = hub.dir.path().join("tasks/active/old");
    std::fs::create_dir_all(&taken).unwrap();
    for task in ["built-m1", "built-m2"] {
        std::fs::write(taken.join(format!("{task}.json")), "{}").unwrap();
        assert!(work.defined(task).is_some());
    }
    hub.hub.set_spec_work(Arc::new(work));
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": prose_checks_draft()}))
        .await;
    assert!(!failed, "{said}");
    assert_eq!(hub.view(&id).await["draft"]["version"], 2);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn draft_checks_prompts_say_what_a_command_check_is() {
    let needles = [
        "one shell command line",
        "Good: `",
        "Bad, and spec_draft refuses it",
        "spec_draft does NOT catch it",
        "called by one command",
    ];
    let start = flywheel_hub::specs::start_prompt("build it");
    for needle in needles {
        assert!(start.contains(needle), "{needle:?} not in {start}");
    }
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, _, reviewer) = hub.ready_reviewed("built", built_draft()).await;
    assert!(reviewer.is_some(), "the draft reviewer launched");
    let args = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    assert!(
        args.contains("exactly as written")
            && args.contains("not_runnable")
            && args.contains("<placeholder>"),
        "{args}"
    );
    hub.post(&format!("/api/sessions/{session}/kill"), json!({}))
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while hub.view(&id).await["session"]["live"] != json!(false) {
        assert!(Instant::now() < deadline, "the session never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    hub.post(&format!("/api/specs/{id}/resume"), json!({}))
        .await;
    let _agent = hub.launched().await;
    let resumed = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    for needle in needles {
        assert!(resumed.contains(needle), "{needle:?} not in {resumed}");
    }
    hub.shutdown().await;
}

const CHERRY_LAND: &str = "git -c user.name=t -c user.email=t@t.t cherry-pick -x \"$2\" >/dev/null";

struct SessionDir {
    sid: String,
    path: PathBuf,
    branch: String,
}

struct Landed {
    id: String,
    builder: Agent,
    reviewer: Agent,
    b: SessionDir,
    r: SessionDir,
}

fn git_out(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

impl TestHub {
    async fn session_dir(&self, sid: &str) -> SessionDir {
        let v = self.get(&format!("/api/sessions/{sid}")).await;
        SessionDir {
            sid: sid.to_owned(),
            path: PathBuf::from(v["worktree"]["path"].as_str().unwrap()),
            branch: v["worktree"]["branch"].as_str().unwrap().to_owned(),
        }
    }

    async fn rest(&self, agent: &Agent) {
        self.hook(agent, "UserPromptSubmit", json!({"prompt": "go"}))
            .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.hook(agent, "Stop", json!({})).await;
    }

    async fn session_view(&self, sid: &str) -> Option<Value> {
        let (status, view) = self
            .call(reqwest::Method::GET, &format!("/api/sessions/{sid}"), None)
            .await;
        (status != StatusCode::NOT_FOUND).then_some(view)
    }

    async fn ticks_until(&self, what: &str, mut done: impl AsyncFnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            self.hub.spec_builds_resume();
            if done().await {
                return;
            }
            if Instant::now() >= deadline {
                let specs = self.get("/api/specs").await;
                let mut said = String::new();
                for spec in specs.as_array().unwrap() {
                    let view = self.view(spec["id"].as_str().unwrap()).await;
                    said.push_str(&format!("{}\n", view["leftovers"]));
                }
                panic!("never happened: {what}; leftovers: {said}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn gone_resting(&self, sid: &str, agent: &Agent) {
        let mut at = 0;
        self.ticks_until(&format!("session {sid} gone"), async || {
            at += 1;
            if at % 30 == 1 {
                self.rest(agent).await;
            }
            self.session_view(sid).await.is_none()
        })
        .await;
    }

    fn agent_of(&self, sid: &str) -> Option<Agent> {
        let raw =
            std::fs::read_to_string(self.dir.path().join(format!("claude.env.{sid}"))).ok()?;
        Some(Agent {
            headers: json!({"x-flywheel-session": "${FLYWHEEL_HUB_SESSION}",
                            "x-flywheel-secret": "${FLYWHEEL_HUB_REPORT_SECRET}"}),
            env: raw
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        })
    }

    async fn gone_after_restart(&self, sid: &str, old: &Agent) {
        let old = old.env["FLYWHEEL_HUB_REPORT_SECRET"].clone();
        let mut at = 0;
        self.ticks_until(&format!("session {sid} gone"), async || {
            if self.session_view(sid).await.is_none() {
                return true;
            }
            at += 1;
            if at % 30 == 1
                && let Some(agent) = self.agent_of(sid)
                && agent.env.get("FLYWHEEL_HUB_REPORT_SECRET") != Some(&old)
            {
                self.rest(&agent).await;
            }
            false
        })
        .await;
    }

    async fn wait_gone(&self, sid: &str) {
        self.ticks_until(&format!("session {sid} gone"), async || {
            self.session_view(sid).await.is_none()
        })
        .await;
    }

    fn branch_exists(&self, branch: &str) -> bool {
        !git_out(&self.repo, &["branch", "--list", branch]).is_empty()
    }

    async fn wait_branch_gone(&self, branch: &str) {
        self.ticks_until(&format!("branch {branch} deleted"), async || {
            !self.branch_exists(branch)
        })
        .await;
    }

    async fn leftovers(&self, id: &str, kind: &str) -> Vec<Value> {
        self.view(id).await["leftovers"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["kind"] == kind)
            .cloned()
            .collect()
    }

    async fn wait_reason(&self, id: &str, kind: &str, item: &str, needle: &str) -> String {
        let mut said = String::new();
        self.ticks_until(&format!("{kind} {item} says {needle:?}"), async || {
            said = self
                .leftovers(id, kind)
                .await
                .iter()
                .find(|l| l["item"] == item)
                .and_then(|l| l["reason"].as_str().map(str::to_owned))
                .unwrap_or_default();
            said.contains(needle)
        })
        .await;
        said
    }

    async fn landed_first(&self) -> Landed {
        let (id, builder) = self.built_spec().await;
        self.lands_with(CHERRY_LAND);
        let b = self.builder_of(&id, 0).await;
        let b = self.session_dir(&b).await;
        let reviewer = self.builder_done(&id, 0, &builder).await;
        let task = self.wait_task(&id, 0, "in_review").await;
        let r = self
            .session_dir(task["reviewer"]["id"].as_str().unwrap())
            .await;
        let (failed, said) = self.review(&id, 0, &reviewer, "READY", json!({})).await;
        assert!(!failed, "{said}");
        self.wait_task(&id, 0, "landed").await;
        Landed {
            id,
            builder,
            reviewer,
            b,
            r,
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_landed_task_ends_sessions_and_removes_worktrees_and_branches() {
    let hub = TestHub::start().await;
    let l = hub.landed_first().await;
    assert!(l.b.path.exists() && l.r.path.exists());
    assert!(hub.branch_exists(&l.b.branch) && hub.branch_exists(&l.r.branch));
    assert_ne!(
        git_out(&hub.repo, &["rev-parse", "HEAD"]),
        git_out(&hub.repo, &["rev-parse", &l.b.branch])
    );
    let head = git_out(&hub.repo, &["rev-parse", "HEAD"]);
    hub.rest(&l.builder).await;
    hub.rest(&l.reviewer).await;
    hub.wait_gone(&l.b.sid).await;
    hub.wait_gone(&l.r.sid).await;
    hub.wait_branch_gone(&l.b.branch).await;
    hub.wait_branch_gone(&l.r.branch).await;
    assert!(!l.b.path.exists() && !l.r.path.exists());
    assert_eq!(git_out(&hub.repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(git_out(&hub.repo, &["status", "--porcelain"]), "");
    let second = hub.builder_of(&l.id, 1).await;
    assert!(hub.session_view(&second).await.is_some());
    let left = hub.view(&l.id).await["leftovers"].clone();
    assert!(
        left.as_array()
            .unwrap()
            .iter()
            .all(|l| l["task"] != "built-m1"),
        "{left}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_keeps_unsafe_work_says_why_and_retries() {
    let hub = TestHub::start().await;
    let l = hub.landed_first().await;
    std::fs::write(l.b.path.join("scratch.txt"), "x").unwrap();
    std::fs::write(l.b.path.join("extra.txt"), "y").unwrap();
    git(&l.b.path, &["add", "extra.txt"]);
    git(&l.b.path, &["commit", "-q", "-m", "extra"]);
    hub.rest(&l.builder).await;
    hub.rest(&l.reviewer).await;
    hub.wait_gone(&l.b.sid).await;
    hub.wait_gone(&l.r.sid).await;
    let path = l.b.path.to_string_lossy().into_owned();
    let said = hub.wait_reason(&l.id, "worktree", &path, "untracked").await;
    assert!(said.contains("1 untracked"), "{said}");
    assert!(l.b.path.join("scratch.txt").exists());
    assert!(hub.branch_exists(&l.b.branch));
    hub.wait_reason(&l.id, "branch", &l.b.branch, "untracked")
        .await;
    std::fs::remove_file(l.b.path.join("scratch.txt")).unwrap();
    hub.ticks_until("worktree removed", async || !l.b.path.exists())
        .await;
    let said = hub
        .wait_reason(&l.id, "branch", &l.b.branch, "not on")
        .await;
    assert!(said.contains("1 commit"), "{said}");
    assert!(hub.branch_exists(&l.b.branch));
    hub.ticks_until("worktree row gone", async || {
        hub.leftovers(&l.id, "worktree")
            .await
            .iter()
            .all(|r| r["branch"] != l.b.branch.as_str())
    })
    .await;
    git(&hub.repo, &["cherry-pick", "-x", &l.b.branch]);
    hub.wait_branch_gone(&l.b.branch).await;
    hub.ticks_until("no leftover of the task", async || {
        hub.leftovers(&l.id, "branch")
            .await
            .iter()
            .all(|r| r["task"] != "built-m1")
    })
    .await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_draft_reviewer_after_report_and_supersede() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, _, spec_agent, first) = hub.ready_reviewed("drafts", staged_draft()).await;
    let first = first.unwrap();
    let sid = hub.wait_review(&id, 1, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let one = hub.session_dir(&sid).await;
    assert!(one.path.exists() && hub.branch_exists(&one.branch));
    let (failed, said) = hub
        .tool(&first, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_review(&id, 1, "done").await;
    hub.rest(&first).await;
    hub.wait_gone(&one.sid).await;
    hub.wait_branch_gone(&one.branch).await;
    assert!(!one.path.exists());
    hub.fresh();
    let second = hub.write_draft(&spec_agent, staged_draft()).await.unwrap();
    let sid = hub.wait_review(&id, 2, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let two = hub.session_dir(&sid).await;
    hub.fresh();
    hub.write_draft(&spec_agent, staged_draft()).await.unwrap();
    hub.wait_review(&id, 2, "superseded").await;
    drop(second);
    hub.wait_gone(&two.sid).await;
    hub.wait_branch_gone(&two.branch).await;
    assert!(!two.path.exists());
    let third = hub.wait_review(&id, 3, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(hub.session_view(&third).await.is_some());
    hub.shutdown().await;
}

impl TestHub {
    async fn built_spec_keeping_session(&self) -> (String, String, Agent, Agent) {
        self.git_repo();
        let (id, session, spec_agent) = self.ready_named("built", built_draft()).await;
        self.lands_with(CHERRY_LAND);
        self.fresh();
        self.hub
            .spec_approve(&id, Some(2), &Work::new(self.dir.path()))
            .unwrap();
        let builder = self.launched().await;
        (id, session, spec_agent, builder)
    }

    async fn land_task(&self, id: &str, at: usize, builder: &Agent) {
        let reviewer = self.builder_done(id, at, builder).await;
        let (failed, said) = self.review(id, at, &reviewer, "READY", json!({})).await;
        assert!(!failed, "{said}");
        self.wait_task(id, at, "landed").await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_spec_session_on_built_and_withdrawn() {
    let hub = TestHub::start().await;
    let (id, session, spec_agent, builder) = hub.built_spec_keeping_session().await;
    hub.land_task(&id, 0, &builder).await;
    hub.fresh();
    let builder2 = hub.launched().await;
    hub.rest(&spec_agent).await;
    for _ in 0..4 {
        hub.hub.spec_builds_resume();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(hub.session_view(&session).await.is_some());
    hub.land_task(&id, 1, &builder2).await;
    assert!(hub.view(&id).await["built"].is_object());
    hub.gone_resting(&session, &spec_agent).await;
    hub.shutdown().await;
    let hub = TestHub::start().await;
    let (id, session, spec_agent, _builder) = hub.built_spec_keeping_session().await;
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    hub.gone_resting(&session, &spec_agent).await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_withdrawn_and_stopped_builder_keeps_its_work() {
    for withdraw in [false, true] {
        let hub = TestHub::start().await;
        let (id, builder) = hub.built_spec().await;
        let sid = hub.builder_of(&id, 0).await;
        let dir = hub.session_dir(&sid).await;
        hub.commit_work(&sid).await;
        std::fs::write(dir.path_join("wip.txt"), "unsaved").unwrap();
        if withdraw {
            hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
                .await;
        } else {
            let (failed, said) = hub
                .tool(
                    &builder,
                    "build_report",
                    json!({"status": "blocked", "summary": "cannot"}),
                )
                .await;
            assert!(!failed, "{said}");
            hub.wait_task(&id, 0, "stopped").await;
        }
        hub.wait_gone(&sid).await;
        let path = dir.path.to_string_lossy().into_owned();
        hub.wait_reason(&id, "worktree", &path, "kept unfinished work")
            .await;
        hub.wait_reason(&id, "branch", &dir.branch, "kept unfinished work")
            .await;
        assert_eq!(
            std::fs::read_to_string(dir.path.join("wip.txt")).unwrap(),
            "unsaved"
        );
        assert_eq!(
            git_out(&hub.repo, &["log", "-1", "--format=%s", &dir.branch]),
            "work"
        );
        for _ in 0..3 {
            hub.hub.spec_builds_resume();
        }
        assert!(dir.path.exists() && hub.branch_exists(&dir.branch));
        hub.shutdown().await;
    }
}

impl SessionDir {
    fn path_join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_failed_review_ends_reviewer_and_removes_worktree() {
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let b = hub.builder_of(&id, 0).await;
    let b = hub.session_dir(&b).await;
    let mut reviewer = hub.builder_done(&id, 0, &builder).await;
    for _ in 0..2 {
        hub.wait_task(&id, 0, "in_review").await;
        let (failed, said) = hub
            .review(&id, 0, &reviewer, "NOT_READY", json!({"high": 1}))
            .await;
        assert!(!failed, "{said}");
        hub.wait_task(&id, 0, "building").await;
        reviewer = hub.builder_done(&id, 0, &builder).await;
    }
    let task = hub.wait_task(&id, 0, "in_review").await;
    let r = hub
        .session_dir(task["reviewer"]["id"].as_str().unwrap())
        .await;
    let (failed, said) = hub
        .review(&id, 0, &reviewer, "NOT_READY", json!({"high": 1}))
        .await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "stopped").await;
    hub.wait_gone(&r.sid).await;
    hub.wait_gone(&b.sid).await;
    assert!(!r.path.exists());
    assert!(hub.branch_exists(&r.branch));
    hub.wait_reason(&id, "branch", &r.branch, "not on").await;
    assert!(b.path.exists() && hub.branch_exists(&b.branch));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_close_spares_the_session_of_an_open_spec() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (lead_id, lead) = hub.spec_session("the lead").await;
    let (child, agent) = start_as(&hub, &lead, json!({"request": "a spec by an agent"})).await;
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{child}/owner"),
            Some(json!({"owner": lead_id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    hub.fresh();
    let (failed, said) = hub
        .tool(
            &lead,
            "start_session",
            json!({"name": "control", "prompt": "do one job"}),
        )
        .await;
    assert!(!failed, "{said}");
    let control_agent = hub.launched().await;
    let control = hub.get("/api/sessions").await["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "control")
        .map(|s| s["id"].as_str().unwrap().to_owned())
        .unwrap();
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "by-agent", "request": "a spec by an agent",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let id = spec_id(&said);
    hub.post(
        &format!("/api/specs/{id}/answer"),
        json!({"qid": "q1", "choice": 0}),
    )
    .await;
    hub.post(&format!("/api/specs/{id}/submit"), json!({}))
        .await;
    let reviewer = hub.write_draft(&agent, staged_draft()).await.unwrap();
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    let review = hub.wait_review(&id, 1, "reviewing").await;
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.gone_resting(review["session"]["id"].as_str().unwrap(), &reviewer)
        .await;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        hub.rest(&agent).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let queue = hub.get(&format!("/api/sessions/{child}/queue")).await;
        if queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["state"] != "pending")
        {
            hub.rest(&agent).await;
            break;
        }
        assert!(
            Instant::now() < deadline,
            "its queue never drained: {queue}"
        );
    }
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.close_idle_after = Some(Duration::from_secs(2));
    hub.hub.set_tunables(tunables);
    let deadline = Instant::now() + Duration::from_secs(60);
    while hub.session_view(&control).await.is_some() {
        assert!(Instant::now() < deadline, "the idle rule never closed it");
        hub.rest(&agent).await;
        hub.rest(&control_agent).await;
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    tokio::time::sleep(Duration::from_secs(4)).await;
    let view = hub.session_view(&child).await.expect("the spec session");
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(4), &Work::new(hub.dir.path()))
        .unwrap();
    let reopened = hub
        .post(&format!("/api/specs/{id}/reopen"), json!({}))
        .await;
    assert_eq!(reopened["spec"]["session_id"], child.as_str(), "{reopened}");
    support::told(&hub, &child, &["reopened"]).await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_waits_for_a_busy_session_to_rest() {
    let hub = TestHub::start().await;
    let l = hub.landed_first().await;
    hub.rest(&l.reviewer).await;
    hub.hook(&l.builder, "UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    hub.wait_gone(&l.r.sid).await;
    for _ in 0..8 {
        hub.hub.spec_builds_resume();
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let view = hub.session_view(&l.b.sid).await.expect("still there");
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    assert!(l.b.path.exists());
    hub.wait_reason(&l.id, "session", &l.b.sid, "waiting to rest")
        .await;
    hub.hook(&l.builder, "Stop", json!({})).await;
    hub.wait_gone(&l.b.sid).await;
    assert!(!l.b.path.exists());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_owed_before_restart_happens_after() {
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, session, spec_agent, reviewer) = hub.ready_reviewed("built", built_draft()).await;
    let reviewer = reviewer.unwrap();
    let draft_sid = hub.wait_review(&id, 1, "reviewing").await["session"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let draft_dir = hub.session_dir(&draft_sid).await;
    let (failed, said) = hub
        .tool(&reviewer, "spec_review", json!({"verdict": "no_findings"}))
        .await;
    assert!(!failed, "{said}");
    hub.lands_with(CHERRY_LAND);
    hub.fresh();
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    let builder = hub.launched().await;
    let b = hub.builder_of(&id, 0).await;
    let b = hub.session_dir(&b).await;
    hub.land_task(&id, 0, &builder).await;
    hub.fresh();
    let builder2 = hub.launched().await;
    hub.land_task(&id, 1, &builder2).await;
    assert!(hub.view(&id).await["built"].is_object());
    let agents = [&spec_agent, &reviewer, &builder, &builder2];
    assert!(hub.session_view(&session).await.is_some());
    assert!(hub.session_view(&draft_sid).await.is_some());
    assert!(hub.session_view(&b.sid).await.is_some());
    for a in agents {
        hub.rest(a).await;
    }
    hub.hub.shutdown(Duration::from_secs(5));
    tokio::time::sleep(Duration::from_secs(4)).await;
    hub.hub.spec_builds_resume();
    for sid in [&session, &draft_sid, &b.sid] {
        let view = hub.session_view(sid).await.expect("not cleaned up");
        assert!(view["ending"].is_null(), "{view}");
    }
    assert!(b.path.exists() && draft_dir.path.exists());
    let hub = hub.restart().await;
    hub.gone_after_restart(&session, &spec_agent).await;
    hub.gone_after_restart(&draft_sid, &reviewer).await;
    hub.gone_after_restart(&b.sid, &builder).await;
    hub.wait_branch_gone(&b.branch).await;
    hub.wait_branch_gone(&draft_dir.branch).await;
    assert!(!b.path.exists() && !draft_dir.path.exists());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_applies_to_specs_finished_before_it_shipped() {
    let hub = TestHub::start().await;
    let (id, session, spec_agent, builder) = hub.built_spec_keeping_session().await;
    let b0 = hub.builder_of(&id, 0).await;
    let b0 = hub.session_dir(&b0).await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let task = hub.wait_task(&id, 0, "in_review").await;
    let r0 = hub
        .session_dir(task["reviewer"]["id"].as_str().unwrap())
        .await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{said}");
    hub.wait_task(&id, 0, "landed").await;
    hub.fresh();
    let _builder2 = hub.launched().await;
    hub.wait_task(&id, 1, "building").await;
    let b1 = hub.builder_of(&id, 1).await;
    let b1 = hub.session_dir(&b1).await;
    hub.commit_work(&b1.sid).await;
    hub.post(&format!("/api/specs/{id}/withdraw"), json!({}))
        .await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "withdrawn");
    hub.gone_resting(&session, &spec_agent).await;
    hub.gone_resting(&b0.sid, &builder).await;
    hub.gone_resting(&r0.sid, &reviewer).await;
    hub.wait_gone(&b1.sid).await;
    hub.wait_branch_gone(&b0.branch).await;
    hub.wait_branch_gone(&r0.branch).await;
    assert!(!b0.path.exists() && !r0.path.exists());
    assert!(b1.path.exists() && hub.branch_exists(&b1.branch));
    let path = b1.path.to_string_lossy().into_owned();
    hub.wait_reason(&id, "worktree", &path, "kept unfinished work")
        .await;
    hub.wait_reason(&id, "branch", &b1.branch, "kept unfinished work")
        .await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn cleanup_finishes_what_the_close_leaves_of_a_session_that_already_exited() {
    let hub = TestHub::start().await;
    let l = hub.landed_first().await;
    std::fs::write(l.b.path.join("scratch.txt"), "x").unwrap();
    for sid in [&l.b.sid, &l.r.sid] {
        hub.post(&format!("/api/sessions/{sid}/kill"), json!({}))
            .await;
    }
    hub.wait_gone(&l.r.sid).await;
    hub.wait_gone(&l.b.sid).await;
    hub.wait_branch_gone(&l.r.branch).await;
    assert!(!l.r.path.exists());
    let path = l.b.path.to_string_lossy().into_owned();
    hub.wait_reason(&l.id, "worktree", &path, "untracked").await;
    assert!(l.b.path.join("scratch.txt").exists() && hub.branch_exists(&l.b.branch));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn kept_list_hides_only_working_and_open_rows() {
    use flywheel_hub::specs::cleanup::{BRANCH, Leftover, SESSION, kept};
    let row = |reason: &str| Leftover {
        spec_id: "s".into(),
        item: "i".into(),
        kind: SESSION.into(),
        role: "builder".into(),
        task: Some("t1".into()),
        branch: None,
        reason: reason.into(),
        at: 0,
    };
    let shown = [
        "checking",
        "ending: graceful",
        "waiting to rest: mid-turn",
        "being hung up",
        "closing: removing",
        "kept unfinished work: 2 commits",
        "kept as it is",
        "kept: dirty",
        "task t1 is gone",
        "task t1 is gone: kept as it is",
        "not ended yet: busy",
        "not removed: dirty",
    ];
    let hidden = [
        "still working: builder of task t1 (building)",
        "still working: reviewing draft v1",
        "the spec is open",
    ];
    let rows: Vec<Leftover> = shown.iter().chain(&hidden).map(|r| row(r)).collect();
    let out = kept(&rows);
    assert_eq!(
        out.iter().map(|r| r.reason.as_str()).collect::<Vec<_>>(),
        shown
    );
    assert!(kept(&[]).is_empty());
    assert!(kept(&[row(hidden[2])]).is_empty());
    let mut branch = row("kept: dirty");
    branch.kind = BRANCH.into();
    assert_eq!(kept(&[branch.clone()]), vec![branch]);

    let hub = TestHub::start().await;
    let (_, agent) = hub.spec_session("add a dark mode").await;
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "dark-mode", "request": "add a dark mode",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let view = hub.get(&format!("/api/specs/{}", spec_id(&said))).await;
    assert_eq!(view["kept"], json!([]), "{view}");
}

const STALE_TASK: &str = "built-m1";

struct Stale<'a> {
    case: &'a str,
    sets: &'a str,
    policy: flywheel_hub::state::StartPolicy,
    land: Option<&'a str>,
}

impl<'a> Stale<'a> {
    fn new(case: &'a str) -> Self {
        Self {
            case,
            sets: "",
            policy: flywheel_hub::state::StartPolicy::Allowed,
            land: None,
        }
    }

    fn sets(self, sets: &'a str) -> Self {
        Self { sets, ..self }
    }

    fn ask(self) -> Self {
        Self {
            policy: flywheel_hub::state::StartPolicy::Ask,
            ..self
        }
    }

    fn land(self, land: &'a str) -> Self {
        Self {
            land: Some(land),
            ..self
        }
    }
}

impl TestHub {
    async fn restart_stale(self, id: &str, stale: &Stale<'_>) -> Self {
        let dir = self.shutdown().await;
        let state_dir = dir.path().join("state");
        let sets = match stale.sets {
            "" => "updated_at = 1".to_owned(),
            sets => format!("{sets}, updated_at = 1"),
        };
        forge_task_row(&state_dir, id, STALE_TASK, &sets);
        let telemetry =
            rusqlite::Connection::open(state_dir.join(flywheel_hub::telemetry::store::DB_FILE))
                .unwrap();
        telemetry
            .execute_batch("DELETE FROM sessions; DELETE FROM events;")
            .unwrap();
        drop(telemetry);
        let stored = SpecStore::new(&state_dir).tasks(id).unwrap();
        assert_eq!(stored[0].updated_at, 1, "{}", stale.case);
        let hub = TestHub::start_in(dir, false).await;
        set_policy(&hub, stale.policy);
        let work = match stale.land {
            Some(script) => Work::landing(hub.dir.path(), script),
            None => Work::new(hub.dir.path()),
        };
        hub.hub.set_spec_work(Arc::new(work));
        hub.fresh();
        let now = flywheel_hub::telemetry::now_ms();
        hub.hub.spec_builds_resume();
        hub.hub.spec_build_tick_at(now);
        hub
    }

    async fn stays(&self, id: &str, case: &str, state: &str) -> Value {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let task = self.view(id).await["tasks"][0].clone();
        assert_eq!(task["state"], state, "{case}: {task}");
        task
    }

    async fn stopped_saying(&self, id: &str, case: &str, needle: &str) {
        let task = self.wait_task(id, 0, "stopped").await;
        let reason = task["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains(needle),
            "{case}: {reason:?} lacks {needle:?}"
        );
    }

    async fn wait_exited(&self, sid: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.get(&format!("/api/sessions/{sid}")).await["state"] != "exited" {
            assert!(Instant::now() < deadline, "{sid} never exited");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn reported_for_checks(&self, id: &str) -> String {
        let sid = self.builder_of(id, 0).await;
        let b = self.session_dir(&sid).await;
        self.commit_work(&sid).await;
        let head = git_out(&b.path, &["rev-parse", "HEAD"]);
        let base = git_out(&self.repo, &["rev-parse", "HEAD"]);
        SpecStore::new(&self.dir.path().join("state"))
            .set_submission(id, STALE_TASK, &sid, (&b.branch, &base, &head), "built it")
            .unwrap();
        sid
    }
}

async fn stale_pending() {
    let case = "pending: its builder's start was lost in the restart";
    let hub = TestHub::start().await;
    let (id, _builder) = hub.built_spec().await;
    let old = hub.builder_of(&id, 0).await;
    let stale = Stale::new(case)
        .sets("state = 'pending', session_id = NULL, start_id = 'builder:lost-start'");
    let hub = hub.restart_stale(&id, &stale).await;
    let task = hub.wait_task(&id, 0, "building").await;
    assert!(task["session"]["id"].is_string(), "{case}: {task}");
    assert_ne!(task["session"]["id"], old.as_str(), "{case}: {task}");
    hub.shutdown().await;
}

async fn stale_starting(holder_gone: bool) {
    let case = if holder_gone {
        "starting: the session holding the start request is gone"
    } else {
        "starting: the start request waits on the operator"
    };
    let hub = TestHub::start().await;
    hub.git_repo();
    let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
    set_policy(&hub, flywheel_hub::state::StartPolicy::Ask);
    hub.hub
        .spec_approve(&id, Some(2), &Work::new(hub.dir.path()))
        .unwrap();
    assert_eq!(hub.view(&id).await["tasks"][0]["state"], "starting");
    if holder_gone {
        hub.hub.remove_session(&spec_session).unwrap();
    }
    let hub = hub.restart_stale(&id, &Stale::new(case).ask()).await;
    if holder_gone {
        hub.stopped_saying(&id, case, "start request is gone").await;
    } else {
        let task = hub.stays(&id, case, "starting").await;
        let reason = task["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("waiting for you to allow"),
            "{case}: {task}"
        );
    }
    hub.shutdown().await;
}

async fn stale_building(builder: Option<&str>, checking: bool) {
    let case = format!(
        "building{}: builder {}",
        if checking { " (checks running)" } else { "" },
        builder.unwrap_or("at work")
    );
    let hub = TestHub::start().await;
    let (id, _agent) = hub.built_spec().await;
    let sid = if checking {
        hub.reported_for_checks(&id).await
    } else {
        hub.builder_of(&id, 0).await
    };
    match builder {
        Some("ended") => {
            hub.hub.kill_session(&sid).unwrap();
            hub.wait_exited(&sid).await;
        }
        Some("removed") => hub.hub.remove_session(&sid).unwrap(),
        _ => {}
    }
    let sets = if checking {
        "reason = 'running its checks'"
    } else {
        ""
    };
    let hub = hub.restart_stale(&id, &Stale::new(&case).sets(sets)).await;
    match (builder, checking) {
        (Some("removed"), false) => hub.stopped_saying(&id, &case, "no longer exists").await,
        (Some("removed"), true) => {
            hub.stopped_saying(&id, &case, "checks of its reported head cannot run again")
                .await
        }
        (Some(_), false) => hub.stopped_saying(&id, &case, "ended").await,
        (_, true) => {
            let task = hub.wait_task(&id, 0, "in_review").await;
            assert!(task["head"].is_string(), "{case}: {task}");
            hub.launched().await;
        }
        (None, false) => {
            let task = hub.stays(&id, &case, "building").await;
            assert_eq!(task["session"]["id"], sid.as_str(), "{case}: {task}");
        }
    }
    hub.shutdown().await;
}

async fn stale_review(variant: &str) {
    let case = format!("in_review: {variant}");
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let rid = hub.view(&id).await["tasks"][0]["reviewer"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let sets = match variant {
        "reviewer at work" => "",
        "reviewer removed" => {
            hub.hub.remove_session(&rid).unwrap();
            ""
        }
        "READY recorded before the crash" => {
            hub.lands_with("exit 1");
            let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
            assert!(!failed, "{case}: {said}");
            hub.wait_task(&id, 0, "stopped").await;
            "state = 'in_review', reason = NULL"
        }
        "reviewer never started" => "reviewer_id = NULL, start_id = NULL",
        "reviewer start lost" | "reviewer start lost, under ask" => {
            "reviewer_id = NULL, start_id = 'reviewer:lost-start'"
        }
        "reviewer start lost, under ask, spec session gone" => {
            let spec_session = hub.view(&id).await["session"]["id"]
                .as_str()
                .unwrap()
                .to_owned();
            hub.hub.remove_session(&spec_session).unwrap();
            "reviewer_id = NULL, start_id = 'reviewer:lost-start'"
        }
        other => panic!("no review variant {other}"),
    };
    let stale = Stale::new(&case).sets(sets);
    let stale = if variant.contains("under ask") {
        stale.ask()
    } else {
        stale
    };
    let hub = hub.restart_stale(&id, &stale).await;
    match variant {
        "reviewer start lost, under ask" => {
            let task = hub.stays(&id, &case, "in_review").await;
            let reason = task["reason"].as_str().unwrap_or_default();
            assert!(
                reason.contains("waiting for you to allow the reviewer's start"),
                "{case}: {task}"
            );
            assert!(task["reviewer"]["id"].is_null(), "{case}: {task}");
        }
        "reviewer start lost, under ask, spec session gone" => {
            hub.stopped_saying(&id, &case, "no one can be asked").await;
        }
        "reviewer at work" => {
            let task = hub.stays(&id, &case, "in_review").await;
            assert_eq!(task["reviewer"]["id"], rid.as_str(), "{case}: {task}");
        }
        "reviewer removed" => hub.stopped_saying(&id, &case, "reviewer's session").await,
        "READY recorded before the crash" => {
            hub.wait_task(&id, 0, "landed").await;
        }
        _ => {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let task = hub.view(&id).await["tasks"][0].clone();
                assert_eq!(task["state"], "in_review", "{case}: {task}");
                if task["reviewer"]["id"].is_string() && task["reviewer"]["id"] != rid.as_str() {
                    break;
                }
                assert!(Instant::now() < deadline, "{case}: no new reviewer: {task}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            hub.launched().await;
        }
    }
    hub.shutdown().await;
}

async fn stale_landing(variant: &str) {
    let case = format!("landing: {variant}");
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let _reviewer = hub.builder_done(&id, 0, &builder).await;
    let task = hub.view(&id).await["tasks"][0].clone();
    let held = "echo 'the task claim for built-m1 is held by worker w1' >&2; exit 1";
    let mut stale = Stale::new(&case).sets("state = 'landing', reason = NULL");
    match variant {
        "fw land runs again" => {}
        "builder and reviewer removed" => {
            let sid = hub.builder_of(&id, 0).await;
            let rid = task["reviewer"]["id"].as_str().unwrap();
            hub.hub.remove_session(&sid).unwrap();
            hub.hub.remove_session(rid).unwrap();
        }
        "landed before the restart" => {
            git(
                &hub.repo,
                &["merge", "-q", "--ff-only", task["branch"].as_str().unwrap()],
            );
            stale = stale.land("exit 1");
        }
        "claim held for hours" => stale = stale.land(held),
        other => panic!("no landing variant {other}"),
    }
    let hub = hub.restart_stale(&id, &stale).await;
    if variant == "claim held for hours" {
        hub.stopped_saying(&id, &case, "held by").await;
    } else {
        hub.wait_task(&id, 0, "landed").await;
        hub.wait_task(&id, 1, "building").await;
    }
    hub.shutdown().await;
}

async fn stale_landed() {
    let case = "landed";
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let reviewer = hub.builder_done(&id, 0, &builder).await;
    let (failed, said) = hub.review(&id, 0, &reviewer, "READY", json!({})).await;
    assert!(!failed, "{case}: {said}");
    hub.wait_task(&id, 0, "landed").await;
    hub.wait_task(&id, 1, "building").await;
    let _ = std::fs::remove_file(hub.dir.path().join("landed.txt"));
    let hub = hub.restart_stale(&id, &Stale::new(case)).await;
    hub.stays(&id, case, "landed").await;
    assert_eq!(hub.landed(), None, "{case}: landed again");
    hub.shutdown().await;
}

async fn stale_stopped() {
    let case = "stopped: a blocked builder";
    let hub = TestHub::start().await;
    let (id, builder) = hub.built_spec().await;
    let (failed, said) = hub
        .tool(
            &builder,
            "build_report",
            json!({"status": "blocked", "summary": "C1 asks for a thing the code cannot do"}),
        )
        .await;
    assert!(!failed, "{case}: {said}");
    let before = hub.wait_task(&id, 0, "stopped").await;
    let hub = hub.restart_stale(&id, &Stale::new(case)).await;
    let after = hub.stays(&id, case, "stopped").await;
    assert_eq!(after["reason"], before["reason"], "{case}");
    assert_eq!(
        hub.view(&id).await["tasks"][1]["state"],
        "pending",
        "{case}"
    );
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "{case}: a builder started"
    );
    hub.shutdown().await;
}

async fn stale_withdrawn() {
    let case = "withdrawn";
    let hub = TestHub::start().await;
    let (id, _builder) = hub.built_spec().await;
    hub.hub.spec_withdraw(&id).unwrap();
    hub.wait_task(&id, 0, "withdrawn").await;
    let hub = hub.restart_stale(&id, &Stale::new(case)).await;
    hub.stays(&id, case, "withdrawn").await;
    assert_eq!(
        hub.view(&id).await["tasks"][1]["state"],
        "withdrawn",
        "{case}"
    );
    assert!(
        !hub.dir.path().join("claude.args").exists(),
        "{case}: a builder started"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn build_restart_every_task_state_moves_on_or_says_why_after_a_stale_restart() {
    for state in TaskState::ALL {
        match state {
            TaskState::Pending => stale_pending().await,
            TaskState::Starting => {
                stale_starting(false).await;
                stale_starting(true).await;
            }
            TaskState::Building => {
                stale_building(None, false).await;
                stale_building(Some("ended"), false).await;
                stale_building(Some("removed"), false).await;
                stale_building(None, true).await;
                stale_building(Some("ended"), true).await;
                stale_building(Some("removed"), true).await;
            }
            TaskState::Review => {
                for variant in [
                    "reviewer at work",
                    "reviewer removed",
                    "READY recorded before the crash",
                    "reviewer never started",
                    "reviewer start lost",
                    "reviewer start lost, under ask",
                    "reviewer start lost, under ask, spec session gone",
                ] {
                    stale_review(variant).await;
                }
            }
            TaskState::Landing => {
                for variant in [
                    "fw land runs again",
                    "builder and reviewer removed",
                    "landed before the restart",
                    "claim held for hours",
                ] {
                    stale_landing(variant).await;
                }
            }
            TaskState::Landed => stale_landed().await,
            TaskState::Stopped => stale_stopped().await,
            TaskState::Withdrawn => stale_withdrawn().await,
        }
    }
}
