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
