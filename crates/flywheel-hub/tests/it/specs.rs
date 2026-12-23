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
             FAKE_PID=$$ env > '{d}.env.tmp'\n\
             cp '{d}.env.tmp' \"{d}.env.$FLYWHEEL_HUB_SESSION\"\n\
             mv '{d}.env.tmp' '{d}.env' && mv '{d}.args.tmp' '{d}.args'\n\
             sleep 600\n",
            d = path.display()
        ),
    );
    path
}

pub(crate) fn question(id: &str, theme: &str) -> Value {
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

pub(crate) fn draft() -> Value {
    json!({
        "name": "Dark mode", "outcome": "the hub has a dark mode",
        "scope_in": ["theme"], "scope_out": ["mobile"],
        "criteria": [{"id": "C1", "text": "dark by default"}]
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
        Self::start_in(tempfile::tempdir().unwrap()).await
    }

    async fn start_in(dir: tempfile::TempDir) -> Self {
        flywheel_hub::install_crypto_provider();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo = repo.canonicalize().unwrap();
        std::fs::create_dir_all(dir.path().join("state")).unwrap();
        std::fs::write(dir.path().join("state/claude-version"), "2.1.322").unwrap();
        let mut options = HubOptions::new(dir.path().join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.agents.claude = fake_claude(dir.path()).to_string_lossy().into_owned();
        options.agents.codex.clone_from(&options.agents.claude);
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

pub(crate) fn spec_id(said: &str) -> String {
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
    assert_eq!(view["build"], Value::Null, "{view}");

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
    assert!(
        argv.contains("--disable-slash-commands"),
        "a resumed spec session runs without skills: {argv}"
    );
    for needle in ["add a dark mode", "[q1]: default no", "[q2]: a key"] {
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
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/approve"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let work = Work::new(hub.dir.path());
    let approved = hub.hub.spec_approve(&id, &work, None).unwrap();
    assert_eq!(approved["spec"]["state"], "approved");
    let path = PathBuf::from(approved["spec"]["export_path"].as_str().unwrap());
    let written = std::fs::read(&path).unwrap();
    use sha2::Digest;
    let sha: String = sha2::Sha256::digest(&written)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(approved["spec"]["export_sha"], sha.as_str());
    assert!(
        String::from_utf8(written)
            .unwrap()
            .contains("- **C1**: dark by default")
    );
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({"draft": draft()}))
        .await;
    assert!(failed && said.contains("approved"), "{said}");
    hub.shutdown().await;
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

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_with_nothing_to_ask_goes_from_spec_start_to_an_approved_draft() {
    let hub = TestHub::start().await;
    let (lead, lead_agent) = hub.spec_session("lead the work").await;
    let (session, agent) =
        start_as(&hub, &lead_agent, json!({ "request": "add a dark mode" })).await;
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": draft() }))
        .await;
    assert!(failed && said.contains("name is missing"), "{said}");
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_draft",
            json!({"name": "dark-mode", "request": "add a dark mode", "draft": draft()}),
        )
        .await;
    assert!(!failed, "{said}");
    let id = spec_id(&said);
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["state"], "ready", "{view}");
    assert_eq!(view["spec"]["request"], "add a dark mode");
    assert_eq!(view["spec"]["posted_by_session"], lead.as_str());
    assert_eq!(view["session"]["id"], session.as_str());
    assert_eq!(view["session"]["name"], "spec-dark-mode");
    assert_eq!(view["questions"], json!([]));
    assert_eq!(view["draft"]["version"], 1);
    let (view, _) = hub.approved(&id).await;
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_asks_as_many_questions_as_it_needs_over_its_rounds() {
    let hub = TestHub::start().await;
    let (_, agent) = hub.spec_session("build it").await;
    let round = |from: usize, to: usize| -> Vec<Value> {
        (from..to)
            .map(|i| question(&format!("q{i}"), &format!("theme {i}")))
            .collect()
    };
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "many", "request": "build it", "questions": round(0, 30)}),
        )
        .await;
    assert!(!failed, "{said}");
    let id = spec_id(&said);
    for (from, to) in [(30, 37), (37, 38)] {
        hub.post(&format!("/api/specs/{id}/submit"), json!({}))
            .await;
        let (failed, said) = hub
            .tool(&agent, "spec_ask", json!({ "questions": round(from, to) }))
            .await;
        assert!(!failed, "{said}");
    }
    let view = hub.view(&id).await;
    assert_eq!(view["questions"].as_array().unwrap().len(), 38);
    assert_eq!(view["batches"].as_array().unwrap().len(), 3);
    hub.shutdown().await;
}

fn prompt_file(hub: &TestHub, session: &str) -> (String, String) {
    let dir = hub.dir.path().join("state/artifacts").join(session);
    let files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "md"))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    (
        files[0].to_string_lossy().into_owned(),
        std::fs::read_to_string(&files[0]).unwrap(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_interview_reaches_its_session_and_its_resumed_session_by_file() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("build it").await;
    let questions: Vec<Value> = (0..20)
        .map(|i| question(&format!("q{i}"), &format!("theme {i}")))
        .collect();
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "long", "request": "build it", "questions": questions}),
        )
        .await;
    assert!(!failed, "{said}");
    let id = spec_id(&said);
    let words = |i: usize| format!("answer {i} {} end {i}", "x".repeat(3900));
    for i in 0..20 {
        hub.post(
            &format!("/api/specs/{id}/answer"),
            json!({"qid": format!("q{i}"), "own": words(i)}),
        )
        .await;
    }
    let sent = hub
        .post(&format!("/api/specs/{id}/submit"), json!({}))
        .await;
    assert!(sent["delivery"]["delivered"].is_string(), "{sent}");
    let (path, text) = prompt_file(&hub, &session);
    assert!(text.len() > 64 * 1024, "{}", text.len());
    assert!(text.starts_with("Spec answers for long, round 1:"));
    assert!((0..20).all(|i| text.contains(&words(i))));
    support::told(&hub, &session, &[&path]).await;

    hub.post(&format!("/api/sessions/{session}/kill"), json!({}))
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while hub.view(&id).await["session"]["live"] != json!(false) {
        assert!(Instant::now() < deadline, "the session never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = std::fs::remove_file(hub.dir.path().join("claude.args"));
    let resumed = hub
        .post(&format!("/api/specs/{id}/resume"), json!({}))
        .await;
    let successor = resumed["session"]["id"].as_str().unwrap().to_owned();
    assert_ne!(successor, session);
    hub.launched().await;
    let argv = std::fs::read_to_string(hub.dir.path().join("claude.args")).unwrap();
    let (path, text) = prompt_file(&hub, &successor);
    assert!(argv.contains(&path), "{path} not in {argv}");
    assert!(
        !argv.contains("xxxx"),
        "the interview is on the command line"
    );
    assert!(text.len() > 32 * 1024, "{}", text.len());
    assert!(text.starts_with("You are resuming the spec session for spec long"));
    assert!((0..20).all(|i| text.contains(&words(i))));
    hub.shutdown().await;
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

use flywheel_hub::hub::SpecWork;

pub(crate) struct Work {
    root: PathBuf,
}

impl Work {
    pub(crate) fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
        }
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
}

const LEAD_TEXT: &str = "You are the orchestrator: start sub-sessions for this test.";

impl TestHub {
    fn fresh(&self) {
        let _ = std::fs::remove_file(self.dir.path().join("claude.args"));
    }

    fn args(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("claude.args"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn lead_instructions(&self) {
        let mut tunables = self.hub.tunables();
        tunables.lead_instructions = Some(LEAD_TEXT.to_owned());
        self.hub.set_tunables(tunables);
    }

    async fn view(&self, id: &str) -> Value {
        self.get(&format!("/api/specs/{id}")).await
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

    async fn ready_spec(&self, name: &str) -> (String, String, Agent) {
        let (id, session, agent) = self.answered_spec(name).await;
        let (failed, said) = self
            .tool(&agent, "spec_draft", json!({ "draft": draft() }))
            .await;
        assert!(!failed, "{said}");
        (id, session, agent)
    }

    async fn approved(&self, id: &str) -> (Value, Agent) {
        self.fresh();
        let view = self
            .hub
            .spec_approve(id, &Work::new(self.dir.path()), None)
            .unwrap();
        (view, self.launched().await)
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

    async fn ended(&self, sid: &str) {
        self.post(&format!("/api/sessions/{sid}/kill"), json!({}))
            .await;
        support::eventually_async("the session to end", Duration::from_secs(30), async || {
            self.session_view(sid)
                .await
                .is_none_or(|v| v["state"] != "running")
        })
        .await;
    }
}

fn model_of(args: &[String]) -> Option<&str> {
    let at = args.iter().position(|a| a == "--model")?;
    args.get(at + 1).map(String::as_str)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_session_launches_without_skills_memory_or_lead_instructions() {
    let hub = TestHub::start().await;
    hub.lead_instructions();
    let (session, agent) = hub.spec_session("from the view").await;
    let args = hub.args();
    assert!(
        args.iter().any(|a| a == "--disable-slash-commands"),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.contains(LEAD_TEXT)), "{args:?}");
    assert_eq!(
        agent
            .env
            .get("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
            .map(String::as_str),
        Some("1")
    );
    let record = hub.get(&format!("/api/sessions/{session}")).await;
    assert_eq!(record["labels"]["fw.spec"], "author", "{record}");

    let (_, child) = start_as(&hub, &agent, json!({"request": "from a session"})).await;
    let args = hub.args();
    assert!(
        args.iter().any(|a| a == "--disable-slash-commands"),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a.contains(LEAD_TEXT)), "{args:?}");
    assert_eq!(
        child
            .env
            .get("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
            .map(String::as_str),
        Some("1")
    );

    hub.fresh();
    let (failed, said) = hub
        .tool(
            &agent,
            "start_session",
            json!({"name": "plain", "prompt": "do one job"}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.launched().await;
    let args = hub.args();
    assert!(
        !args.iter().any(|a| a == "--disable-slash-commands"),
        "a session a spec session starts is no spec session: {args:?}"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_exports_the_spec_and_starts_one_top_level_build_session_with_lead_instructions() {
    let hub = TestHub::start().await;
    hub.lead_instructions();
    let (id, session, _) = hub.ready_spec("dark-mode").await;
    assert_eq!(model_of(&hub.args()), Some("opus"));
    let (view, builder) = hub.approved(&id).await;
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    let export = view["spec"]["export_path"].as_str().unwrap().to_owned();
    assert_eq!(view["export"], export.as_str());
    let build = view["build"]["id"].as_str().unwrap().to_owned();
    assert_eq!(view["spec"]["build_session_id"], build.as_str());
    assert_eq!(view["build"]["name"], "build-dark-mode", "{view}");
    assert_eq!(view["reopenable"], false, "{view}");
    let list = hub.get("/api/specs").await;
    assert_eq!(list[0]["build"], build.as_str(), "{list}");

    let args = hub.args();
    assert!(args.iter().any(|a| a.contains(LEAD_TEXT)), "{args:?}");
    assert!(
        !args.iter().any(|a| a == "--disable-slash-commands"),
        "{args:?}"
    );
    assert!(!builder.env.contains_key("CLAUDE_CODE_DISABLE_AUTO_MEMORY"));
    assert_eq!(model_of(&args), Some("opus"), "{args:?}");
    assert!(
        args.iter()
            .any(|a| a.contains(&format!("Build the approved spec dark-mode at {export}"))),
        "{args:?}"
    );
    let record = hub.get(&format!("/api/sessions/{build}")).await;
    assert_eq!(record["owner"], "operator", "{record}");
    assert_eq!(record["labels"]["fw.spec"], Value::Null, "{record}");
    assert_eq!(
        record["cwd"].as_str().map(PathBuf::from),
        Some(hub.repo.clone())
    );
    support::told(&hub, &session, &["the operator approved spec dark-mode"]).await;

    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/build"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let names = |sessions: &Value| {
        sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["name"].as_str().unwrap().starts_with("build-"))
            .count()
    };
    assert_eq!(names(&hub.get("/api/sessions").await), 1);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_session_that_ended_is_started_again_and_reopen_waits_for_it_to_end() {
    let hub = TestHub::start().await;
    let (id, session, agent) = hub.ready_spec("dark-mode").await;
    let (view, _) = hub.approved(&id).await;
    let first = view["build"]["id"].as_str().unwrap().to_owned();
    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/reopen"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    hub.ended(&first).await;
    assert_eq!(hub.view(&id).await["reopenable"], true);

    hub.fresh();
    let again = hub.post(&format!("/api/specs/{id}/build"), json!({})).await;
    hub.launched().await;
    let second = again["build"]["id"].as_str().unwrap().to_owned();
    assert_ne!(first, second);
    assert!(
        again["build"]["name"]
            .as_str()
            .unwrap()
            .starts_with("build-dark-mode"),
        "{again}"
    );
    hub.ended(&second).await;

    let export = PathBuf::from(again["spec"]["export_path"].as_str().unwrap());
    assert!(export.exists());
    let reopened = hub
        .post(&format!("/api/specs/{id}/reopen"), json!({}))
        .await;
    assert_eq!(reopened["spec"]["state"], "writing", "{reopened}");
    assert_eq!(reopened["build"], Value::Null, "{reopened}");
    assert!(!export.exists(), "reopen removes the exported spec");
    support::told(&hub, &session, &["reopened spec dark-mode"]).await;
    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/build"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": draft() }))
        .await;
    assert!(!failed, "{said}");
    let (view, _) = hub.approved(&id).await;
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    assert_ne!(view["build"]["id"], second.as_str());
    hub.shutdown().await;
}

impl TestHub {
    async fn scrap(&self, id: &str) -> (StatusCode, Value) {
        self.call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/scrap"),
            None,
        )
        .await
    }

    async fn asked_spec(&self, name: &str) -> (String, String, Agent) {
        let (session, agent) = self.spec_session("build it").await;
        let (failed, said) = self
            .tool(
                &agent,
                "spec_ask",
                json!({"name": name, "request": "build it",
                       "questions": [question("q1", "default")]}),
            )
            .await;
        assert!(!failed, "{said}");
        (spec_id(&said), session, agent)
    }

    fn spec_rows(&self) -> i64 {
        let conn =
            rusqlite::Connection::open(self.dir.path().join("state").join("specs.db")).unwrap();
        [
            "specs",
            "spec_questions",
            "spec_messages",
            "spec_drafts",
            "spec_batches",
            "spec_posters",
        ]
        .iter()
        .map(|t| {
            conn.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        })
        .sum()
    }

    async fn spec_holds(&self) -> Value {
        self.get("/api/holds?kind=spec").await["count"].clone()
    }

    async fn scrapped(&self, id: &str, session: &str, agent: &Agent) {
        let (status, out) = self.scrap(id).await;
        assert_eq!(status, StatusCode::OK, "{out}");
        assert_eq!(out["scrapped"], id, "{out}");
        assert!(self.session_view(session).await.is_none(), "{session}");
        assert_eq!(self.spec_rows(), 0, "{id} left rows");
        assert_eq!(self.get("/api/specs").await, json!([]));
        assert_eq!(self.spec_holds().await, 0);
        let (status, _) = self
            .call(reqwest::Method::GET, &format!("/api/specs/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let process = Path::new("/proc").join(&agent.env["FAKE_PID"]);
        support::eventually_async("the author to exit", Duration::from_secs(30), async || {
            !process.exists()
        })
        .await;
        self.fresh();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scrap_in_every_state_before_approve_ends_the_author_and_leaves_no_row() {
    let hub = TestHub::start().await;

    let (reading, agent) = hub.spec_session("build it").await;
    assert_eq!(hub.spec_rows(), 1, "its poster is recorded");
    hub.scrapped(&reading, &reading, &agent).await;

    let (id, session, agent) = hub.asked_spec("asking").await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "asking");
    assert_eq!(hub.spec_holds().await, 1);
    hub.scrapped(&id, &session, &agent).await;

    let (id, session, agent) = hub.answered_spec("writing").await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "writing");
    hub.scrapped(&id, &session, &agent).await;

    let (id, session, agent) = hub.ready_spec("ready").await;
    assert_eq!(hub.view(&id).await["spec"]["state"], "ready");
    hub.scrapped(&id, &session, &agent).await;

    let (id, session, agent) = hub.ready_spec("reopened").await;
    let (view, _) = hub.approved(&id).await;
    hub.ended(view["build"]["id"].as_str().unwrap()).await;
    hub.post(&format!("/api/specs/{id}/reopen"), json!({}))
        .await;
    hub.scrapped(&id, &session, &agent).await;

    let (id, session, agent) = hub.asked_spec("authorless").await;
    hub.ended(&session).await;
    assert_eq!(hub.view(&id).await["session"]["live"], false);
    hub.scrapped(&id, &session, &agent).await;

    let (status, _) = hub.scrap(&id).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draft_racing_a_scrap_leaves_no_spec_without_its_author() {
    let hub = TestHub::start().await;
    for bound in [false, true] {
        for i in 0..40u64 {
            hub.fresh();
            let name = format!("race-{bound}-{i}");
            let (target, session) = if bound {
                let (id, session, _) = hub.asked_spec(&name).await;
                (id, session)
            } else {
                let (session, _) = hub.spec_session("build it").await;
                (session.clone(), session)
            };
            let gate = Arc::new(std::sync::Barrier::new(2));
            let (h, g, s) = (Arc::clone(&hub.hub), Arc::clone(&gate), session.clone());
            let args = json!({"name": name, "request": "build it", "draft": draft()});
            let drafter = std::thread::spawn(move || {
                g.wait();
                std::thread::sleep(Duration::from_micros(i * 50));
                h.agent_spec_draft(&s, &args).map_err(|e| e.to_string())
            });
            gate.wait();
            let scrap = hub.hub.spec_scrap(&target).map_err(|e| e.to_string());
            let drafted = drafter.join().unwrap();
            assert!(scrap.is_ok(), "{name}: {scrap:?}");
            assert_eq!(
                hub.get("/api/specs").await,
                json!([]),
                "{name}: draft {drafted:?}"
            );
            assert!(hub.session_view(&session).await.is_none(), "{name}");
        }
    }
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resume_racing_a_scrap_leaves_no_author_without_its_spec() {
    let hub = TestHub::start().await;
    for i in 0..10u64 {
        hub.fresh();
        let (id, session, _) = hub.asked_spec(&format!("resumed-{i}")).await;
        hub.ended(&session).await;
        let gate = Arc::new(std::sync::Barrier::new(2));
        let (h, g, target) = (Arc::clone(&hub.hub), Arc::clone(&gate), id.clone());
        let resumer = std::thread::spawn(move || {
            g.wait();
            h.spec_resume(&target).map_err(|e| e.to_string())
        });
        gate.wait();
        std::thread::sleep(Duration::from_millis(i));
        let scrap = hub.hub.spec_scrap(&id).map_err(|e| e.to_string());
        let resumed = resumer.join().unwrap();
        assert!(scrap.is_ok(), "{i}: {scrap:?}");
        assert_eq!(hub.get("/api/specs").await, json!([]), "{i}: {resumed:?}");
        let sessions = hub.get("/api/sessions").await["sessions"].clone();
        let running: Vec<&Value> = sessions
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["state"] == "running")
            .collect();
        assert!(running.is_empty(), "{i}: {resumed:?} left {running:?}");
    }
    hub.shutdown().await;
}

fn long_request() -> String {
    "\u{1f6e0}".repeat(8000)
}

impl TestHub {
    fn artifact_dirs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dir.path().join("state/artifacts"))
            .map(|found| found.map(|e| e.unwrap().path()).collect())
            .unwrap_or_default()
    }

    fn prompt_files(&self) -> Vec<PathBuf> {
        self.artifact_dirs()
            .iter()
            .flat_map(|dir| std::fs::read_dir(dir).unwrap())
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.starts_with("spec-prompt-")
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn scrap_deletes_the_prompt_files_of_its_spec_and_no_other() {
    let hub = TestHub::start().await;
    let (unasked, _) = hub.spec_session(&long_request()).await;
    let (path, _) = prompt_file(&hub, &unasked);
    let note = Path::new(&path).with_file_name("notes.md");
    std::fs::write(&note, "the author's own file").unwrap();
    let (status, out) = hub.scrap(&unasked).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(hub.prompt_files(), Vec::<PathBuf>::new());
    assert!(note.exists(), "scrap deletes only the spec's prompts");

    let mut specs = Vec::new();
    for name in ["kept", "gone"] {
        let (session, agent) = hub.spec_session("build it").await;
        let questions: Vec<Value> = (0..20)
            .map(|i| question(&format!("q{i}"), &format!("theme {i}")))
            .collect();
        let (failed, said) = hub
            .tool(
                &agent,
                "spec_ask",
                json!({"name": name, "request": "build it", "questions": questions}),
            )
            .await;
        assert!(!failed, "{said}");
        let id = spec_id(&said);
        for i in 0..20 {
            hub.post(
                &format!("/api/specs/{id}/answer"),
                json!({"qid": format!("q{i}"), "own": "x".repeat(3900)}),
            )
            .await;
        }
        hub.post(&format!("/api/specs/{id}/submit"), json!({}))
            .await;
        specs.push((id, session));
    }
    let (kept, _) = prompt_file(&hub, &specs[0].1);
    let (gone, first) = &specs[1];
    hub.ended(first).await;
    hub.fresh();
    hub.post(&format!("/api/specs/{gone}/resume"), json!({}))
        .await;
    hub.launched().await;
    assert_eq!(hub.prompt_files().len(), 3, "answers, answers, resume");
    let (status, out) = hub.scrap(gone).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(hub.prompt_files(), [PathBuf::from(kept)]);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_spec_start_leaves_no_artifacts_dir() {
    let hub = TestHub::start().await;
    let before = hub.artifact_dirs();
    let mode = |bits| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hub.repo, std::fs::Permissions::from_mode(bits)).unwrap();
    };
    mode(0o000);
    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            "/api/specs",
            Some(json!({ "request": long_request(), "folder": hub.repo })),
        )
        .await;
    mode(0o755);
    assert!(!status.is_success(), "{body}");
    assert_eq!(hub.artifact_dirs(), before, "{body}");
    assert_eq!(hub.get("/api/sessions").await["sessions"], json!([]));
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scrap_is_refused_after_approve_and_touches_nothing() {
    let hub = TestHub::start().await;
    let (id, session, _) = hub.ready_spec("built").await;
    let (view, _) = hub.approved(&id).await;
    let build = view["build"]["id"].as_str().unwrap().to_owned();
    for target in [&id, &session] {
        let (status, body) = hub.scrap(target).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
    }
    assert_eq!(hub.view(&id).await["spec"]["state"], "approved");
    for sid in [&session, &build] {
        let record = hub.session_view(sid).await.expect("still there");
        assert_eq!(record["state"], "running", "{record}");
    }
    let (status, _) = hub.scrap(&build).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "a session is no spec");
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/specs/{id}/withdraw"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scrap_and_start_over_starts_a_new_spec_with_the_same_request() {
    let hub = TestHub::start().await;
    let (id, first, _) = hub.asked_spec("again").await;
    let (status, out) = hub.scrap(&id).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(out["request"], "build it");
    hub.fresh();
    let started = hub
        .post(
            "/api/specs",
            json!({"request": out["request"], "folder": out["folder"]}),
        )
        .await;
    assert_ne!(started["session"], first.as_str());
    let agent = hub.launched().await;
    assert!(hub.args().iter().any(|a| a.contains("build it")));
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "again", "request": "build it",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "the name is free again: {said}");
    let view = hub.view(&spec_id(&said)).await;
    assert_ne!(view["spec"]["id"], id.as_str());
    assert_eq!(view["spec"]["request"], "build it");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn scrap_ends_an_authors_successor_but_never_a_session_that_is_no_spec_author() {
    let hub = TestHub::start().await;
    let (id, session, agent) = hub.asked_spec("handed-on").await;
    let name = hub.view(&id).await["session"]["name"].clone();
    hub.fresh();
    let (failed, said) = hub
        .tool(
            &agent,
            "replace_session",
            json!({"to": name, "name": "spec-next", "prompt": "Goal: go on with the spec."}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.rest(&agent).await;
    hub.launched().await;
    let next = support::eventually_async("the successor", Duration::from_secs(30), async || {
        hub.get("/api/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["continues"] == session.as_str())
            .map(|s| s["id"].as_str().unwrap().to_owned())
    })
    .await;
    let (status, out) = hub.scrap(&id).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert!(hub.session_view(&next).await.is_none());

    hub.fresh();
    let workspace = hub.get("/api/workspaces").await["workspaces"][0]["id"].clone();
    let lead = hub
        .post(
            "/api/sessions",
            json!({"workspace_id": workspace, "kind": "claude", "name": "lead"}),
        )
        .await["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let agent = hub.launched().await;
    let (failed, said) = hub
        .tool(
            &agent,
            "spec_ask",
            json!({"name": "by-a-lead", "request": "build it",
                   "questions": [question("q1", "default")]}),
        )
        .await;
    assert!(!failed, "{said}");
    let (status, out) = hub.scrap(&spec_id(&said)).await;
    assert_eq!(status, StatusCode::OK, "{out}");
    assert_eq!(hub.spec_rows(), 0);
    let record = hub.session_view(&lead).await.expect("the lead stays");
    assert_eq!(record["state"], "running", "{record}");
    support::told(&hub, &lead, &["scrapped spec by-a-lead"]).await;
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_draft_tool_takes_a_thin_what_spec_only() {
    let hub = TestHub::start().await;
    let (_, _, agent) = hub.answered_spec("thin").await;
    let mut many = draft();
    many["criteria"] = json!(
        (1..=200)
            .map(|i| json!({"id": format!("C{i}"), "text": format!("visible {}", "x".repeat(500))}))
            .collect::<Vec<_>>()
    );
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": many }))
        .await;
    assert!(!failed, "{said}");
    let mut held = draft();
    held["criteria"][0]["visibility"] = json!("held-out");
    let (failed, said) = hub
        .tool(&agent, "spec_draft", json!({ "draft": held }))
        .await;
    assert!(failed && said.contains("visibility"), "{said}");
    for gone in ["spec_review", "spec_resume", "build_report"] {
        let (failed, said) = hub.tool(&agent, gone, json!({})).await;
        assert!(failed || said.is_empty(), "{gone}: {said}");
    }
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
            none.spec_models.build.as_str()
        ),
        ("opus", "opus")
    );
    let set = load("[specs.models]\nbuild = \"haiku\"\n").unwrap();
    assert_eq!(set.spec_models.spec, "opus");
    assert_eq!(set.spec_models.build, "haiku");
    assert_eq!(set.source("specs.models.build"), Source::File);
    assert_eq!(set.value("specs.models.build"), json!("haiku"));
    assert_eq!(set.tunables().spec_models, set.spec_models);
    let empty = load("[specs.models]\nspec = \"\"\n").unwrap_err();
    assert!(empty.contains("specs.models.spec"), "{empty}");
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_close_spares_the_session_of_an_open_spec() {
    let hub = TestHub::start().await;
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
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.close_idle_after = Some(Duration::from_secs(2));
    hub.hub.set_tunables(tunables);
    hub.rest(&agent).await;
    hub.rest(&control_agent).await;
    support::eventually_async(
        "the idle rule to close the control session",
        Duration::from_secs(60),
        async || hub.session_view(&control).await.is_none(),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let view = hub.session_view(&child).await.expect("the spec session");
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_build_session_that_hands_off_stays_the_specs_build() {
    let hub = TestHub::start().await;
    let (id, _, _) = hub.ready_spec("dark-mode").await;
    let (view, builder) = hub.approved(&id).await;
    let first = view["build"]["id"].as_str().unwrap().to_owned();
    let export = PathBuf::from(view["spec"]["export_path"].as_str().unwrap());
    hub.fresh();
    let (failed, said) = hub
        .tool(
            &builder,
            "replace_session",
            json!({"to": "build-dark-mode", "name": "build-dark-mode-2",
                   "prompt": "Goal: go on building dark-mode."}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.rest(&builder).await;
    hub.launched().await;
    support::eventually_async(
        "the first build session to end",
        Duration::from_secs(30),
        async || {
            hub.session_view(&first)
                .await
                .is_none_or(|v| v["state"] != "running")
        },
    )
    .await;
    let view = hub.view(&id).await;
    let second = view["build"]["id"].as_str().unwrap().to_owned();
    assert_ne!(second, first, "{view}");
    assert_eq!(view["build"]["name"], "build-dark-mode-2", "{view}");
    assert_eq!(view["build"]["live"], true, "{view}");
    assert_eq!(view["spec"]["build_session_id"], second.as_str(), "{view}");
    assert_eq!(view["reopenable"], false, "{view}");
    assert_eq!(view["buildable"], false, "{view}");
    for verb in ["build", "reopen"] {
        let (status, body) = hub
            .call(
                reqwest::Method::POST,
                &format!("/api/specs/{id}/{verb}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{verb}: {body}");
    }
    assert!(export.exists(), "the successor still reads the export");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_operator_picks_the_agent_that_builds_an_approved_spec() {
    use flywheel_hub::agent::SessionKind;
    let hub = TestHub::start().await;
    let (id, _, _) = hub.ready_spec("other-builder").await;
    let work = Work::new(hub.dir.path());
    let refused = hub
        .hub
        .spec_approve(&id, &work, Some(SessionKind::Shell))
        .unwrap_err();
    assert!(refused.to_string().contains("claude, codex or gemini"));
    let view = hub
        .hub
        .spec_approve(&id, &work, Some(SessionKind::Codex))
        .unwrap();
    let build = hub.hub.session(view["build"]["id"].as_str().unwrap());
    assert_eq!(build.unwrap().record.kind, SessionKind::Codex, "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_codex_author_and_builder_run_their_own_role_models() {
    use flywheel_hub::agent::SessionKind;
    let hub = TestHub::start().await;
    let model = |view: &Value, at: &str| {
        let session = hub.hub.session(view[at].as_str().unwrap()).unwrap();
        assert_eq!(session.record.kind, SessionKind::Codex);
        session.record.launch.and_then(|l| l.model)
    };
    let author = async || {
        let body = json!({"request": "x", "folder": hub.repo, "kind": "codex"});
        model(&hub.post("/api/specs", body).await, "session")
    };
    let args_file = hub.dir.path().join("claude.args");
    let launched = async |with: &str| {
        support::eventually_async(with, Duration::from_secs(30), async || {
            std::fs::read_to_string(&args_file)
                .ok()
                .filter(|args| args.lines().any(|a| a.contains(with)))
        })
        .await
    };
    let no_skills = "skills.include_instructions=false";
    let (id, _, _) = hub.ready_spec("codex-built").await;
    launched("").await;
    hub.fresh();
    assert_eq!(author().await, None);
    launched(no_skills).await;
    hub.fresh();
    let mut tunables = hub.hub.tunables();
    tunables.agent_defaults.codex.model = Some("gpt-6.2-sol".into());
    hub.hub.set_tunables(tunables.clone());
    assert_eq!(author().await.as_deref(), Some("gpt-6.2-sol"));
    launched("gpt-6.2-sol").await;
    tunables.agent_defaults.codex_roles.spec = Some("gpt-6.3-astra".into());
    tunables.agent_defaults.codex_roles.build = Some("gpt-6-luna".into());
    hub.hub.set_tunables(tunables);
    assert_eq!(author().await.as_deref(), Some("gpt-6.3-astra"));
    launched("gpt-6.3-astra").await;
    hub.fresh();
    let view = hub
        .hub
        .spec_approve(&id, &Work::new(hub.dir.path()), Some(SessionKind::Codex))
        .unwrap();
    assert_eq!(model(&view["build"], "id").as_deref(), Some("gpt-6-luna"));
    assert!(
        !launched("gpt-6-luna").await.contains(no_skills),
        "a builder keeps the operator's skills"
    );
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_says_why_its_build_did_not_start() {
    let hub = TestHub::start().await;
    let (id, _, _) = hub.ready_spec("no-folder").await;
    std::fs::remove_dir_all(&hub.repo).unwrap();
    let view = hub
        .hub
        .spec_approve(&id, &Work::new(hub.dir.path()), None)
        .unwrap();
    assert_eq!(view["spec"]["state"], "approved", "{view}");
    assert!(
        view["build_error"].as_str().is_some_and(|e| !e.is_empty()),
        "{view}"
    );
    assert_eq!(view["build"], Value::Null, "{view}");
    assert_eq!(view["buildable"], true, "{view}");
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_approved_before_build_sessions_is_neither_reopened_nor_built() {
    let hub = TestHub::start().await;
    let (id, _, _) = hub.ready_spec("old-one").await;
    let (view, _) = hub.approved(&id).await;
    hub.ended(view["build"]["id"].as_str().unwrap()).await;
    let conn = rusqlite::Connection::open(hub.dir.path().join("state").join("specs.db")).unwrap();
    conn.execute(
        "UPDATE specs SET legacy = 1, build_session_id = NULL WHERE id = ?1",
        [&id],
    )
    .unwrap();
    let view = hub.view(&id).await;
    assert_eq!(view["spec"]["legacy"], true, "{view}");
    assert_eq!(view["reopenable"], false, "{view}");
    assert_eq!(view["buildable"], false, "{view}");
    for verb in ["build", "reopen"] {
        let (status, body) = hub
            .call(
                reqwest::Method::POST,
                &format!("/api/specs/{id}/{verb}"),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::CONFLICT, "{verb}: {body}");
    }
    let export = PathBuf::from(view["spec"]["export_path"].as_str().unwrap());
    assert!(export.exists());
    hub.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spec_authors_successor_launches_as_a_spec_author() {
    let hub = TestHub::start().await;
    let (session, agent) = hub.spec_session("hand me on").await;
    let name = hub.get(&format!("/api/sessions/{session}")).await["name"]
        .as_str()
        .unwrap()
        .to_owned();
    hub.fresh();
    let (failed, said) = hub
        .tool(
            &agent,
            "replace_session",
            json!({"to": name, "name": "spec-next", "prompt": "Goal: go on with the spec."}),
        )
        .await;
    assert!(!failed, "{said}");
    hub.rest(&agent).await;
    let successor = hub.launched().await;
    let args = hub.args();
    assert!(
        args.iter().any(|a| a == "--disable-slash-commands"),
        "{args:?}"
    );
    assert_eq!(
        successor
            .env
            .get("CLAUDE_CODE_DISABLE_AUTO_MEMORY")
            .map(String::as_str),
        Some("1")
    );
    let next = support::eventually_async(
        "the successor to record whom it continues",
        Duration::from_secs(30),
        async || {
            hub.get("/api/sessions").await["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["name"] == "spec-next" && s["continues"] == session.as_str())
                .cloned()
        },
    )
    .await;
    assert_eq!(next["labels"]["fw.spec"], "author", "{next}");
    hub.shutdown().await;
}
