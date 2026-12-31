use crate::support;

#[path = "auto_handoff.rs"]
mod auto_handoff;

#[path = "cross_agent.rs"]
mod cross_agent;

use flywheel_hub::agent::{SECRET_HEADER, SESSION_HEADER, claude::project_dir_name};
use flywheel_hub::report;
use flywheel_hub::{Hub, HubOptions, ServerOptions, serve};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep, timeout};

const WAIT: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(2);
const WOULD_HAVE: Duration = Duration::from_millis(4500);

fn fake_claude(bin: &Path, log: &Path) -> PathBuf {
    fake_agent(bin, "claude", log)
}

fn fake_agent(bin: &Path, name: &str, log: &Path) -> PathBuf {
    let path = bin.join(name);
    support::write_script(
        &path,
        &format!(
            "#!/bin/sh\nn='{log}/claude-'\"$FLYWHEEL_HUB_SESSION\"\n\
             for a in \"$@\"; do printf '%s\\000' \"$a\"; done > \"$n.argv\"\n\
             if rm '{log}/spawn-next' 2>/dev/null; then \
             setsid sh -c 'sleep 300; true' /u/.claude/shell-snapshots/t.sh & \
             echo $! > \"$n.bg\"; fi\n\
             env > \"$n.env.tmp\" && mv \"$n.env.tmp\" \"$n.env\"\n\
             stty raw -echo\nprintf '\\033[?2004h'\nexec cat >> \"$n.in\"\n",
            log = log.display()
        ),
    );
    path
}

struct TestHub {
    dir: Option<tempfile::TempDir>,
    root: PathBuf,
    addr: SocketAddr,
    hub: Arc<Hub>,
    http: reqwest::Client,
    stop: Option<oneshot::Sender<()>>,
    server: Option<tokio::task::JoinHandle<std::io::Result<()>>>,
    workspace: Option<String>,
}

impl TestHub {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["repo/.git", "bin", "log"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        Self::open(dir, root, None).await
    }

    async fn open(dir: tempfile::TempDir, root: PathBuf, workspace: Option<String>) -> Self {
        flywheel_hub::install_crypto_provider();
        let mut options = HubOptions::new(root.join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.agents.claude = fake_claude(&root.join("bin"), &root.join("log"))
            .to_string_lossy()
            .into_owned();
        options.agents.codex = root.join("bin/no-codex").to_string_lossy().into_owned();
        options.agents.gemini = root.join("bin/no-agy").to_string_lossy().into_owned();
        options.gemini_home = Some(root.join("gemini-home"));
        options.report_command = Some(vec!["/opt/flywheel/bin/fw".into(), "hub".into()]);
        options.agents.gemini = root.join("bin/no-agy").to_string_lossy().into_owned();
        options.gemini_home = Some(root.join("gemini-home"));
        options.codex_home = Some(root.join("codex-home"));
        options.claude_config_dir = Some(root.join("claude-config"));
        options.queue_typing_quiet = QUIET;
        options.lease_block_secs = 1;
        options.lease_stuck = (Duration::from_secs(10), Duration::from_secs(10));
        options.lease_stuck_look_ms = 200;
        let hub = support::open_hub(options);
        hub.restore_sessions();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server = tokio::spawn(serve(
            listener,
            Arc::clone(&hub),
            ServerOptions::default(),
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            dir: Some(dir),
            root,
            addr,
            hub,
            http: reqwest::Client::new(),
            stop: Some(stop),
            server: Some(server),
            workspace,
        }
    }

    async fn restart(mut self, edit: impl FnOnce(&mut Value)) -> Self {
        let dir = self.dir.take().unwrap();
        let root = self.root.clone();
        let workspace = self.workspace.clone();
        let _ = self.stop.take().unwrap().send(());
        timeout(WAIT, self.server.take().unwrap())
            .await
            .expect("server shut down in time")
            .unwrap()
            .unwrap();
        drop(self);
        let path = root.join("state/state.json");
        let mut doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        edit(&mut doc);
        std::fs::write(&path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
        Self::open(dir, root, workspace).await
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
            .bearer_auth(self.hub.token().expose());
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let (status, value) = self.call(reqwest::Method::POST, path, Some(body)).await;
        assert!(status.is_success(), "{path}: {status} {value}");
        value
    }

    async fn get(&self, path: &str) -> Value {
        let (status, value) = self.call(reqwest::Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {value}");
        value
    }

    async fn session(&self, sid: &str) -> Value {
        self.get(&format!("/api/sessions/{sid}")).await
    }

    async fn named(&self, name: &str) -> Option<Value> {
        self.get("/api/sessions").await["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == name)
            .cloned()
    }

    async fn queue(&self, sid: &str) -> Value {
        self.get(&format!("/api/sessions/{sid}/queue")).await
    }

    async fn claude(&mut self, name: &str, opened_by: Option<&Agent>, extra: Value) -> Agent {
        if self.workspace.is_none() {
            let ws = self
                .post(
                    "/api/workspaces",
                    json!({ "name": "ws", "folders": [self.root.join("repo")] }),
                )
                .await;
            self.workspace = Some(ws["id"].as_str().unwrap().to_owned());
        }
        let mut body = json!({ "workspace_id": self.workspace, "kind": "claude", "name": name,
                               "cols": 100, "rows": 30 });
        if let Some(by) = opened_by {
            body["opened_by"] = json!(by.id);
        }
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        let session = self.post("/api/sessions", body).await;
        let agent = self.agent(&session);
        std::fs::write(&agent.transcript, "").unwrap();
        agent.env(None).await;
        agent
    }

    fn agent(&self, view: &Value) -> Agent {
        assert!(view["id"].is_string(), "not a session: {view}");
        let id = view["id"].as_str().unwrap().to_owned();
        let conversation = view["agent_session_id"].as_str().unwrap().to_owned();
        let project = self
            .root
            .join("claude-config/projects")
            .join(project_dir_name(&self.root.join("repo")));
        std::fs::create_dir_all(&project).unwrap();
        Agent {
            name: view["name"].as_str().unwrap().to_owned(),
            id,
            log: self.root.join("log"),
            transcript: project.join(format!("{conversation}.jsonl")),
            hub: format!("http://{}", self.addr),
            http: self.http.clone(),
        }
    }

    async fn policy(&self, agent: &Agent, policy: &str) {
        let (status, view) = self
            .call(
                reqwest::Method::PUT,
                &format!("/api/sessions/{}/start-policy", agent.id),
                Some(json!({ "policy": policy })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{view}");
    }

    async fn gone(&self, sid: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let (status, view) = self
                .call(reqwest::Method::GET, &format!("/api/sessions/{sid}"), None)
                .await;
            if status == StatusCode::NOT_FOUND {
                return;
            }
            assert!(Instant::now() < deadline, "{sid} stayed on the hub: {view}");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn ended(&self, sid: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let view = self.session(sid).await;
            if view["state"] == "exited" && !view["ended"].is_null() {
                assert!(view["ending"].is_null(), "{view}");
                return view;
            }
            assert!(Instant::now() < deadline, "{sid} never ended: {view}");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn kinds(&self, sid: &str) -> Vec<String> {
        self.get(&format!("/api/telemetry/sessions/{sid}/events?limit=500"))
            .await["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect()
    }

    async fn told(&self, agent: &Agent, needle: &str) {
        let what = format!("{} to be told {needle:?}", agent.name);
        support::eventually_async(&what, WAIT, async || {
            let queued = self.queue(&agent.id).await.to_string();
            let typed = agent.typed();
            if typed.contains(needle) || queued.contains(needle) {
                Ok(())
            } else {
                Err(format!("{typed} {queued}"))
            }
        })
        .await
    }

    async fn not_told(&self, agent: &Agent, needle: &str) {
        sleep(WOULD_HAVE).await;
        let queued = self.queue(&agent.id).await.to_string();
        let typed = agent.typed();
        assert!(
            !typed.contains(needle) && !queued.contains(needle),
            "{} was told {needle:?}: {typed} {queued}",
            agent.name
        );
    }
}

struct Agent {
    name: String,
    id: String,
    log: PathBuf,
    transcript: PathBuf,
    hub: String,
    http: reqwest::Client,
}

impl Agent {
    fn path(&self, ext: &str) -> PathBuf {
        self.log.join(format!("claude-{}.{ext}", self.id))
    }

    async fn env(&self, previous: Option<&str>) -> HashMap<String, String> {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(text) = std::fs::read_to_string(self.path("env")) {
                let env: HashMap<String, String> = text
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                if env
                    .get(report::SECRET_ENV)
                    .is_some_and(|s| Some(s.as_str()) != previous)
                {
                    return env;
                }
            }
            assert!(Instant::now() < deadline, "{} never started", self.name);
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn post_as(&self, path: &str, body: &Value) -> reqwest::Response {
        let env = self.env(None).await;
        self.http
            .post(format!("{}{path}", self.hub))
            .header(SESSION_HEADER, &self.id)
            .header(SECRET_HEADER, &env[report::SECRET_ENV])
            .json(body)
            .send()
            .await
            .unwrap()
    }

    async fn hook(&self, event: &str, mut payload: Value) {
        payload["hook_event_name"] = json!(event);
        let response = self.post_as("/api/telemetry/hook", &payload).await;
        assert_eq!(response.status(), StatusCode::OK, "{event}");
    }

    async fn turn(&self) {
        self.hook("UserPromptSubmit", json!({"prompt": "go"})).await;
        sleep(Duration::from_millis(50)).await;
        self.hook("Stop", json!({})).await;
    }

    async fn tool(&self, name: &str, arguments: Value) -> (bool, String) {
        let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                             "params": {"name": name, "arguments": arguments}});
        let answer: Value = self
            .post_as("/api/telemetry/mcp", &message)
            .await
            .json()
            .await
            .unwrap();
        let result = &answer["result"];
        (
            result["isError"] == true,
            result["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .to_owned(),
        )
    }

    async fn ok(&self, name: &str, arguments: Value) -> String {
        let (error, said) = self.tool(name, arguments).await;
        assert!(!error, "{} {name}: {said}", self.name);
        said
    }

    fn typed(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(self.path("in")).unwrap_or_default()).into_owned()
    }

    async fn typed_has(&self, needle: &str) {
        support::typed_has(&self.path("in"), needle).await;
    }
}

async fn phase_is(hub: &TestHub, sid: &str, want: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let view = hub.session(sid).await;
        if view["ending"]["phase"] == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{sid} never reached {want}: {view}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

fn waiting(view: &Value) -> Vec<String> {
    view["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["state"] != "delivered")
        .map(|i| {
            i["text"]
                .as_str()
                .unwrap()
                .lines()
                .last()
                .unwrap()
                .to_owned()
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_owner_ends_its_sessions_gracefully_and_never_mid_flight() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    std::fs::write(hub.root.join("log/spawn-next"), "").unwrap();
    let idle = hub.claude("idle", Some(&lead), json!({})).await;
    let job: u32 = std::fs::read_to_string(idle.path("bg"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive = |pid: u32| {
        Path::new(&format!("/proc/{pid}")).exists() && {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
            !stat.contains(") Z ")
        }
    };
    assert!(alive(job));
    let busy = hub.claude("busy", Some(&lead), json!({})).await;
    let other = hub.claude("other", Some(&lead), json!({})).await;
    for agent in [&lead, &idle, &busy, &other] {
        agent.turn().await;
    }

    let (error, said) = lead
        .tool("end_session", json!({"to": lead.id, "final_prompt": "x"}))
        .await;
    assert!(
        error && said.contains("ending yourself: no final_prompt"),
        "{said}"
    );
    let (error, said) = lead
        .tool("end_session", json!({"to": "idle", "mode": "force"}))
        .await;
    assert!(error, "{said}");
    assert_eq!(
        said,
        "Not ended: force is operator only (pane menu or fw hub kill)"
    );
    let (error, said) = lead.tool("end_session", json!({"to": "idle"})).await;
    assert!(error && said.contains("needs final_prompt"), "{said}");

    let said = lead
        .ok(
            "end_session",
            json!({"to": "idle", "final_prompt": "Commit and stop.", "close": {"session": "keep"}}),
        )
        .await;
    assert!(said.starts_with("Ending idle (id "), "{said}");
    assert!(said.contains("scheduled, request "), "{said}");
    assert!(said.contains("What I can see would be lost: "), "{said}");
    assert!(
        said.contains(&format!(
            "{job} sh -c sleep 300; true /u/.claude/shell-snapshots/t.sh"
        )),
        "the job outside its terminal's session is named: {said}"
    );
    idle.typed_has("This is your final prompt").await;
    idle.typed_has("Commit and stop.").await;
    assert!(
        idle.typed().contains("From lead in repo"),
        "{}",
        idle.typed()
    );
    phase_is(&hub, &idle.id, "final_turn").await;
    let (error, said) = other
        .tool("message_session", json!({"to": "idle", "text": "hi"}))
        .await;
    assert!(error && said.contains("is ending"), "{said}");
    idle.turn().await;
    let view = hub.ended(&idle.id).await;
    assert_eq!(
        view["ended"]["by"],
        json!({"kind": "session", "id": lead.id})
    );
    assert_eq!(view["ended"]["mode"], "graceful");
    hub.told(&lead, &format!("idle (id {}) ended", idle.id))
        .await;
    let deadline = Instant::now() + WAIT;
    while alive(job) {
        assert!(
            Instant::now() < deadline,
            "the background job outlived its end"
        );
        sleep(Duration::from_millis(100)).await;
    }
    let kinds = hub.kinds(&idle.id).await;
    for kind in ["session.end_requested", "session.ended"] {
        assert!(kinds.iter().any(|k| k == kind), "{kinds:?}");
    }
    assert!(
        hub.kinds(&lead.id)
            .await
            .iter()
            .any(|k| k == "session.ended"),
        "the asker's log has it too"
    );

    busy.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    let said = other
        .ok(
            "message_session",
            json!({"to": "busy", "text": "from other"}),
        )
        .await;
    assert!(said.starts_with("Queued for busy"), "{said}");
    lead.ok(
        "message_session",
        json!({"to": "busy", "text": "from lead"}),
    )
    .await;
    let said = lead
        .ok(
            "end_session",
            json!({"to": "busy", "final_prompt": "Wind down.", "wait_minutes": 30,
                   "close": {"session": "keep"}}),
        )
        .await;
    assert!(said.contains("Set aside 2 messages"), "{said}");
    assert!(said.contains("from other: from other"), "{said}");
    assert!(said.contains("from you: from lead"), "{said}");
    hub.told(&other, "was set aside: busy is ending").await;
    assert_eq!(waiting(&hub.queue(&busy.id).await), ["Wind down."]);
    sleep(WOULD_HAVE).await;
    assert!(
        !busy.typed().contains("Wind down."),
        "a final prompt never interrupts a turn"
    );
    busy.hook("Stop", json!({})).await;
    busy.typed_has("Wind down.").await;
    busy.hook("UserPromptSubmit", json!({"prompt": "Wind down."}))
        .await;
    busy.hook(
        "SubagentStart",
        json!({"agent_id": "sub1", "agent_type": "general-purpose"}),
    )
    .await;
    busy.hook(
        "PreToolUse",
        json!({"agent_id": "sub1", "tool_name": "Bash", "tool_use_id": "t1",
               "tool_input": {"command": "sleep 100"}}),
    )
    .await;
    busy.hook("Stop", json!({})).await;
    phase_is(&hub, &busy.id, "settling").await;
    sleep(WOULD_HAVE).await;
    assert_eq!(
        hub.session(&busy.id).await["state"],
        "running",
        "an open tool call keeps it"
    );
    busy.hook(
        "PostToolUse",
        json!({"agent_id": "sub1", "tool_name": "Bash", "tool_use_id": "t1"}),
    )
    .await;
    sleep(WOULD_HAVE).await;
    assert_eq!(
        hub.session(&busy.id).await["state"],
        "running",
        "a running subagent keeps it"
    );
    busy.hook("SubagentStop", json!({"agent_id": "sub1"})).await;
    sleep(WOULD_HAVE).await;
    assert_eq!(hub.session(&busy.id).await["state"], "running");
    busy.hook(
        "UserPromptSubmit",
        json!({"prompt": "<task-notification>\n<task-id>sub1</task-id>\n</task-notification>"}),
    )
    .await;
    busy.hook("Stop", json!({})).await;
    let view = hub.ended(&busy.id).await;
    assert_eq!(view["ended"]["by"]["id"], lead.id.as_str());
    assert!(waiting(&hub.queue(&busy.id).await).is_empty());

    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/kill", other.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let view = hub.ended(&other.id).await;
    assert_eq!(view["ended"]["by"], json!({"kind": "operator"}));
    assert_eq!(view["ended"]["mode"], "force");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn senders_see_and_cancel_only_their_own_messages_and_priority_goes_first() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let other = hub.claude("other", Some(&lead), json!({})).await;
    let worker = hub.claude("worker", None, json!({})).await;
    for agent in [&lead, &other, &worker] {
        agent.turn().await;
    }
    worker
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    lead.ok("message_session", json!({"to": "worker", "text": "L1"}))
        .await;
    other
        .ok("message_session", json!({"to": "worker", "text": "O1"}))
        .await;
    let said = lead
        .ok(
            "message_session",
            json!({"to": "worker", "text": "LP1", "priority": true}),
        )
        .await;
    assert!(said.contains("as priority"), "{said}");
    assert!(said.contains("#1 in its queue"), "{said}");
    let said = other
        .ok(
            "message_session",
            json!({"to": "worker", "text": "OP1", "priority": true}),
        )
        .await;
    assert!(said.contains("#2 in its queue"), "{said}");
    lead.ok(
        "message_session",
        json!({"to": "worker", "text": "L2", "topic": "later"}),
    )
    .await;
    let view = hub.queue(&worker.id).await;
    assert_eq!(waiting(&view), ["LP1", "OP1", "L1", "O1", "L2"]);
    let id_of = |text: &str| -> String {
        view["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|i| i["text"].as_str().unwrap().ends_with(text))
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        view["items"][0]["from"],
        lead.id.as_str(),
        "the sender is recorded"
    );

    let mine = lead.ok("queued_messages", json!({"to": "worker"})).await;
    assert!(
        mine.starts_with("3 messages of yours wait for worker"),
        "{mine}"
    );
    assert!(mine.contains("5 messages queued in all"), "{mine}");
    assert!(
        mine.contains(&format!("{} #1 priority, sent", id_of("LP1"))),
        "{mine}"
    );
    assert!(mine.contains(&format!("{} #3 sent", id_of("L1"))), "{mine}");
    assert!(!mine.contains("O1"), "{mine}");
    let theirs = other.ok("queued_messages", json!({"to": "worker"})).await;
    assert!(theirs.starts_with("2 messages of yours wait"), "{theirs}");

    let (error, said) = other
        .tool(
            "cancel_message",
            json!({"to": "worker", "item": id_of("L1")}),
        )
        .await;
    assert!(error && said.contains("not found"), "{said}");
    let said = lead
        .ok(
            "cancel_message",
            json!({"to": "worker", "item": &id_of("L1")[..8]}),
        )
        .await;
    assert!(said.starts_with("Cancelled 1 message of yours"), "{said}");
    let said = lead.ok("cancel_message", json!({"to": "worker"})).await;
    assert!(said.starts_with("Cancelled 2 messages of yours"), "{said}");
    assert!(said.contains("2 messages still queued"), "{said}");
    assert_eq!(waiting(&hub.queue(&worker.id).await), ["OP1", "O1"]);
    assert!(
        hub.kinds(&worker.id)
            .await
            .iter()
            .any(|k| k == "queue.cancelled")
    );

    sleep(WOULD_HAVE).await;
    assert!(!worker.typed().contains("OP1"), "never mid-turn");
    worker.hook("Stop", json!({})).await;
    worker.typed_has("OP1").await;
    let deadline = Instant::now() + WAIT;
    while waiting(&hub.queue(&worker.id).await) != ["O1"] {
        assert!(Instant::now() < deadline, "{}", hub.queue(&worker.id).await);
        sleep(Duration::from_millis(50)).await;
    }
    sleep(WOULD_HAVE).await;
    assert_eq!(waiting(&hub.queue(&worker.id).await), ["O1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_message_on_a_topic_supersedes_the_older_one() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let other = hub.claude("other", Some(&lead), json!({})).await;
    let worker = hub.claude("worker", None, json!({})).await;
    for agent in [&lead, &other, &worker] {
        agent.turn().await;
    }
    worker
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    lead.ok(
        "message_session",
        json!({"to": "worker", "text": "stop the capture", "topic": "ruling:capture"}),
    )
    .await;
    other
        .ok(
            "message_session",
            json!({"to": "worker", "text": "O1", "topic": "ruling:capture"}),
        )
        .await;
    lead.ok("message_session", json!({"to": "worker", "text": "L2"}))
        .await;
    let first = hub.queue(&worker.id).await["items"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let said = lead
        .ok(
            "message_session",
            json!({"to": "worker", "text": "keep capturing until 12:00", "topic": "ruling:capture"}),
        )
        .await;
    assert!(said.starts_with("Replaced your unread message"), "{said}");
    assert!(said.contains("still #1 in its queue"), "{said}");
    let (_, replaced) = said
        .split_once("--- replaced, unread ---\n")
        .expect("the replaced text is shown");
    assert!(replaced.contains("stop the capture"), "{said}");
    assert!(!replaced.contains("From "), "no sender header: {said}");
    let view = hub.queue(&worker.id).await;
    assert_eq!(
        waiting(&view),
        ["keep capturing until 12:00", "O1", "L2"],
        "{view}"
    );
    assert_eq!(view["items"][0]["id"], first.as_str());
    assert_eq!(view["items"][0]["topic"], "ruling:capture");
    assert!(
        !view.to_string().contains("stop the capture"),
        "the old text is gone"
    );
    log_has(&hub, "message", &["message.superseded"]).await;
    let log = hub
        .get(&format!(
            "/api/log?filter=kind%3Dmessage.superseded%20session%3D{}",
            worker.id
        ))
        .await;
    let event = &log["events"][0];
    assert_eq!(event["body"]["from"], lead.id.as_str(), "{log}");
    assert_eq!(event["body"]["topic"], "ruling:capture");
    assert_eq!(event["body"]["replaced"], true);
    let mine = lead.ok("queued_messages", json!({})).await;
    assert!(mine.starts_with("2 messages of yours wait"), "{mine}");
    assert!(mine.contains("worker (id"), "{mine}");
    assert!(mine.contains("topic ruling:capture, sent"), "{mine}");

    worker.hook("Stop", json!({})).await;
    worker.typed_has("keep capturing until 12:00").await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    let said = lead
        .ok(
            "message_session",
            json!({"to": "worker", "text": "capture done: stop", "topic": "ruling:capture"}),
        )
        .await;
    assert!(said.contains("this one says it supersedes it"), "{said}");
    let view = hub.queue(&worker.id).await;
    let text = view["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["text"].as_str().unwrap().ends_with("capture done: stop"))
        .unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("From lead"), "{text}");
    assert!(lines[2].starts_with("superseded: ruling:capture"), "{text}");

    let (error, said) = lead
        .tool(
            "message_session",
            json!({"to": "worker", "text": "x", "topic": "has space"}),
        )
        .await;
    assert!(error && said.contains("topic"), "{said}");

    let path = format!("/api/sessions/{}/queue", worker.id);
    for text in ["op first", "op second"] {
        let (status, _) = hub
            .call(
                reqwest::Method::POST,
                &path,
                Some(json!({"text": text, "topic": "ruling:capture"})),
            )
            .await;
        assert!(status.is_success());
    }
    let waiting = waiting(&hub.queue(&worker.id).await);
    assert!(waiting.iter().any(|t| t == "op second"), "{waiting:?}");
    assert!(!waiting.iter().any(|t| t == "op first"), "{waiting:?}");
    assert!(
        waiting.iter().any(|t| t.ends_with("capture done: stop")),
        "the lead's message on the same topic stays: {waiting:?}"
    );
}

async fn log_has(hub: &TestHub, family: &str, kinds: &[&str]) -> Vec<String> {
    let deadline = Instant::now() + WAIT;
    loop {
        let found: Vec<String> = hub
            .get(&format!("/api/log?filter=kind%3D{family}&limit=1000"))
            .await["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_owned())
            .collect();
        if kinds.iter().all(|k| found.iter().any(|f| f == k)) {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "want {kinds:?}, log has {found:?}"
        );
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leases_wait_in_line_wake_a_long_wait_and_end_with_their_holder() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let w1 = hub.claude("w1", Some(&lead), json!({})).await;
    let w2 = hub.claude("w2", Some(&lead), json!({})).await;
    for agent in [&lead, &w1, &w2] {
        agent.turn().await;
    }
    let said = w1
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:quiet", "note": "bench"}),
        )
        .await;
    assert!(said.starts_with("Granted l"), "{said}");
    let said = w2
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:quiet"}),
        )
        .await;
    assert!(said.starts_with("Not free: held by l"), "{said}");
    assert!(said.contains("w1"), "{said}");
    let said = w2
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:quiet", "wait_secs": 1}),
        )
        .await;
    assert!(said.starts_with("Not free"), "{said}");
    assert!(
        hub.get("/api/leases").await["waiters"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let said = w2
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:quiet", "wait_secs": 600}),
        )
        .await;
    assert!(said.starts_with("Waiting: #1 in line"), "{said}");
    let (error, said) = w2
        .tool(
            "lease",
            json!({"action": "release", "resource": "cpu:quiet"}),
        )
        .await;
    assert!(!error && said.starts_with("Stopped waiting"), "{said}");
    w2.ok(
        "lease",
        json!({"action": "acquire", "resource": "cpu:quiet", "wait_secs": 600}),
    )
    .await;
    let lease = hub.get("/api/leases").await["leases"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (error, said) = w2
        .tool("lease", json!({"action": "release", "lease": lease}))
        .await;
    assert!(error && said.contains("held by"), "{said}");
    let said = w1
        .ok(
            "lease",
            json!({"action": "release", "resource": "cpu:quiet"}),
        )
        .await;
    assert!(said.starts_with("Released l"), "{said}");
    w2.typed_has("your lease on cpu:quiet (exclusive) is granted")
        .await;
    let list = lead.ok("lease", json!({"action": "list"})).await;
    assert!(list.contains("cpu:quiet w2 (exclusive"), "{list}");

    let (status, got) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(json!({"resource": "node:x", "ttl_secs": 60, "holder": {
                "host": flywheel_hub::machines::host_name(), "pid": 999_999_999u32,
                "label": "gone"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let deadline = Instant::now() + WAIT;
    while hub.get("/api/leases?resource=node:x").await["leases"]
        .as_array()
        .is_some_and(|l| !l.is_empty())
    {
        assert!(Instant::now() < deadline, "the dead process's lease stayed");
        sleep(Duration::from_millis(100)).await;
    }

    let (status, _) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{}", w2.id),
            None,
        )
        .await;
    assert!(status.is_success());
    assert!(
        hub.get("/api/leases").await["leases"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    log_has(
        &hub,
        "lease",
        &[
            "lease.granted",
            "lease.waiting",
            "lease.cancelled",
            "lease.released",
            "lease.dropped",
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_asking_for_a_lease_its_ancestor_holds_fails_at_once() {
    let hub = TestHub::start().await;
    let host = flywheel_hub::machines::host_name();
    let me = std::process::id();
    let holder = |pid: u32, label: &str| {
        json!({"host": host, "pid": pid,
               "started": flywheel_hub::hub::leases::process_start(pid),
               "label": label})
    };
    let (status, got) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(json!({"resource": "cpu:test-suite", "ttl_secs": 60,
                        "holder": holder(me, "check.sh")})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let started = Instant::now();
    let (status, got) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(
                json!({"resource": "cpu:test-suite", "ttl_secs": 60, "wait_secs": 3600,
                        "block_secs": 5, "holder": holder(child.id(), "fw eval")}),
            ),
        )
        .await;
    let _ = child.kill();
    let _ = child.wait();
    assert!(started.elapsed() < Duration::from_secs(15), "it waited");
    assert!(status.is_client_error(), "{status} {got}");
    let text = got.to_string();
    assert!(
        text.contains("already held by your ancestor") && text.contains(&format!("pid {me}")),
        "{text}"
    );
    assert!(
        hub.get("/api/leases").await["waiters"]
            .as_array()
            .unwrap()
            .is_empty(),
        "it never joined the line"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_wait_that_runs_out_names_who_holds_it() {
    let hub = TestHub::start().await;
    let mut holder = std::process::Command::new("sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let (status, got) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(
                json!({"resource": "cpu:test-suite", "ttl_secs": 600, "holder": {
                "host": flywheel_hub::machines::host_name(), "pid": holder.id(),
                "label": "scripts/check.sh in /x"}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let args: Vec<String> = [
        "lease",
        "acquire",
        "cpu:test-suite",
        "--wait",
        "2s",
        "--url",
        &format!("http://{}", hub.addr),
        "--token",
        hub.hub.token().expose(),
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let started = Instant::now();
    let (code, err) = tokio::task::spawn_blocking(move || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = flywheel_hub::cli::run(&args, &mut out, &mut err);
        (code, String::from_utf8_lossy(&err).into_owned())
    })
    .await
    .unwrap();
    let _ = holder.kill();
    let _ = holder.wait();
    assert_ne!(code, 0, "{err}");
    assert!(started.elapsed() < Duration::from_secs(30), "{err}");
    assert!(
        err.contains("no lease on cpu:test-suite within")
            && err.contains(&format!(
                "held by scripts/check.sh in /x (pid {}",
                holder.id()
            )),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stuck_lease_holder_is_on_needs_you_and_released_from_there() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let w1 = hub.claude("w1", Some(&lead), json!({})).await;
    for agent in [&lead, &w1] {
        agent.turn().await;
    }
    lead.ok(
        "watch",
        json!({"filter": "children kind=lease", "prompt": "a lease your worker waits on is stuck"}),
    )
    .await;
    use std::os::unix::process::CommandExt;
    let mut holder = std::process::Command::new("sh")
        .args(["-c", "sleep 300 & wait"])
        .process_group(0)
        .spawn()
        .unwrap();
    let (status, got) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(
                json!({"resource": "cpu:test-suite", "ttl_secs": 600, "holder": {
                "host": flywheel_hub::machines::host_name(), "pid": holder.id(),
                "started": flywheel_hub::hub::leases::process_start(holder.id()),
                "label": "scripts/check.sh"}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{got}");
    let said = w1
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:test-suite", "wait_secs": 600}),
        )
        .await;
    assert!(said.starts_with("Waiting"), "{said}");
    let hold = || async {
        let deadline = Instant::now() + WAIT;
        loop {
            let holds = hub.get("/api/holds").await;
            let found = holds["groups"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|g| g["holds"].as_array().unwrap().clone())
                .find(|h| h["cause"] == "lease cpu:test-suite stuck");
            if let Some(found) = found {
                return found;
            }
            assert!(Instant::now() < deadline, "no stuck hold: {holds}");
            sleep(Duration::from_millis(100)).await;
        }
    };
    let found = hold().await;
    assert_eq!(found["kind"], "awaiting_approval", "{found}");
    assert_eq!(found["session"].as_str(), Some(w1.id.as_str()), "{found}");
    let question = found["question"].as_str().unwrap();
    for needle in ["scripts/check.sh", "sleep 300", "w1 waits", "no history"] {
        assert!(question.contains(needle), "{needle}: {question}");
    }
    assert_eq!(found["answers"], json!(["release", "keep waiting"]));
    let leases = hub.session(&w1.id).await["leases"].clone();
    assert_eq!(
        leases["stuck"][0]["lease"]["resource"], "cpu:test-suite",
        "{leases}"
    );
    log_has(&hub, "lease", &["lease.stuck"]).await;
    lead.typed_has("a lease your worker waits on is stuck")
        .await;

    let answer = |id: String, answer: &'static str| {
        let hub = &hub;
        async move {
            hub.call(
                reqwest::Method::POST,
                "/api/holds/answer",
                Some(json!({"holds": [id], "answer": answer})),
            )
            .await
        }
    };
    let id = found["id"].as_str().unwrap().to_owned();
    let (status, got) = answer(id.clone(), "keep waiting").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert!(got.to_string().contains("keeping"), "{got}");
    let holds = hub.get("/api/holds").await.to_string();
    assert!(!holds.contains("cpu:test-suite stuck"), "{holds}");
    let again = hold().await;
    let (status, got) = answer(again["id"].as_str().unwrap().to_owned(), "release").await;
    assert_eq!(status, StatusCode::OK, "{got}");
    assert!(got.to_string().contains("SIGTERM"), "{got}");
    let deadline = Instant::now() + WAIT;
    while holder.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the holder still runs");
        sleep(Duration::from_millis(50)).await;
    }
    w1.typed_has("your lease on cpu:test-suite (exclusive) is granted")
        .await;
    log_has(&hub, "lease", &["lease.broken"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leases_and_waits_outlive_a_restart() {
    let hub = TestHub::start().await;
    let me = json!({"host": flywheel_hub::machines::host_name(), "pid": std::process::id(),
                    "label": "test"});
    let (status, first) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(json!({"resource": "cpu:test-suite", "ttl_secs": 600, "holder": me})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (status, waiting) = hub
        .call(
            reqwest::Method::POST,
            "/api/leases",
            Some(
                json!({"resource": "cpu:test-suite", "wait_secs": 600, "holder": {
                "host": "elsewhere", "pid": 4, "label": "other"}}),
            ),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{waiting}");
    let waiter = waiting["waiter"]["id"].as_str().unwrap().to_owned();
    let hub = hub.restart(|_| {}).await;
    let view = hub.get("/api/leases").await;
    assert_eq!(view["leases"][0]["id"], first["lease"]["id"], "{view}");
    assert_eq!(view["waiters"][0]["id"], waiter.as_str(), "{view}");
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!(
                "/api/leases/{}/release",
                first["lease"]["id"].as_str().unwrap()
            ),
            Some(json!({"holder": me})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let got = hub
        .get(&format!("/api/leases/waiters/{waiter}?wait=1"))
        .await;
    assert_eq!(got["state"], "granted", "{got}");
    assert_eq!(got["lease"]["holder"]["host"], "elsewhere");
    let id = got["lease"]["id"].as_str().unwrap();
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/leases/{id}/release"),
            Some(json!({"holder": me})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, broken) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/leases/{id}/release"),
            Some(json!({"break": true})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{broken}");
    log_has(&hub, "lease", &["lease.broken"]).await;
}

fn git(dir: &Path, args: &[&str]) -> String {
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
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_burst_of_messages_to_a_busy_session_is_one_prompt() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    let busy = hub.claude("busy", None, json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    for agent in [&lead, &busy, &other] {
        agent.turn().await;
    }
    busy.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    let said = lead
        .ok("message_session", json!({"to": "busy", "text": "one"}))
        .await;
    assert!(said.starts_with("Queued for busy"), "{said}");
    let said = lead
        .ok("message_session", json!({"to": "busy", "text": "two"}))
        .await;
    assert!(said.contains("joined to your unread message"), "{said}");
    let said = lead
        .ok("message_session", json!({"to": "busy", "text": "two"}))
        .await;
    assert!(said.contains("not added again"), "{said}");
    other
        .ok("message_session", json!({"to": "busy", "text": "three"}))
        .await;
    let view = hub.queue(&busy.id).await;
    assert_eq!(waiting(&view), ["two", "three"], "one item per sender");
    let joined = view["items"][0]["text"].as_str().unwrap();
    assert!(
        joined.ends_with("one\n\n-- and then, from the same session:\n\ntwo"),
        "{joined}"
    );
    assert_eq!(joined.matches("From lead").count(), 1, "{joined}");
    busy.hook("Stop", json!({})).await;
    busy.typed_has("-- and then, from the same session:").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_requested_review_starts_a_reviewer_child_at_the_head() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let mut shas = Vec::new();
    for n in 0..3 {
        std::fs::write(repo.join("f"), format!("{n}\n")).unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-q", "-m", &format!("c{n}")]);
        shas.push(git(&repo, &["rev-parse", "HEAD"]));
    }
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;

    let (error, said) = lead
        .tool("request_review", json!({"base": shas[2], "head": shas[0]}))
        .await;
    assert!(error && said.contains("not an ancestor"), "{said}");

    let said = lead
        .ok(
            "request_review",
            json!({"base": shas[0], "head": "main", "focus": "f counts up"}),
        )
        .await;
    let short = &shas[2][..8];
    assert!(
        said.starts_with(&format!("Started reviewer review-{short} (id ")),
        "{said}"
    );
    assert!(said.contains("(2 commits)"), "{said}");
    let reviewer = hub
        .named(&format!("review-{short}"))
        .await
        .expect("the reviewer session");
    assert_eq!(reviewer["opened_by"], lead.id.as_str(), "{reviewer}");
    let dir = PathBuf::from(reviewer["worktree"]["path"].as_str().unwrap());
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), shas[2]);
    let watches = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    assert_eq!(
        watches["watches"][0]["filter"]["children"],
        lead.id.as_str(),
        "{watches}"
    );

    let branch = reviewer["worktree"]["branch"].as_str().unwrap().to_owned();
    hub.agent(&reviewer).turn().await;
    lead.ok(
        "end_session",
        json!({"to": reviewer["name"], "mode": "at_rest"}),
    )
    .await;
    let deadline = Instant::now() + WAIT;
    while dir.exists() || !git(&repo, &["branch", "--list", &branch]).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the review worktree or its branch stayed; its branch sits on the reviewed head, so it goes too"
        );
        sleep(Duration::from_millis(100)).await;
    }
    let listed = git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains(dir.to_str().unwrap()), "{listed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_review_start_skips_the_lifetime_cap_but_not_the_running_cap() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let mut shas = Vec::new();
    for n in 0..3 {
        std::fs::write(repo.join("f"), format!("{n}\n")).unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-q", "-m", &format!("c{n}")]);
        shas.push(git(&repo, &["rev-parse", "HEAD"]));
    }
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;
    let limit = |change: &dyn Fn(&mut flywheel_hub::config::AgentStarts)| {
        let mut tunables = hub.hub.tunables();
        change(&mut tunables.agent_starts);
        hub.hub.set_tunables(tunables);
    };
    let made = || async { hub.session(&lead.id).await["starts_made"].clone() };

    lead.ok(
        "start_session",
        json!({"name": "worker", "prompt": "Goal: x"}),
    )
    .await;
    assert_eq!(made().await, 1);
    limit(&|l| l.max_total = 1);
    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "more", "prompt": "Goal: y"}),
        )
        .await;
    assert!(error && said.contains("agent_starts.max_total"), "{said}");

    let said = lead
        .ok("request_review", json!({"base": shas[0], "head": shas[1]}))
        .await;
    assert!(said.starts_with("Started reviewer review-"), "{said}");
    assert_eq!(made().await, 1, "a review start is not counted");
    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "more", "prompt": "Goal: y"}),
        )
        .await;
    assert!(error && said.contains("agent_starts.max_total"), "{said}");

    limit(&|l| {
        l.max_total = 40;
        l.max_running = 2;
    });
    let (error, said) = lead
        .tool("request_review", json!({"base": shas[1], "head": shas[2]}))
        .await;
    assert!(error && said.contains("agent_starts.max_running"), "{said}");
    assert_eq!(made().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reviewer_worktree_stays_when_kept_or_shared_with_a_live_session() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let mut shas = Vec::new();
    for n in 0..3 {
        std::fs::write(repo.join("f"), format!("{n}\n")).unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-q", "-m", &format!("c{n}")]);
        shas.push(git(&repo, &["rev-parse", "HEAD"]));
    }
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;

    async fn review(hub: &TestHub, lead: &Agent, base: &str, head: &str) -> (Value, PathBuf) {
        lead.ok("request_review", json!({"base": base, "head": head}))
            .await;
        let short = &head[..8];
        let reviewer = hub
            .named(&format!("review-{short}"))
            .await
            .expect("the reviewer session");
        let dir = PathBuf::from(reviewer["worktree"]["path"].as_str().unwrap());
        hub.agent(&reviewer).turn().await;
        (reviewer, dir)
    }
    async fn closed(hub: &TestHub, id: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        loop {
            let view = hub.session(id).await;
            if !view["ended"]["close"].is_null() {
                break view["ended"]["close"].clone();
            }
            assert!(Instant::now() < deadline, "no close recorded: {view}");
            sleep(Duration::from_millis(100)).await;
        }
    }

    let (kept, kept_dir) = review(&hub, &lead, &shas[0], &shas[1]).await;
    lead.ok(
        "end_session",
        json!({"to": kept["name"], "mode": "at_rest",
               "close": {"worktree": "keep", "build": "clean", "session": "keep"}}),
    )
    .await;
    let close = closed(&hub, kept["id"].as_str().unwrap()).await;
    assert_eq!(close["worktree"]["outcome"], "kept", "{close}");
    assert!(
        kept_dir.exists(),
        "an explicit keep keeps the review worktree"
    );

    let (shared, shared_dir) = review(&hub, &lead, &shas[1], &shas[2]).await;
    lead.ok(
        "start_session",
        json!({"name": "helper", "prompt": "look", "folder": shared_dir}),
    )
    .await;
    assert!(hub.named("helper").await.is_some());
    lead.ok(
        "end_session",
        json!({"to": shared["name"], "mode": "at_rest", "close": {"session": "keep"}}),
    )
    .await;
    let close = closed(&hub, shared["id"].as_str().unwrap()).await;
    assert_eq!(close["worktree"]["outcome"], "refused", "{close}");
    assert!(
        close["worktree"]["why"]
            .as_str()
            .is_some_and(|w| w.contains("helper")),
        "{close}"
    );
    assert!(shared_dir.exists(), "a live session still works there");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_requested_reviewer_is_not_the_author_of_the_head_it_was_cut_at() {
    let mut hub = TestHub::start().await;
    let repo = repo_with_commit(&hub, "init").unwrap();
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub
        .claude(
            "worker",
            Some(&lead),
            json!({"worktree": {"task": "feat-a"}}),
        )
        .await;
    for agent in [&lead, &worker] {
        agent.turn().await;
    }

    let wt = PathBuf::from(
        hub.session(&worker.id).await["worktree"]["path"]
            .as_str()
            .unwrap(),
    );
    std::fs::write(wt.join("f"), "w\n").unwrap();
    git(&wt, &["commit", "-q", "-am", "w1"]);
    let own = git(&wt, &["rev-parse", "HEAD"]);
    let said = worker
        .ok(
            "record_review",
            json!({"base": base, "head": own, "verdict": "READY"}),
        )
        .await;
    assert!(said.contains("you are its author"), "{said}");

    let pinned = hub
        .claude(
            "pinned",
            Some(&lead),
            json!({"worktree": {"task": "feat-b", "base": base}}),
        )
        .await;
    pinned.turn().await;
    let pt = PathBuf::from(
        hub.session(&pinned.id).await["worktree"]["path"]
            .as_str()
            .unwrap(),
    );
    std::fs::write(pt.join("f"), "p\n").unwrap();
    git(&pt, &["commit", "-q", "-am", "p1"]);
    let pinned_head = git(&pt, &["rev-parse", "HEAD"]);
    let said = pinned
        .ok(
            "record_review",
            json!({"base": base, "head": pinned_head, "verdict": "READY"}),
        )
        .await;
    assert!(said.contains("you are its author"), "{said}");

    lead.ok(
        "replace_session",
        json!({"to": "worker", "name": "worker-2", "prompt": "Carry on.",
               "final_prompt": "Wrap up.", "worktree": {"task": "feat-a2", "base": own}}),
    )
    .await;
    worker.typed_has("Wrap up.").await;
    worker.turn().await;
    hub.gone(&worker.id).await;
    let next = hub.named("worker-2").await.expect("the successor started");
    let next = hub.agent(&next);
    next.env(None).await;
    next.turn().await;
    let said = next
        .ok(
            "record_review",
            json!({"base": base, "head": own, "verdict": "READY"}),
        )
        .await;
    assert!(said.contains("you are its author"), "{said}");

    std::fs::write(repo.join("f"), "1\n").unwrap();
    git(&repo, &["commit", "-q", "-am", "c1"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    lead.ok("request_review", json!({"base": base, "head": head}))
        .await;
    let view = hub
        .named(&format!("review-{}", &head[..8]))
        .await
        .expect("the reviewer session");
    let dir = PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    assert_eq!(git(&dir, &["rev-parse", "HEAD"]), head);
    let reviewer = hub.agent(&view);
    reviewer.env(None).await;
    reviewer.turn().await;
    let said = reviewer
        .ok(
            "record_review",
            json!({"base": base, "head": head, "verdict": "READY"}),
        )
        .await;
    assert!(!said.contains("you are its author"), "{said}");
    let said = lead
        .ok(
            "check_reviewed",
            json!({"range": format!("{base}..{head}")}),
        )
        .await;
    assert!(said.starts_with("ok: all 1 commit"), "{said}");

    std::fs::write(repo.join("f"), "2\n").unwrap();
    git(&repo, &["commit", "-q", "-am", "c2"]);
    let next_head = git(&repo, &["rev-parse", "HEAD"]);
    lead.ok("request_review", json!({"base": head, "head": next_head}))
        .await;
    let view = hub
        .named(&format!("review-{}", &next_head[..8]))
        .await
        .expect("the second reviewer");
    let handing = hub.agent(&view);
    handing.env(None).await;
    handing.turn().await;
    handing
        .ok(
            "handoff",
            json!({"prompt": "Finish the review.", "name": "review-on", "reason": "Long context"}),
        )
        .await;
    let (status, on) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/continue", handing.id),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{on}");
    let on = hub.agent(&on);
    on.env(None).await;
    on.turn().await;
    let said = on
        .ok(
            "record_review",
            json!({"base": head, "head": next_head, "verdict": "READY"}),
        )
        .await;
    assert!(!said.contains("you are its author"), "{said}");
    let said = lead
        .ok(
            "check_reviewed",
            json!({"range": format!("{head}..{next_head}")}),
        )
        .await;
    assert!(said.starts_with("ok: all 1 commit"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_gets_three_review_rounds_then_goes_to_the_operator() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let mut shas = Vec::new();
    for n in 0..5 {
        std::fs::write(repo.join("f"), format!("{n}\n")).unwrap();
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-q", "-m", &format!("c{n}")]);
        shas.push(git(&repo, &["rev-parse", "HEAD"]));
    }
    let lead = hub.claude("lead", None, json!({})).await;
    let rev = hub.claude("rev", None, json!({})).await;
    for agent in [&lead, &rev] {
        agent.turn().await;
    }
    hub.policy(&lead, "allowed").await;
    let record = |head: &str, verdict: &str, findings: Value, follows: Option<&str>| {
        json!({"base": shas[0], "head": head, "verdict": verdict, "findings": findings,
               "follow_up_of": follows})
    };
    let id_of = |said: &str| {
        said["Recorded review ".len()..]
            .split(' ')
            .next()
            .unwrap()
            .to_owned()
    };

    let said = rev
        .ok(
            "record_review",
            record(&shas[1], "NOT_READY", json!({"high": 1}), None),
        )
        .await;
    assert!(said.contains("Round 1 of 3"), "{said}");
    let first = id_of(&said);
    let said = lead
        .ok(
            "request_review",
            json!({"base": shas[0], "head": shas[2], "name": "rr-2"}),
        )
        .await;
    assert!(
        said.contains(&format!("Round 2 of 3: it checks the findings of {first}")),
        "{said}"
    );

    let said = rev
        .ok(
            "record_review",
            record(&shas[2], "NOT_READY", json!({"medium": 1}), Some(&first)),
        )
        .await;
    assert!(said.contains("Round 2 of 3"), "{said}");
    let second = id_of(&said);
    let said = rev
        .ok(
            "record_review",
            record(
                &shas[3],
                "READY_WITH_CHANGES",
                json!({"medium": 1}),
                Some(&second),
            ),
        )
        .await;
    assert!(said.contains("Round 3 of 3 and still not ready"), "{said}");
    let third = id_of(&said);

    let (error, said) = lead
        .tool(
            "request_review",
            json!({"base": shas[0], "head": shas[4], "name": "rr-4"}),
        )
        .await;
    assert!(error && said.contains("has had 3 review rounds"), "{said}");
    assert!(said.contains("ask_operator"), "{said}");
    let said = lead
        .ok(
            "request_review",
            json!({"base": shas[0], "head": shas[4], "name": "rr-4", "extra_round": true}),
        )
        .await;
    assert!(said.contains("Round 4 of 3"), "{said}");

    let said = rev
        .ok(
            "record_review",
            record(
                &shas[4],
                "READY_WITH_CHANGES",
                json!({"low": 2}),
                Some(&third),
            ),
        )
        .await;
    assert!(said.contains("counts as READY for coverage"), "{said}");
    let said = lead
        .ok(
            "check_reviewed",
            json!({"range": format!("{}..{}", shas[0], shas[4])}),
        )
        .await;
    assert!(said.starts_with("ok: all 4 commits"), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reviews_are_recorded_by_sha_and_coverage_says_what_is_missing() {
    let mut hub = TestHub::start().await;
    let proj = hub.root.join("repo/proj");
    std::fs::create_dir_all(&proj).unwrap();
    git(&proj, &["init", "-q", "-b", "main"]);
    let mut shas = Vec::new();
    for n in 0..4 {
        std::fs::write(proj.join("f"), format!("{n}\n")).unwrap();
        git(&proj, &["add", "f"]);
        git(&proj, &["commit", "-q", "-m", &format!("c{n}")]);
        shas.push(git(&proj, &["rev-parse", "HEAD"]));
    }
    std::fs::write(proj.join("REVIEW.md"), "# Review of c1..c2\n\nfine\n").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    let rev = hub.claude("rev", None, json!({})).await;
    for agent in [&lead, &rev] {
        agent.turn().await;
    }
    let repo = proj.to_str().unwrap();
    let said = rev
        .ok(
            "record_review",
            json!({"repo": repo, "base": shas[0], "head": shas[2], "verdict": "READY",
                   "findings": {"low": 2}, "report": "proj/REVIEW.md"}),
        )
        .await;
    assert!(said.starts_with("Recorded review r"), "{said}");
    assert!(said.contains("(2 commits): READY, 2 findings"), "{said}");
    let (error, said) = rev
        .tool(
            "record_review",
            json!({"repo": repo, "base": shas[0], "head": shas[1], "verdict": "READY",
                   "report": "/etc/hostname"}),
        )
        .await;
    assert!(error && said.contains("outside"), "{said}");
    let (error, said) = rev
        .tool(
            "record_review",
            json!({"repo": repo, "base": shas[2], "head": shas[1], "verdict": "READY"}),
        )
        .await;
    assert!(error && said.contains("not an ancestor"), "{said}");

    let said = lead
        .ok(
            "check_reviewed",
            json!({"repo": repo, "range": format!("{}..{}", shas[0], shas[3])}),
        )
        .await;
    assert!(
        said.starts_with("NOT ok: 1 of 3 commits uncovered"),
        "{said}"
    );
    assert!(said.contains("c3: no review"), "{said}");
    let said = lead
        .ok(
            "check_reviewed",
            json!({"repo": repo, "range": format!("{}..{}", shas[0], shas[2])}),
        )
        .await;
    assert!(said.starts_with("ok: all 2 commits"), "{said}");

    let found = hub
        .get(&format!(
            "/api/verdicts?repo={}&sha={}",
            urlencode(repo),
            shas[1]
        ))
        .await;
    let review = &found["reviews"][0];
    assert_eq!(review["verdict"], "READY", "{found}");
    assert_eq!(review["reviewer"], rev.id.as_str());
    let stored = review["report"]["stored"].as_str().unwrap();
    assert!(std::fs::read_to_string(stored).unwrap().contains("fine"));

    let (status, follow) = hub
        .call(
            reqwest::Method::POST,
            "/api/verdicts",
            Some(json!({"repo": repo, "base": shas[1], "head": shas[2],
                        "verdict": "NOT_READY", "follow_up_of": review["id"]})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{follow}");
    let range = format!("{}..{}", shas[0], shas[2]);
    let coverage = hub
        .get(&format!(
            "/api/verdicts/coverage?repo={}&range={range}",
            urlencode(repo)
        ))
        .await;
    assert_eq!(coverage["ok"], false, "{coverage}");
    assert_eq!(coverage["uncovered"][0]["why"], "not_ready");
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/verdicts/{}/retract", follow["id"].as_str().unwrap()),
            Some(json!({"reason": "recorded on the wrong range"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let coverage = hub
        .get(&format!(
            "/api/verdicts/coverage?repo={}&range={range}",
            urlencode(repo)
        ))
        .await;
    assert_eq!(coverage["ok"], true, "{coverage}");
    log_has(
        &hub,
        "verdict",
        &["verdict.recorded", "verdict.coverage", "verdict.retracted"],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_closes_its_worktree_only_when_nothing_is_lost() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub
        .claude(
            "worker",
            Some(&lead),
            json!({"worktree": {"task": "feat-x"}}),
        )
        .await;
    let messy = hub
        .claude(
            "messy",
            Some(&lead),
            json!({"worktree": {"task": "feat-y"}}),
        )
        .await;
    for agent in [&lead, &worker, &messy] {
        agent.turn().await;
    }
    let dir_of = |view: &Value| PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    let wt = dir_of(&hub.session(&worker.id).await);
    std::fs::write(wt.join("STATUS.md"), "# Worker done\n\nshipped x\n").unwrap();
    git(&wt, &["add", "STATUS.md"]);
    git(&wt, &["commit", "-q", "-m", "x"]);
    std::fs::create_dir_all(wt.join("target/debug")).unwrap();
    std::fs::write(wt.join("target/debug/blob"), vec![0u8; 2048]).unwrap();
    let messy_wt = dir_of(&hub.session(&messy.id).await);
    std::fs::write(messy_wt.join("notes.md"), "unsaved").unwrap();

    let said = lead
        .ok(
            "end_session",
            json!({"to": "worker", "mode": "at_rest", "dry_run": true}),
        )
        .await;
    assert!(
        said.contains("NOT merged: 1 commit(s) main lacks"),
        "{said}"
    );
    assert!(
        said.contains("remove: allowed (its branch is kept)"),
        "{said}"
    );
    assert!(said.contains("clean build: allowed"), "{said}");
    assert_eq!(hub.session(&worker.id).await["state"], "running");

    lead.ok(
        "end_session",
        json!({"to": "worker", "mode": "at_rest",
               "close": {"worktree": "remove", "build": "clean", "report": "STATUS.md",
                         "session": "keep"}}),
    )
    .await;
    hub.ended(&worker.id).await;
    let deadline = Instant::now() + WAIT;
    let close = loop {
        let view = hub.session(&worker.id).await;
        if !view["ended"]["close"].is_null() {
            break view["ended"]["close"].clone();
        }
        assert!(Instant::now() < deadline, "no close recorded: {view}");
        sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(close["worktree"]["outcome"], "done", "{close}");
    assert_eq!(close["build"]["outcome"], "done", "{close}");
    assert_eq!(close["report"]["title"], "Worker done", "{close}");
    assert!(!wt.exists());
    assert!(git(&repo, &["branch", "--list", "*feat-x"]).contains("feat-x"));
    let stored = close["report"]["stored"].as_str().unwrap();
    assert!(
        std::fs::read_to_string(stored)
            .unwrap()
            .contains("shipped x")
    );
    let text = hub
        .http
        .get(format!(
            "http://{}/api/sessions/{}/report",
            hub.addr, worker.id
        ))
        .bearer_auth(hub.hub.token().expose())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(text.contains("shipped x"), "{text}");
    let ended = format!("worker (id {}) ended (end request ", worker.id);
    hub.told(&lead, &ended).await;
    lead.typed_has("Closed it: worktree removed").await;
    let typed = lead.typed();
    assert_eq!(
        typed.matches(&format!("(id {})", worker.id)).count(),
        1,
        "one message: {typed}"
    );
    let said = typed
        .lines()
        .find(|l| l.contains(&ended))
        .unwrap_or_default();
    assert!(
        said.contains("has 1 commit not merged") && said.contains("Closed it: worktree removed"),
        "{said}"
    );

    let (status, done) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/close", messy.id),
            Some(json!({"worktree": "remove"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["close"]["worktree"]["outcome"], "refused", "{done}");
    assert!(messy_wt.join("notes.md").exists());
    log_has(&hub, "close", &["close.checked", "close.recorded"]).await;
}

fn repo_with_commit(hub: &TestHub, message: &str) -> std::io::Result<PathBuf> {
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git"))?;
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "0\n")?;
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-q", "-m", message]);
    Ok(repo)
}

async fn commit_in_worktree(hub: &TestHub, agent: &Agent, file: &str) -> std::io::Result<PathBuf> {
    let view = hub.session(&agent.id).await;
    let wt = view["worktree"]["path"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::other(format!("no worktree: {view}")))?;
    std::fs::write(wt.join(file), "work\n")?;
    git(&wt, &["add", file]);
    git(&wt, &["commit", "-q", "-m", file]);
    Ok(wt)
}

async fn close_done(hub: &TestHub, sid: &str) -> Value {
    support::eventually_async("a close recorded", WAIT, async || {
        let close = hub.session(sid).await["ended"]["close"].clone();
        if close.is_null() {
            Err(close)
        } else {
            Ok(close)
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_goes_as_asked_tells_its_caller_nothing() {
    let mut hub = TestHub::start().await;
    let repo = repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let folded = hub
        .claude(
            "folded",
            Some(&lead),
            json!({"worktree": {"task": "feat-f"}}),
        )
        .await;
    for agent in [&lead, &folded] {
        agent.turn().await;
    }
    let wt = commit_in_worktree(&hub, &folded, "f.txt").await.unwrap();
    git(&repo, &["branch", "batch", "feat-f"]);

    lead.ok(
        "end_session",
        json!({"to": "folded", "mode": "at_rest",
               "close": {"worktree": "remove", "session": "keep"}}),
    )
    .await;
    let view = hub.ended(&folded.id).await;
    assert_eq!(view["ended"]["dirty"]["unmerged"], 1, "{view}");
    assert_eq!(view["ended"]["dirty"]["elsewhere"], 1, "{view}");
    let close = close_done(&hub, &folded.id).await;
    assert_eq!(close["worktree"]["outcome"], "done", "{close}");
    assert!(!wt.exists());
    hub.not_told(&lead, "end request ").await;
    let kinds = hub.kinds(&folded.id).await;
    assert!(kinds.iter().any(|k| k == "session.ended"), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_that_leaves_work_at_risk_tells_its_caller_once() {
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let messy = hub
        .claude(
            "messy",
            Some(&lead),
            json!({"worktree": {"task": "feat-m"}}),
        )
        .await;
    for agent in [&lead, &messy] {
        agent.turn().await;
    }
    let wt = commit_in_worktree(&hub, &messy, "m.txt").await.unwrap();
    std::fs::write(wt.join("notes.md"), "unsaved").unwrap();

    lead.ok(
        "end_session",
        json!({"to": "messy", "mode": "at_rest",
               "close": {"worktree": "remove", "session": "keep"}}),
    )
    .await;
    let view = hub.ended(&messy.id).await;
    assert_eq!(view["ended"]["dirty"]["untracked"], 1, "{view}");
    let close = close_done(&hub, &messy.id).await;
    assert_eq!(close["worktree"]["outcome"], "refused", "{close}");
    assert!(wt.join("notes.md").exists());
    let ended = format!("messy (id {}) ended (end request ", messy.id);
    hub.told(&lead, &ended).await;
    lead.typed_has("Closed it: worktree refused").await;
    let typed = lead.typed();
    assert_eq!(
        typed.matches(&format!("(id {})", messy.id)).count(),
        1,
        "one message: {typed}"
    );
    let said = typed
        .lines()
        .find(|l| l.contains(&ended))
        .unwrap_or_default();
    assert!(
        said.contains("Left as it was: ")
            && said.contains("1 untracked file, 1 commit not merged")
            && said.contains("Closed it: worktree refused"),
        "{said}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_exits_before_its_end_is_done_still_tells_its_caller() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    for agent in [&lead, &worker] {
        agent.turn().await;
    }
    worker
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    lead.ok(
        "end_session",
        json!({"to": "worker", "final_prompt": "Wrap up.", "close": {"session": "keep"}}),
    )
    .await;
    hub.hub.kill_session(&worker.id).unwrap();
    hub.ended(&worker.id).await;
    hub.told(
        &lead,
        &format!(
            "worker (id {}) exited on its own before the end was done",
            worker.id
        ),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_starts_in_a_sibling_worktree_of_a_workspace_repo_but_not_of_another() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    let other = hub.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    for dir in [&repo, &other] {
        git(dir, &["init", "-q", "-b", "main"]);
        std::fs::write(dir.join("f"), "0").unwrap();
        git(dir, &["add", "f"]);
        git(dir, &["commit", "-q", "-m", "init"]);
    }
    let add = |dir: &std::path::Path, wt: &std::path::Path, branch: &str| {
        git(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                wt.to_str().unwrap(),
                "main",
            ],
        );
        wt.canonicalize().unwrap()
    };
    let ours = add(&repo, &hub.root.join("repo.worktrees/m6-s1"), "m6-s1");
    let theirs = add(&other, &hub.root.join("other.worktrees/x"), "x");
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;

    let said = lead
        .ok(
            "start_session",
            json!({"name": "w1", "prompt": "build it", "folder": ours}),
        )
        .await;
    assert!(said.contains("w1"), "{said}");
    let w1 = hub.named("w1").await.expect("w1 started");
    assert_eq!(
        w1["cwd"].as_str().map(PathBuf::from),
        Some(ours.clone()),
        "{w1}"
    );

    for refused in [theirs, other.canonicalize().unwrap(), ours.join("sub")] {
        std::fs::create_dir_all(&refused).unwrap();
        let (error, said) = lead
            .tool(
                "start_session",
                json!({"name": "w2", "prompt": "x", "folder": refused}),
            )
            .await;
        assert!(error && said.contains("not part of workspace"), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_starts_in_another_workspace_named_by_the_lead() {
    let mut hub = TestHub::start().await;
    let other = hub.root.join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    std::fs::write(other.join("f"), "0").unwrap();
    git(&other, &["add", "f"]);
    git(&other, &["commit", "-q", "-m", "init"]);
    let other = other.canonicalize().unwrap();
    let (status, infra) = hub
        .call(
            reqwest::Method::POST,
            "/api/workspaces",
            Some(json!({"name": "infra", "repos": [other]})),
        )
        .await;
    assert!(status.is_success(), "{infra}");
    let infra_id = infra["id"].as_str().unwrap().to_owned();
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;

    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "w0", "prompt": "x", "folder": other}),
        )
        .await;
    assert!(error && said.contains("not part of workspace"), "{said}");

    let said = lead
        .ok(
            "start_session",
            json!({"name": "w1", "prompt": "plan it", "workspace": "infra"}),
        )
        .await;
    assert!(said.contains("w1"), "{said}");
    let w1 = hub.named("w1").await.expect("w1 started");
    assert_eq!(
        w1["cwd"].as_str().map(PathBuf::from),
        Some(other.clone()),
        "{w1}"
    );
    assert_eq!(w1["workspace_id"].as_str(), Some(infra_id.as_str()), "{w1}");

    let said = lead
        .ok(
            "start_session",
            json!({"name": "w2", "prompt": "plan it", "workspace": infra_id, "folder": other}),
        )
        .await;
    assert!(said.contains("w2"), "{said}");

    let own = hub.root.join("repo").canonicalize().unwrap();
    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "w3", "prompt": "x", "workspace": "infra", "folder": own}),
        )
        .await;
    assert!(
        error && said.contains("not part of workspace infra"),
        "{said}"
    );

    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "w4", "prompt": "x", "workspace": "nowhere"}),
        )
        .await;
    assert!(error && said.contains("no workspace \"nowhere\""), "{said}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_starts_and_is_replaced_inside_an_adopted_worktree() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "0").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let wt = hub.root.join("repo.worktrees/fix-it");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "fix-it",
            wt.to_str().unwrap(),
            "main",
        ],
    );
    let wt = wt.canonicalize().unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;

    lead.ok("adopt_worktree", json!({"path": wt})).await;
    let said = lead
        .ok(
            "start_session",
            json!({"name": "w1", "prompt": "fix it", "folder": wt}),
        )
        .await;
    assert!(said.contains("w1"), "{said}");
    let w1 = hub.named("w1").await.expect("w1 started");
    assert_eq!(
        w1["cwd"].as_str().map(PathBuf::from),
        Some(wt.clone()),
        "{w1}"
    );
    assert_eq!(w1["worktree"]["branch"], "fix-it", "{w1}");
    let w1 = hub.agent(&w1);
    w1.env(None).await;
    w1.turn().await;

    lead.ok(
        "replace_session",
        json!({"to": "w1", "name": "w2", "prompt": "carry on", "folder": wt,
               "final_prompt": "stop here"}),
    )
    .await;
    w1.typed_has("stop here").await;
    w1.turn().await;
    hub.gone(&w1.id).await;
    let w2 = hub.named("w2").await.expect("w2 started");
    assert_eq!(
        w2["cwd"].as_str().map(PathBuf::from),
        Some(wt.clone()),
        "{w2}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_made_with_plain_git_is_adopted_and_closed_by_the_rules() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "0").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let old = hub.root.join("repo.worktrees/old-work");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "old-work",
            old.to_str().unwrap(),
            "main",
        ],
    );
    std::fs::write(old.join("g"), "1").unwrap();
    git(&old, &["add", "g"]);
    git(&old, &["commit", "-q", "-m", "work"]);
    let detached = hub.root.join("repo.worktrees/detached");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached.to_str().unwrap(),
        ],
    );
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;

    let view = hub.get("/api/changes?untracked=1").await;
    let untracked: Vec<String> = view["untracked"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["path"].as_str().unwrap().to_owned())
        .collect();
    assert!(untracked.iter().any(|p| p.ends_with("old-work")), "{view}");

    let said = lead
        .ok("adopt_worktree", json!({"path": old, "session": "lead"}))
        .await;
    assert!(said.starts_with("Tracking "), "{said}");
    assert!(
        said.contains("branch old-work, base main (from the branch's reflog"),
        "{said}"
    );
    assert!(said.contains("1 unmerged"), "{said}");
    let again = lead.ok("adopt_worktree", json!({"path": old})).await;
    assert!(again.starts_with("Already tracked:"), "{again}");
    for (bad, why) in [
        (repo.clone(), "main checkout"),
        (detached.clone(), "detached HEAD"),
    ] {
        let (error, said) = lead.tool("adopt_worktree", json!({"path": bad})).await;
        assert!(error && said.contains(why), "{said}");
    }
    let view = hub.get("/api/changes?untracked=1").await;
    let change = &view["changes"][0];
    assert_eq!(change["worktree"]["branch"], "old-work", "{view}");
    assert_eq!(change["check"]["unmerged"], 1);
    assert_eq!(change["session_name"], "lead");
    assert!(
        !view["untracked"].to_string().contains("old-work"),
        "{view}"
    );

    std::fs::write(old.join("notes"), "x").unwrap();
    let path = format!("/api/changes/{}/close", change["id"].as_str().unwrap());
    let remove = || Some(json!({"worktree": "remove"}));
    let (status, done) = hub.call(reqwest::Method::POST, &path, remove()).await;
    assert_eq!(status, StatusCode::OK, "{done}");
    assert_eq!(done["close"]["worktree"]["outcome"], "refused", "{done}");
    assert!(old.join("notes").exists());
    std::fs::remove_file(old.join("notes")).unwrap();
    let (_, done) = hub.call(reqwest::Method::POST, &path, remove()).await;
    assert_eq!(
        done["close"]["worktree"]["why"], "lead also work there",
        "{done}"
    );
    hub.call(
        reqwest::Method::POST,
        &format!("/api/sessions/{}/kill", lead.id),
        None,
    )
    .await;
    let deadline = Instant::now() + WAIT;
    while hub.session(&lead.id).await["state"] != "exited" {
        assert!(Instant::now() < deadline, "lead never exited");
        sleep(Duration::from_millis(50)).await;
    }
    let (_, done) = hub.call(reqwest::Method::POST, &path, remove()).await;
    assert_eq!(done["close"]["worktree"]["outcome"], "done", "{done}");
    assert!(!old.exists());
    assert!(git(&repo, &["branch", "--list", "old-work"]).contains("old-work"));
    assert!(
        hub.get("/api/changes").await["changes"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    log_has(&hub, "change", &["change.adopted"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_leads_successor_hears_its_children() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    for agent in [&top, &lead, &kid] {
        agent.turn().await;
    }
    let mine = |id: &str| format!("/api/watches?session={id}");
    assert_eq!(
        hub.get(&mine(&lead.id)).await["watches"][0]["filter"]["children"],
        lead.id.as_str()
    );
    kid.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    top.ok(
        "replace_session",
        json!({"to": "lead", "name": "lead-2", "prompt": "Carry on.", "final_prompt": "Wrap up."}),
    )
    .await;
    lead.typed_has("Wrap up.").await;
    lead.turn().await;
    hub.gone(&lead.id).await;
    let next = hub.named("lead-2").await.expect("the successor started");
    let next = hub.agent(&next);
    next.env(None).await;
    next.turn().await;
    let watches = hub.get(&mine(&next.id)).await;
    assert_eq!(
        watches["watches"][0]["filter"]["children"],
        next.id.as_str(),
        "{watches}"
    );
    kid.hook(
        "Stop",
        json!({"last_assistant_message": "Outcome: done, branch kid at abc. Merge it?"}),
    )
    .await;
    next.typed_has("Outcome: done, branch kid at abc").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_that_finishes_just_before_its_lead_is_replaced_reaches_the_successor() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    for agent in [&top, &lead, &kid] {
        agent.turn().await;
    }
    kid.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    top.ok(
        "replace_session",
        json!({"to": "lead", "name": "lead-2", "prompt": "Carry on.", "final_prompt": "Wrap up."}),
    )
    .await;
    lead.typed_has("Wrap up.").await;
    kid.hook(
        "Stop",
        json!({"last_assistant_message": "Outcome: done, branch kid at abc. Merge it?"}),
    )
    .await;
    lead.turn().await;
    hub.gone(&lead.id).await;
    let next = hub.named("lead-2").await.expect("the successor started");
    let next = hub.agent(&next);
    next.env(None).await;
    next.turn().await;
    next.typed_has("Outcome: done, branch kid at abc").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_waits_for_a_lead_goes_to_its_successor() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    let peer = hub.claude("peer", None, json!({})).await;
    for agent in [&top, &lead, &peer] {
        agent.turn().await;
    }
    lead.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    let said = peer
        .ok(
            "message_session",
            json!({"to": "lead", "text": "the schema moved"}),
        )
        .await;
    assert!(said.starts_with("Queued for lead"), "{said}");
    let said = top
        .ok(
            "replace_session",
            json!({"to": "lead", "name": "lead-2", "prompt": "Carry on.",
                   "final_prompt": "Wrap up."}),
        )
        .await;
    assert!(
        said.contains("passed to the successor once it starts"),
        "{said}"
    );
    hub.told(&peer, "it goes to lead-2, its successor").await;
    lead.hook("Stop", json!({})).await;
    lead.typed_has("Wrap up.").await;
    lead.turn().await;
    hub.gone(&lead.id).await;
    let next = hub.named("lead-2").await.expect("the successor started");
    let next = hub.agent(&next);
    hub.told(&peer, "now waits for lead-2").await;
    next.env(None).await;
    next.turn().await;
    next.typed_has("the schema moved").await;

    next.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    peer.ok(
        "message_session",
        json!({"to": "lead-2", "text": "main is green again"}),
    )
    .await;
    next.ok(
        "handoff",
        json!({"prompt": "Goal: finish.", "name": "lead-3", "reason": "Long context"}),
    )
    .await;
    let (status, third) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/continue", next.id),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{third}");
    assert!(
        waiting(&hub.queue(&next.id).await).is_empty(),
        "nothing waits for the one handing off"
    );
    assert_eq!(
        waiting(&hub.queue(third["id"].as_str().unwrap()).await),
        ["main is green again"]
    );
    hub.told(&peer, "now waits for lead-3").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_stopped_by_a_rate_limit_is_woken_when_it_resets() {
    use flywheel_hub::watch::RESUME_PROMPT;
    let mut hub = TestHub::start().await;
    let agent = hub.claude("worker", None, json!({})).await;
    agent.turn().await;
    let mine = format!("/api/watches?session={}", agent.id);
    agent
        .hook("UserPromptSubmit", json!({"prompt": "build it"}))
        .await;
    agent
        .hook(
            "StopFailure",
            json!({"error": "rate_limit", "error_details": "5-hour limit reached"}),
        )
        .await;
    let deadline = Instant::now() + WAIT;
    let watch = loop {
        let listed = hub.get(&mine).await;
        if let Some(w) = listed["watches"].as_array().unwrap().first() {
            break w.clone();
        }
        assert!(Instant::now() < deadline, "no resume armed: {listed}");
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(watch["prompt"], RESUME_PROMPT, "{watch}");
    let next = chrono::DateTime::parse_from_rfc3339(watch["time"]["next"].as_str().unwrap())
        .unwrap()
        .timestamp();
    let ahead = next - chrono::Utc::now().timestamp();
    assert!((14 * 60..=15 * 60).contains(&ahead), "{ahead} s: {watch}");
    agent
        .hook("StopFailure", json!({"error": "rate_limit"}))
        .await;
    assert_eq!(hub.get(&mine).await["watches"].as_array().unwrap().len(), 1);
    agent
        .hook("UserPromptSubmit", json!({"prompt": "go on"}))
        .await;
    let deadline = Instant::now() + WAIT;
    while !hub.get(&mine).await["watches"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "the resume stayed armed");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_puts_a_session_under_a_lead_and_back() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    let solo = hub.claude("solo", None, json!({})).await;
    for agent in [&lead, &solo] {
        agent.turn().await;
    }
    let put = |id: &str, owner: Value| {
        let path = format!("/api/sessions/{id}/owner");
        let hub = &hub;
        async move {
            hub.call(reqwest::Method::PUT, &path, Some(json!({ "owner": owner })))
                .await
        }
    };
    let (status, view) = put(&solo.id, json!("lead")).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["owner"], lead.id.as_str());
    assert_eq!(view["parent"], lead.id.as_str());
    assert_eq!(view["labels"]["fw.parent"], lead.id.as_str());
    hub.told(&lead, "the operator put solo").await;
    let watches = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    assert_eq!(
        watches["watches"][0]["filter"]["children"],
        lead.id.as_str(),
        "{watches}"
    );
    let (status, said) = put(&lead.id, json!("solo")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    assert!(said.to_string().contains("loop"), "{said}");
    let (status, _) = put(&solo.id, json!("solo")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, view) = put(&solo.id, Value::Null).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert!(view["parent"].is_null(), "{view}");
    assert!(view["labels"]["fw.parent"].is_null(), "{view}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_its_starter_ends_or_replaces_leaves_the_hub() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let done = hub.claude("done", Some(&lead), json!({})).await;
    let old = hub.claude("old", Some(&lead), json!({})).await;
    for agent in [&lead, &done, &old] {
        agent.turn().await;
    }
    let gone = |id: String| {
        let hub = &hub;
        async move {
            let deadline = Instant::now() + WAIT;
            loop {
                let (status, _) = hub
                    .call(reqwest::Method::GET, &format!("/api/sessions/{id}"), None)
                    .await;
                if status == StatusCode::NOT_FOUND {
                    return;
                }
                assert!(Instant::now() < deadline, "{id} stayed on the hub");
                sleep(Duration::from_millis(50)).await;
            }
        }
    };
    lead.ok("end_session", json!({"to": "done", "mode": "at_rest"}))
        .await;
    gone(done.id.clone()).await;
    hub.not_told(&lead, "end request ").await;
    let kinds = hub.kinds(&done.id).await;
    assert!(kinds.iter().any(|k| k == "session.ended"), "{kinds:?}");
    lead.ok(
        "replace_session",
        json!({"to": "old", "name": "new", "prompt": "Goal: go on.", "final_prompt": "Stop."}),
    )
    .await;
    old.typed_has("Stop.").await;
    old.turn().await;
    gone(old.id.clone()).await;
    let new = hub.named("new").await.expect("the successor runs");
    assert_eq!(new["continues"], old.id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_ends_itself_after_its_turn_and_its_owner_hears() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    for agent in [&lead, &worker] {
        agent.turn().await;
    }
    let (error, said) = worker
        .tool(
            "end_session",
            json!({"to": "worker", "final_prompt": "Stop."}),
        )
        .await;
    assert!(
        error && said.contains("ending yourself: no final_prompt"),
        "{said}"
    );

    worker
        .hook("UserPromptSubmit", json!({"prompt": "finish"}))
        .await;
    let said = worker.ok("end_session", json!({"to": "worker"})).await;
    assert!(said.starts_with("Ending yourself: scheduled"), "{said}");
    assert!(
        said.contains("lead is told only if it goes otherwise"),
        "{said}"
    );
    hub.told(&lead, "is ending itself, one of your sessions")
        .await;
    sleep(WOULD_HAVE).await;
    assert_eq!(
        hub.session(&worker.id).await["state"],
        "running",
        "it runs out its turn"
    );
    worker.hook("Stop", json!({})).await;
    support::eventually_async("the worker off the hub", WAIT, async || {
        let path = format!("/api/sessions/{}", worker.id);
        let (status, _) = hub.call(reqwest::Method::GET, &path, None).await;
        if status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(status)
        }
    })
    .await;
    hub.not_told(&lead, "removed it from the hub").await;
    let kinds = hub.kinds(&worker.id).await;
    assert!(kinds.iter().any(|k| k == "session.ended"), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_replaces_itself_and_its_successor_takes_its_place() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    hub.policy(&worker, "allowed").await;
    for agent in [&lead, &kid, &worker] {
        agent.turn().await;
    }
    let (error, said) = worker
        .tool(
            "replace_session",
            json!({"to": "worker", "name": "worker2", "prompt": "Go on.", "final_prompt": "Stop."}),
        )
        .await;
    assert!(
        error && said.contains("replacing yourself: no final_prompt"),
        "{said}"
    );
    let (error, said) = lead
        .tool(
            "replace_session",
            json!({"to": "worker", "name": "other", "prompt": "Go on."}),
        )
        .await;
    assert!(error && said.contains("give final_prompt"), "{said}");

    worker
        .hook("UserPromptSubmit", json!({"prompt": "go on fresh"}))
        .await;
    let said = worker
        .ok(
            "replace_session",
            json!({"to": "worker", "name": "worker2", "prompt": "Goal: carry on.", "session": "keep"}),
        )
        .await;
    assert!(
        said.starts_with("Replacing yourself with worker2: scheduled"),
        "{said}"
    );
    hub.told(&lead, "is replacing itself with worker2").await;
    sleep(WOULD_HAVE).await;
    assert!(
        hub.named("worker2").await.is_none(),
        "not before its turn ends"
    );
    worker.hook("Stop", json!({})).await;
    let view = hub.ended(&worker.id).await;
    let worker2 = hub.named("worker2").await.expect("the successor started");
    assert_eq!(view["ended"]["successor"], worker2["id"]);
    assert_eq!(worker2["owner"], lead.id.as_str());
    assert_eq!(worker2["opened_by"], lead.id.as_str());
    let argv = std::fs::read_to_string(hub.agent(&worker2).path("argv")).unwrap();
    assert!(
        argv.contains(&format!("id {} started this agent session", lead.id)),
        "{argv:?}"
    );
    assert_eq!(worker2["continues"], worker.id.as_str());
    parent_is(
        &hub,
        worker2["id"].as_str().unwrap(),
        Some(lead.id.as_str()),
    )
    .await;
    hub.told(&lead, "is replaced by worker2").await;

    lead.hook("UserPromptSubmit", json!({"prompt": "fresh context"}))
        .await;
    lead.ok(
        "replace_session",
        json!({"to": "lead", "name": "lead2", "prompt": "Goal: lead on.", "session": "keep"}),
    )
    .await;
    lead.hook("Stop", json!({})).await;
    hub.ended(&lead.id).await;
    let lead2 = hub
        .named("lead2")
        .await
        .expect("the lead's successor started");
    assert!(lead2["owner"].is_null(), "{lead2}");
    assert!(lead2["opened_by"].is_null(), "{lead2}");
    let argv = std::fs::read_to_string(hub.agent(&lead2).path("argv")).unwrap();
    assert!(argv.contains("Goal: lead on."), "{argv:?}");
    assert!(!argv.contains("started by lead"), "{argv:?}");
    assert_eq!(lead2["continues"], lead.id.as_str());
    let lead2_id = lead2["id"].as_str().unwrap();
    parent_is(&hub, lead2_id, None).await;
    parent_is(&hub, &kid.id, Some(lead2_id)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_time_watch_wakes_its_owner_and_passes_to_its_successor() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let old = hub.claude("old", Some(&lead), json!({})).await;
    lead.turn().await;
    old.turn().await;

    let said = old
        .ok(
            "watch",
            json!({"at": "+2s", "prompt": "check the captures are done"}),
        )
        .await;
    assert!(said.starts_with("Watch w"), "{said}");
    assert!(said.contains("survives hub restarts"), "{said}");
    old.typed_has("check the captures are done").await;
    old.typed_has("] due ").await;
    let deadline = Instant::now() + WAIT;
    while !hub.get(&format!("/api/watches?session={}", old.id)).await["watches"]
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "a one-shot stayed armed");
        sleep(Duration::from_millis(100)).await;
    }

    for (args, why) in [
        (
            json!({"filter": "children", "at": "+1h", "prompt": "x"}),
            "not both",
        ),
        (json!({"every": "1m", "prompt": "x"}), "at least 5m"),
        (
            json!({"at": "2020-01-01T00:00Z", "prompt": "x"}),
            "in the past",
        ),
    ] {
        let (error, said) = old.tool("watch", args).await;
        assert!(error && said.contains(why), "{said}");
    }

    old.turn().await;
    old.ok("watch", json!({"every": "6h", "prompt": "rotate the logs"}))
        .await;
    let mut hub = hub.restart(|_| {}).await;
    let watches = hub.get(&format!("/api/watches?session={}", old.id)).await;
    assert_eq!(
        watches["watches"][0]["time"]["every_secs"], 21600,
        "{watches}"
    );
    let lead = hub.agent(&hub.session(&lead.id).await);
    let old = hub.agent(&hub.session(&old.id).await);
    lead.env(None).await;
    old.env(None).await;
    lead.turn().await;
    old.turn().await;
    lead.ok(
        "replace_session",
        json!({"to": "old", "name": "new", "prompt": "Carry on.", "final_prompt": "Wrap up."}),
    )
    .await;
    old.typed_has("Wrap up.").await;
    old.turn().await;
    hub.gone(&old.id).await;
    let new = hub.named("new").await.expect("the successor started");
    let deadline = Instant::now() + WAIT;
    loop {
        let watches = hub
            .get(&format!(
                "/api/watches?session={}",
                new["id"].as_str().unwrap()
            ))
            .await;
        if watches["watches"][0]["owner"] == new["id"] {
            break;
        }
        assert!(Instant::now() < deadline, "not passed on: {watches}");
        sleep(Duration::from_millis(100)).await;
    }
    log_has(&hub, "watch", &["watch.fired", "watch.moved"]).await;
    let _ = &mut hub;
}

fn urlencode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_is_woken_with_the_default_children_prompt_and_told_who_armed_the_rest() {
    use flywheel_hub::watch::DEFAULT_CHILDREN_PROMPT;
    let mut hub = TestHub::start().await;
    std::fs::write(hub.root.join("repo").join("state.txt"), "healthy\n").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    lead.ok(
        "watch",
        json!({"filter": "children state=done|blocked|failed",
               "prompt": "None should be out now; I used all 40 session starts."}),
    )
    .await;
    lead.ok(
        "watch",
        json!({"check": "cat state.txt", "every": "1m", "prompt": format!("Production moved: look. {}", "Then page the on-call. ".repeat(10))}),
    )
    .await;
    check_ran(&hub, &lead, 1).await;
    lead.ok(
        "save_state",
        json!({"text": "Decided: land batch 17 first."}),
    )
    .await;

    let next = hub
        .post(
            &format!("/api/sessions/{}/continue", lead.id),
            json!({"prompt": "Goal: carry on.", "name": "lead 2"}),
        )
        .await;
    let lead2 = hub.agent(&next);
    lead2.env(None).await;
    let argv = std::fs::read_to_string(
        hub.root
            .join("log")
            .join(format!("claude-{}.argv", lead2.id)),
    )
    .unwrap();
    assert!(
        argv.contains("1 session answers to you (list_sessions mine: true)"),
        "{argv}"
    );
    assert!(!argv.contains(&worker.id), "{argv}");
    assert!(
        argv.contains("Watches (each wakes you with its prompt): w"),
        "{argv}"
    );
    assert!(argv.contains(" check every 1m"), "{argv}");
    assert!(!argv.contains("cat state.txt"), "{argv}");
    assert!(!argv.contains("Production moved"), "{argv}");
    assert!(!argv.contains("40 session starts"), "{argv}");
    assert!(argv.contains("Decided: land batch 17 first."), "{argv}");

    let watches = hub.get(&format!("/api/watches?session={}", lead2.id)).await;
    let watches = watches["watches"].as_array().unwrap().clone();
    let moved = watches
        .iter()
        .find(|w| w["filter"]["children"] == lead2.id.as_str() && w["by"] == lead.id.as_str())
        .expect("the children watch moved");
    assert_eq!(moved["prompt"], DEFAULT_CHILDREN_PROMPT, "{moved}");
    assert!(moved["inherited_from"].is_null(), "{moved}");
    let check = watches
        .iter()
        .find(|w| w["check"].is_object())
        .expect("the check watch moved");
    assert_eq!(check["inherited_from"], "lead", "{check}");
    assert_eq!(check["by"], lead.id.as_str(), "{check}");

    lead2.turn().await;
    worker.turn().await;
    hub.told(&lead2, "A session you started moved").await;
    hub.not_told(&lead2, "40 session starts").await;

    let id = check["id"].as_str().unwrap().to_owned();
    std::fs::write(hub.root.join("repo").join("state.txt"), "degraded\n").unwrap();
    hub.post(&format!("/api/watches/{id}/run"), json!({})).await;
    hub.told(&lead2, "Production moved: look.").await;
    hub.told(&lead2, "(Armed by lead at ").await;
    hub.told(&lead2, "before you took over its work").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_children_wake_waiting_at_handover_reaches_the_successor_with_the_default_prompt() {
    use flywheel_hub::watch::DEFAULT_CHILDREN_PROMPT;
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    let watches = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    let id = watches["watches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["filter"]["children"] == lead.id.as_str())
        .expect("the hub armed a children watch")["id"]
        .as_str()
        .unwrap()
        .to_owned();
    lead.ok(
        "watch",
        json!({"id": id, "prompt": "None should be out now; I used all 40 session starts."}),
    )
    .await;
    lead.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    worker
        .hook(
            "Stop",
            json!({"last_assistant_message": "Outcome: batch 9 landed at abc123."}),
        )
        .await;
    hub.told(&lead, "Outcome: batch 9 landed at abc123.").await;
    assert!(
        hub.queue(&lead.id)
            .await
            .to_string()
            .contains("40 session starts"),
        "the custom wake waits for the busy lead"
    );

    lead.ok(
        "handoff",
        json!({"prompt": "Goal: carry on.", "name": "lead 2", "reason": "Long context"}),
    )
    .await;
    let next = hub
        .post(&format!("/api/sessions/{}/continue", lead.id), json!({}))
        .await;
    let lead2 = hub.agent(&next);
    lead2.env(None).await;
    lead2.turn().await;
    lead2.typed_has("Outcome: batch 9 landed at abc123.").await;
    let typed = lead2.typed();
    assert!(typed.contains(DEFAULT_CHILDREN_PROMPT), "{typed}");
    assert!(!typed.contains("40 session starts"), "{typed}");
    hub.not_told(&lead2, "40 session starts").await;
    told_once_by_the_next_report(&lead2, &worker, "Outcome: batch 9 landed at abc123.").await;
}

async fn told_once_by_the_next_report(lead: &Agent, worker: &Agent, report: &str) {
    worker
        .hook("UserPromptSubmit", json!({"prompt": "again"}))
        .await;
    worker
        .hook(
            "Stop",
            json!({"last_assistant_message": "Outcome: the next batch landed at 0ff1ce."}),
        )
        .await;
    let next = "Outcome: the next batch landed at 0ff1ce.";
    let mut taken = 0;
    let typed = support::eventually_async("the next report", WAIT, async || {
        let typed = lead.typed();
        if typed.len() > taken {
            taken = typed.len();
            lead.turn().await;
        }
        if typed.contains(next) {
            Ok(typed)
        } else {
            Err(typed)
        }
    })
    .await;
    assert_eq!(typed.matches(report).count(), 1, "{typed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_gets_one_children_watch_however_many_its_predecessor_armed() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    lead.ok(
        "watch",
        json!({"filter": "children state=done|blocked|failed", "prompt": "Any end: merge."}),
    )
    .await;
    lead.ok(
        "watch",
        json!({"filter": "children state=done", "prompt": "Done: review it."}),
    )
    .await;

    let next = hub
        .post(
            &format!("/api/sessions/{}/continue", lead.id),
            json!({"prompt": "Goal: carry on.", "name": "lead 2"}),
        )
        .await;
    let lead2 = hub.agent(&next);
    lead2.env(None).await;
    lead2.turn().await;
    let watches = hub.get(&format!("/api/watches?session={}", lead2.id)).await;
    let children = watches["watches"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| w["filter"]["children"] == lead2.id.as_str())
        .count();
    assert_eq!(children, 1, "{watches}");

    worker
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    worker
        .hook(
            "Stop",
            json!({"last_assistant_message": "Outcome: batch 4 landed at def456."}),
        )
        .await;
    lead2.typed_has("Outcome: batch 4 landed at def456.").await;
    told_once_by_the_next_report(&lead2, &worker, "Outcome: batch 4 landed at def456.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ownership_passes_on_and_any_agent_ends_or_gives_any_session() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let stranger = hub.claude("stranger", None, json!({})).await;
    for agent in [&lead, &worker, &stranger] {
        agent.turn().await;
    }

    let said = lead
        .ok(
            "end_session",
            json!({"to": "stranger", "mode": "at_rest", "close": {"session": "keep"}}),
        )
        .await;
    assert!(said.starts_with("Ending stranger (id "), "{said}");
    let view = hub.ended(&stranger.id).await;
    assert_eq!(view["ended"]["by"]["id"], lead.id.as_str());
    assert!(
        hub.session(&lead.id).await["end_requests"]
            .as_array()
            .is_none_or(Vec::is_empty)
    );
    hub.not_told(&lead, &format!("stranger (id {}) ended", stranger.id))
        .await;
    lead.turn().await;

    let next = hub
        .post(
            &format!("/api/sessions/{}/continue", lead.id),
            json!({"prompt": "Goal: carry on.", "name": "lead 2"}),
        )
        .await;
    let lead2 = hub.agent(&next);
    lead2.env(None).await;
    hub.policy(&lead2, "allowed").await;
    lead2.turn().await;
    assert_eq!(hub.session(&worker.id).await["owner"], lead2.id.as_str());
    assert_eq!(
        hub.session(&worker.id).await["labels"]["fw.parent"],
        lead2.id.as_str()
    );
    let argv = std::fs::read_to_string(
        hub.root
            .join("log")
            .join(format!("claude-{}.argv", lead2.id)),
    )
    .unwrap();
    assert!(argv.contains("Goal: carry on."), "{argv}");
    assert!(
        argv.contains("--- Handed over by the hub from lead ---"),
        "{argv}"
    );
    assert!(
        argv.contains("1 session answers to you (list_sessions mine: true)"),
        "{argv}"
    );
    assert!(!argv.contains(&worker.id), "{argv}");
    let watches = hub.get(&format!("/api/watches?session={}", lead2.id)).await;
    assert_eq!(
        watches["watches"][0]["filter"]["children"],
        lead2.id.as_str(),
        "{watches}"
    );
    assert!(
        argv.contains("their reports arrive by themselves"),
        "{argv}"
    );
    let (refused, why) = lead
        .tool("message_session", json!({"to": "worker", "text": "stop"}))
        .await;
    assert!(refused, "{why}");
    assert!(why.contains("lead 2 (id"), "{why}");
    let (refused, why) = lead.tool("end_session", json!({"to": "worker"})).await;
    assert!(refused && why.contains("took over your work"), "{why}");
    let (refused, why) = lead
        .tool("record_ruling", json!({"text": "late ruling"}))
        .await;
    assert!(refused, "{why}");
    lead.ok("list_sessions", json!({})).await;
    lead.ok(
        "message_session",
        json!({"to": "lead 2", "text": "Notes: the bench is at 41%."}),
    )
    .await;
    lead2.typed_has("Notes: the bench is at 41%.").await;
    lead2.turn().await;
    let said = worker
        .ok(
            "message_session",
            json!({"to": "lead", "text": "Done: branch w at 1234abcd."}),
        )
        .await;
    assert!(said.contains("lead's work passed to lead 2"), "{said}");
    lead2.typed_has("Done: branch w at 1234abcd.").await;
    lead2
        .typed_has("(Sent to lead, whose work you took over")
        .await;
    lead2.turn().await;
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/kill", lead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    hub.ended(&lead.id).await;

    let helper = hub.claude("helper", Some(&lead2), json!({})).await;
    helper.turn().await;
    let said = helper
        .ok("give_session", json!({"to": "worker", "owner": "helper"}))
        .await;
    assert!(said.contains("is now helper's"), "{said}");
    hub.told(
        &lead2,
        &format!(
            "helper (id {}) gave worker (id {}) to helper, one of your sessions.",
            helper.id, worker.id
        ),
    )
    .await;
    assert_eq!(hub.session(&worker.id).await["owner"], helper.id.as_str());
    assert!(
        hub.kinds(&worker.id)
            .await
            .iter()
            .any(|k| k == "session.owner_changed")
    );
    let (error, said) = helper
        .tool("give_session", json!({"to": "lead 2", "owner": "helper"}))
        .await;
    assert!(error && said.contains("that would be a loop"), "{said}");
    lead2.turn().await;
    let said = lead2
        .ok(
            "end_session",
            json!({"to": "worker", "mode": "at_rest", "close": {"session": "keep"}}),
        )
        .await;
    assert!(said.starts_with("Ending worker (id "), "{said}");
    hub.told(
        &helper,
        &format!(
            "lead 2 (id {}) is ending worker (id {}), one of your sessions.",
            lead2.id, worker.id
        ),
    )
    .await;
    let view = hub.ended(&worker.id).await;
    assert_eq!(view["ended"]["by"]["id"], lead2.id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_at_rest_end_waits_while_a_background_command_runs_and_just_after_it_ends() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "run the suite"}))
        .await;
    worker
        .hook(
            "PreToolUse",
            json!({"tool_name": "Bash", "tool_use_id": "t1",
                   "tool_input": {"command": "cargo test", "run_in_background": true}}),
        )
        .await;
    worker
        .hook(
            "PostToolUse",
            json!({"tool_name": "Bash", "tool_use_id": "t1",
                   "tool_input": {"command": "cargo test", "run_in_background": true},
                   "tool_response": {"stdout": "", "stderr": "", "interrupted": false,
                                     "backgroundTaskId": "bash1"}}),
        )
        .await;
    worker.hook("Stop", json!({})).await;
    let said = lead
        .ok("end_session", json!({"to": "worker", "mode": "at_rest"}))
        .await;
    assert!(said.starts_with("Ending worker (id "), "{said}");
    sleep(WOULD_HAVE).await;
    assert_eq!(
        hub.session(&worker.id).await["state"],
        "running",
        "a running background command keeps it"
    );
    worker
        .hook("UserPromptSubmit", json!({"prompt": "stop it"}))
        .await;
    worker
        .hook(
            "PreToolUse",
            json!({"tool_name": "KillShell", "tool_use_id": "t2",
                   "tool_input": {"shell_id": "bash1"}}),
        )
        .await;
    worker
        .hook(
            "PostToolUse",
            json!({"tool_name": "KillShell", "tool_use_id": "t2",
                   "tool_input": {"shell_id": "bash1"}, "tool_response": {}}),
        )
        .await;
    worker.hook("Stop", json!({})).await;
    sleep(WOULD_HAVE).await;
    assert_eq!(
        hub.session(&worker.id).await["state"],
        "running",
        "a background command that just ended keeps it while its agent may take it up"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_given_to_the_operator_is_a_root() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    for agent in [&lead, &worker, &other] {
        agent.turn().await;
    }
    parent_is(&hub, &worker.id, Some(&lead.id)).await;
    let said = other
        .ok("give_session", json!({"to": "worker", "owner": "operator"}))
        .await;
    assert!(said.contains("is now the operator's"), "{said}");
    let view = parent_is(&hub, &worker.id, None).await;
    assert_eq!(view["owner"], "operator");
    assert_eq!(view["opened_by"], lead.id.as_str());
    hub.told(&lead, "gave worker (id ").await;
    let mine = lead.ok("list_sessions", json!({"mine": true})).await;
    assert!(!mine.contains("worker (id"), "{mine}");
    let (error, said) = other
        .tool("give_session", json!({"to": "worker", "owner": "operator"}))
        .await;
    assert!(error && said.contains("the operator's already"), "{said}");
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/owner", worker.id),
            Some(json!({"owner": lead.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    parent_is(&hub, &worker.id, Some(&lead.id)).await;
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/owner", worker.id),
            Some(json!({"owner": "operator"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    parent_is(&hub, &worker.id, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stored_not_owner_end_request_still_approves() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("asker", None, json!({})).await;
    let target = hub.claude("target", None, json!({})).await;
    asker.turn().await;
    target.turn().await;
    let (asker_id, target_id) = (asker.id.clone(), target.id.clone());
    let hub = hub
        .restart(|doc| {
            for session in doc["sessions"].as_array_mut().unwrap() {
                if session["id"] == asker_id.as_str() {
                    session["end_requests"] = json!([{
                        "id": "oldrequest1",
                        "target": target_id,
                        "mode": "at_rest",
                        "why": "not_owner",
                        "created_at": "2026-12-01T00:00:00Z"
                    }]);
                }
            }
        })
        .await;
    let asker = hub.agent(&hub.session(&asker.id).await);
    let target = hub.agent(&hub.session(&target.id).await);
    asker.env(None).await;
    target.env(None).await;
    asker.turn().await;
    target.turn().await;
    assert_eq!(
        hub.session(&asker.id).await["end_requests"][0]["why"],
        "not_owner"
    );
    let (status, view) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/ends/oldrequest1", asker.id),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["ending"]["mode"], "at_rest");
    hub.gone(&target.id).await;
    let kinds = hub.kinds(&target.id).await;
    assert!(kinds.iter().any(|k| k == "session.ended"), "{kinds:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approving_an_end_of_a_removed_session_drops_it_and_the_hub_answers() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("asker", None, json!({})).await;
    asker.turn().await;
    let asker_id = asker.id.clone();
    let hub = hub
        .restart(|doc| {
            for session in doc["sessions"].as_array_mut().unwrap() {
                if session["id"] == asker_id.as_str() {
                    session["end_requests"] = json!([{
                        "id": "staleend01",
                        "target": "0123456789abcdef0123456789abcdef",
                        "mode": "at_rest",
                        "why": "not_owner",
                        "created_at": "2026-12-01T00:00:00Z"
                    }]);
                }
            }
        })
        .await;
    let asker = hub.agent(&hub.session(&asker_id).await);
    asker.env(None).await;
    asker.turn().await;
    let answers = Duration::from_secs(15);
    let (status, view) = timeout(
        answers,
        hub.call(
            reqwest::Method::POST,
            &format!("/api/sessions/{asker_id}/ends/staleend01"),
            Some(json!({})),
        ),
    )
    .await
    .unwrap_or_else(|_| {
        use std::io::Write as _;
        let _ = std::io::stderr().write_all(
            b"approving an end of a removed session never answered: the hub deadlocked\n",
        );
        std::process::abort();
    });
    assert_eq!(status, StatusCode::NOT_FOUND, "{view}");
    let (status, view) = timeout(
        answers,
        hub.call(
            reqwest::Method::GET,
            &format!("/api/sessions/{asker_id}"),
            None,
        ),
    )
    .await
    .expect("the hub answers after the approval");
    assert_eq!(status, StatusCode::OK, "{view}");
    assert!(
        view["end_requests"].as_array().is_none_or(Vec::is_empty),
        "the request is dropped: {view}"
    );
    hub.told(&asker, "its session was removed").await;
}

async fn role_of(env: HashMap<String, String>, json: bool) -> (i32, String, String) {
    tokio::task::spawn_blocking(move || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code =
            flywheel_hub::cli::role_main(json, &|name| env.get(name).cloned(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    })
    .await
    .unwrap()
}

async fn role_is(agent: &Agent, want: i32) -> String {
    let deadline = Instant::now() + WAIT;
    loop {
        let (code, out, err) = role_of(agent.env(None).await, false).await;
        if code == want {
            return out;
        }
        assert!(
            Instant::now() < deadline,
            "{}: role exit {code}, want {want}: {out} {err}",
            agent.name
        );
        sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_tells_whether_it_is_top_level_or_a_worker_as_its_record_says_now() {
    use flywheel_hub::cli::{
        ROLE_HUB_UNREACHABLE, ROLE_NOT_A_SESSION, ROLE_TOP_LEVEL, ROLE_WORKER,
    };
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    for agent in [&lead, &worker, &other] {
        agent.turn().await;
    }
    assert_eq!(role_is(&lead, ROLE_TOP_LEVEL).await, "top-level\n");
    let said = role_is(&worker, ROLE_WORKER).await;
    assert_eq!(said, format!("worker: answers to lead (id {})\n", lead.id));
    let (code, out, _) = role_of(worker.env(None).await, true).await;
    assert_eq!(code, ROLE_WORKER);
    let parsed: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(
        parsed,
        json!({"role": "worker", "lead": lead.id, "name": "lead"})
    );
    other
        .ok("give_session", json!({"to": "worker", "owner": "other"}))
        .await;
    let said = role_is(&worker, ROLE_WORKER).await;
    assert_eq!(
        said,
        format!("worker: answers to other (id {})\n", other.id)
    );
    other
        .ok("give_session", json!({"to": "worker", "owner": "operator"}))
        .await;
    assert_eq!(role_is(&worker, ROLE_TOP_LEVEL).await, "top-level\n");
    let mut forged = worker.env(None).await;
    forged.insert(report::SECRET_ENV.to_owned(), "not-the-secret".to_owned());
    let (code, out, err) = role_of(forged, false).await;
    assert_eq!((code, out.as_str()), (ROLE_HUB_UNREACHABLE, ""), "{err}");
    let (code, _, err) = role_of(HashMap::new(), false).await;
    assert_eq!(code, ROLE_NOT_A_SESSION, "{err}");
    assert!(
        err.contains("not running inside a hub agent session"),
        "{err}"
    );
    let lead_id = lead.id.clone();
    let hub = hub.restart(|_| {}).await;
    let lead = hub.agent(&hub.session(&lead_id).await);
    let worker = hub.agent(&hub.session(&worker.id).await);
    assert_eq!(role_is(&lead, ROLE_TOP_LEVEL).await, "top-level\n");
    assert_eq!(role_is(&worker, ROLE_TOP_LEVEL).await, "top-level\n");
    let env = lead.env(None).await;
    let mut hub = hub;
    let _ = hub.stop.take().unwrap().send(());
    timeout(WAIT, hub.server.take().unwrap())
        .await
        .expect("server shut down in time")
        .unwrap()
        .unwrap();
    drop(hub);
    let (code, out, err) = role_of(env, true).await;
    assert_eq!(code, ROLE_HUB_UNREACHABLE, "{out} {err}");
    let parsed: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(parsed["role"], "unknown");
    assert!(err.contains("the hub did not answer"), "{err}");
}

async fn parent_is(hub: &TestHub, sid: &str, want: Option<&str>) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let view = hub.session(sid).await;
        if view["parent"].as_str() == want && view["labels"]["fw.parent"].as_str() == want {
            return view;
        }
        assert!(Instant::now() < deadline, "parent never {want:?}: {view}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_given_session_moves_under_its_new_owner_and_stays_there() {
    let mut hub = TestHub::start().await;
    let old = hub.claude("old lead", None, json!({})).await;
    hub.policy(&old, "allowed").await;
    let worker = hub.claude("worker", Some(&old), json!({})).await;
    let new = hub.claude("new lead", None, json!({})).await;
    old.turn().await;
    worker.turn().await;
    new.turn().await;
    parent_is(&hub, &worker.id, Some(&old.id)).await;

    old.ok("give_session", json!({"to": "worker", "owner": "new lead"}))
        .await;
    let view = parent_is(&hub, &worker.id, Some(&new.id)).await;
    assert_eq!(view["opened_by"], old.id.as_str());
    let mine = new.ok("list_sessions", json!({"mine": true})).await;
    assert!(mine.contains("worker (id"), "{mine}");
    assert!(
        mine.contains("started by old lead, now led by you"),
        "{mine}"
    );
    let theirs = old.ok("list_sessions", json!({"mine": true})).await;
    assert!(!theirs.contains("worker (id"), "{theirs}");

    let (status, _) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{}", old.id),
            None,
        )
        .await;
    assert!(status.is_success());
    parent_is(&hub, &worker.id, Some(&new.id)).await;
    let mine = new.ok("list_sessions", json!({"mine": true})).await;
    assert!(mine.contains("worker (id"), "{mine}");
    let status_text = new.ok("session_status", json!({"to": "worker"})).await;
    assert!(
        status_text.contains(&format!(
            "started by a removed session (id {}), now led by you (new lead",
            old.id
        )),
        "{status_text}"
    );

    new.ok(
        "watch",
        json!({"filter": "children state=done", "prompt": "children finished"}),
    )
    .await;
    worker.turn().await;
    hub.told(&new, "children finished").await;
    hub.told(&new, " worker (").await;

    let (status, _) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{}", new.id),
            None,
        )
        .await;
    assert!(status.is_success());
    parent_is(&hub, &worker.id, None).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn records_from_before_owners_and_labels_get_their_parent() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let given = hub.claude("given", Some(&lead), json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    lead.turn().await;
    lead.ok("give_session", json!({"to": "given", "owner": "other"}))
        .await;
    parent_is(&hub, &given.id, Some(&other.id)).await;
    let (worker_id, given_id) = (worker.id.clone(), given.id.clone());
    let hub = hub
        .restart(|doc| {
            for session in doc["sessions"].as_array_mut().unwrap() {
                let record = session.as_object_mut().unwrap();
                record.remove("labels");
                if record["id"] == worker_id.as_str() {
                    record.remove("owner");
                }
            }
        })
        .await;
    parent_is(&hub, &worker_id, Some(&lead.id)).await;
    parent_is(&hub, &given_id, Some(&other.id)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replacement_starts_its_successor_then_ends_the_old_one() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let old = hub
        .claude(
            "old",
            Some(&lead),
            json!({"model": "opus", "permission_mode": "acceptEdits"}),
        )
        .await;
    lead.turn().await;
    old.turn().await;
    let said = lead
        .ok(
            "replace_session",
            json!({"to": "old", "name": "new", "prompt": "Goal: carry on from old.",
                   "final_prompt": "Commit and write a summary.", "model": "sonnet",
                   "session": "keep"}),
        )
        .await;
    assert!(said.starts_with("Replacing old (id "), "{said}");
    old.typed_has("Commit and write a summary.").await;
    assert!(
        hub.named("new").await.is_none(),
        "not before the old one rests"
    );
    old.turn().await;
    let view = hub.ended(&old.id).await;
    let new = hub.named("new").await.expect("the successor started");
    assert_eq!(view["ended"]["successor"], new["id"]);
    assert_eq!(view["ended"]["successor_name"], "new");
    assert_eq!(view["ended"]["by_name"], "lead");
    assert_eq!(new["opened_by"], lead.id.as_str());
    assert_eq!(new["owner"], lead.id.as_str());
    assert_eq!(new["continues"], old.id.as_str());
    assert_eq!(new["launch"]["model"], "sonnet");
    assert_eq!(new["launch"]["permission_mode"], "acceptEdits");
    assert_eq!(new["cwd"], view["cwd"]);
    let successor = hub.agent(&new);
    successor.env(None).await;
    let status = lead.ok("session_status", json!({"to": "new"})).await;
    assert!(
        status.contains("\nmodel: sonnet (as launched; not reported yet)\n"),
        "{status}"
    );
    successor
        .hook("SessionStart", json!({"model": "claude-sonnet-5-5"}))
        .await;
    let status = lead.ok("session_status", json!({"to": "new"})).await;
    assert!(status.contains("\nmodel: claude-sonnet-5-5\n"), "{status}");
    let argv = std::fs::read_to_string(successor.path("argv")).unwrap();
    assert!(argv.contains("Goal: carry on from old."), "{argv:?}");
    assert!(
        argv.contains(&format!("id {} started this agent session", lead.id)),
        "{argv:?}"
    );
    hub.told(&lead, "old (id ").await;
    hub.told(&lead, "is replaced by new").await;
    let kinds = hub.kinds(&old.id).await;
    assert!(kinds.iter().any(|k| k == "session.replaced"), "{kinds:?}");
    let snap = hub
        .get(&format!("/api/telemetry/sessions/{}", old.id))
        .await;
    assert_eq!(snap["session"]["continued_by"], new["id"]);

    hub.policy(&lead, "ask").await;
    successor.turn().await;
    let said = lead
        .ok(
            "replace_session",
            json!({"to": "new", "name": "newer", "prompt": "Goal: more.",
                   "final_prompt": "Stop.", "session": "keep"}),
        )
        .await;
    assert!(
        said.starts_with("Waiting for the operator's approval (replace request "),
        "{said}"
    );
    assert!(said.contains("start-sessions setting asks"), "{said}");
    assert!(
        said.contains("If it goes ahead, what I can see would be lost: "),
        "{said}"
    );
    let asked = hub.session(&lead.id).await["end_requests"][0].clone();
    assert_eq!(asked["why"], "start_policy_ask");
    assert_eq!(asked["replace"]["name"], "newer");
    hub.post(
        &format!(
            "/api/sessions/{}/ends/{}",
            lead.id,
            asked["id"].as_str().unwrap()
        ),
        json!({}),
    )
    .await;
    hub.told(&lead, "approved your replace request").await;
    successor.typed_has("Stop.").await;
    successor.turn().await;
    let view = hub.ended(&successor.id).await;
    let newer = hub.named("newer").await.expect("started once approved");
    assert_eq!(view["ended"]["successor"], newer["id"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_that_does_not_start_leaves_the_old_one_running() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let other = hub.claude("other", Some(&lead), json!({})).await;
    let old = hub.claude("old", Some(&lead), json!({})).await;
    for agent in [&lead, &other] {
        agent.turn().await;
    }
    old.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    other
        .ok("message_session", json!({"to": "old", "text": "keep me"}))
        .await;
    lead.ok(
        "replace_session",
        json!({"to": "old", "name": "new", "prompt": "Goal: x", "final_prompt": "Stop."}),
    )
    .await;
    assert_eq!(waiting(&hub.queue(&old.id).await), ["Stop."]);
    let made = hub.session(&lead.id).await["starts_made"].as_u64().unwrap();
    let mut tunables = hub.hub.tunables();
    tunables.agent_starts.max_total = usize::try_from(made).unwrap();
    hub.hub.set_tunables(tunables);
    old.hook("Stop", json!({})).await;
    old.typed_has("Stop.").await;
    old.turn().await;
    hub.told(&lead, "its successor did not start").await;
    hub.told(&lead, "new was not started").await;
    let view = hub.session(&old.id).await;
    assert_eq!(view["state"], "running");
    assert!(view["ending"].is_null(), "{view}");
    assert!(view["ended"].is_null(), "{view}");
    assert!(hub.named("new").await.is_none());
    let queue = hub.queue(&old.id).await;
    let kept: Vec<&str> = queue["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["text"].as_str())
        .filter(|t| t.ends_with("keep me"))
        .collect();
    assert_eq!(kept.len(), 1, "{queue}");
    assert!(!waiting(&queue).iter().any(|t| t == "Stop."), "{queue}");
    assert!(
        hub.kinds(&old.id)
            .await
            .iter()
            .any(|k| k == "session.end_cancelled")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_end_survives_a_restart_and_one_that_never_settles_is_called_off() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let old = hub.claude("old", Some(&lead), json!({})).await;
    let peer = hub.claude("peer", None, json!({})).await;
    lead.turn().await;
    peer.turn().await;
    old.hook("UserPromptSubmit", json!({"prompt": "long work"}))
        .await;
    peer.ok(
        "message_session",
        json!({"to": "old", "text": "queued before"}),
    )
    .await;
    lead.ok(
        "replace_session",
        json!({"to": "old", "name": "new", "prompt": "Goal: x",
               "final_prompt": "Stop.", "wait_minutes": 60}),
    )
    .await;
    let request = hub.session(&old.id).await["ending"]["id"].clone();
    let before = old.env(None).await[report::SECRET_ENV].clone();
    let soon = (chrono::Utc::now() + chrono::Duration::seconds(8)).to_rfc3339();
    let old_id = old.id.clone();
    let hub = hub
        .restart(move |doc| {
            let session = doc["sessions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == old_id.as_str())
                .unwrap();
            assert_eq!(session["ending"]["phase"], "await_final", "{session}");
            session["ending"]["deadline"] = json!(soon);
        })
        .await;
    old.env(Some(&before)).await;
    let view = hub.session(&old.id).await;
    assert_eq!(view["ending"]["id"], request, "{view}");
    let deadline = Instant::now() + WAIT;
    loop {
        let view = hub.session(&old.id).await;
        if view["ending"].is_null() {
            assert_eq!(view["state"], "running", "{view}");
            assert!(view["ended"].is_null(), "{view}");
            break;
        }
        assert!(Instant::now() < deadline, "never called off: {view}");
        sleep(Duration::from_millis(100)).await;
    }
    assert!(hub.named("new").await.is_none());
    assert_eq!(waiting(&hub.queue(&old.id).await), ["queued before"]);
    hub.told(
        &lead,
        "was called off: it was still waiting for its final prompt to be delivered",
    )
    .await;
    hub.told(&lead, "new was not started").await;
}

async fn respawned(hub: &TestHub, agent: &Agent, previous: &str) -> HashMap<String, String> {
    let env = agent.env(Some(previous)).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let view = hub.session(&agent.id).await;
        if view["state"] == "running" && view["stale"].is_null() {
            return env;
        }
        assert!(Instant::now() < deadline, "never running again: {view}");
        sleep(Duration::from_millis(25)).await;
    }
}

fn argv(agent: &Agent) -> Vec<String> {
    String::from_utf8_lossy(&std::fs::read(agent.path("argv")).unwrap())
        .split('\0')
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upgrade_relaunches_agents_at_rest_and_never_interrupts_busy_ones() {
    let mut hub = TestHub::start().await;
    let idle = hub.claude("idle", None, json!({})).await;
    let busy = hub.claude("busy", None, json!({})).await;
    let kept = hub.claude("kept", None, json!({})).await;
    let fresh = hub.claude("fresh", None, json!({})).await;
    std::fs::remove_file(&fresh.transcript).unwrap();
    idle.turn().await;
    busy.hook("UserPromptSubmit", json!({"prompt": "long job"}))
        .await;
    kept.turn().await;
    hub.post(
        &format!("/api/sessions/{}/relaunch", kept.id),
        json!({ "never": true }),
    )
    .await;
    let secret = |a: &Agent| {
        let path = a.path("env");
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .find_map(|l| {
                l.strip_prefix(&format!("{}=", report::SECRET_ENV))
                    .map(str::to_owned)
            })
            .unwrap()
    };
    let (idle_secret, busy_secret, kept_secret, fresh_secret) =
        (secret(&idle), secret(&busy), secret(&kept), secret(&fresh));
    hub.post(
        &format!("/api/sessions/{}/queue", busy.id),
        json!({ "text": "AFTER-UPGRADE" }),
    )
    .await;

    let (marked, _) = hub.hub.mark_stale("0.0.1");
    assert_eq!(marked, 4);

    respawned(&hub, &idle, &idle_secret).await;
    let args = argv(&idle);
    let conversation = hub.session(&idle.id).await["agent_session_id"].clone();
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--resume" && json!(w[1]) == conversation),
        "{args:?}"
    );
    let view = hub.session(&idle.id).await;
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["stale"].is_null(), "{view}");
    let deadline = Instant::now() + WAIT;
    while !hub
        .kinds(&idle.id)
        .await
        .iter()
        .any(|k| k == "session.relaunched")
    {
        assert!(Instant::now() < deadline, "no session.relaunched event");
        sleep(Duration::from_millis(50)).await;
    }
    idle.hook("SessionStart", json!({})).await;

    sleep(WOULD_HAVE).await;
    assert_eq!(secret(&busy), busy_secret);
    let view = hub.session(&busy.id).await;
    assert!(view["stale"].is_object(), "{view}");
    assert!(view["stale"]["held"].is_null(), "{view}");
    assert_eq!(view["stale"]["waits"], "working", "{view}");
    assert!(!busy.typed().contains("AFTER-UPGRADE"));
    assert_eq!(secret(&kept), kept_secret);
    assert_eq!(secret(&fresh), fresh_secret);
    let view = hub.session(&kept.id).await;
    assert!(
        view["stale"]["held"]
            .as_str()
            .unwrap()
            .contains("opted out"),
        "{view}"
    );
    let view = hub.session(&fresh.id).await;
    assert!(
        view["stale"]["held"]
            .as_str()
            .unwrap()
            .contains("cannot be resumed"),
        "{view}"
    );

    busy.hook("Stop", json!({})).await;
    respawned(&hub, &busy, &busy_secret).await;
    let typed_before = busy.typed();
    assert!(!typed_before.contains("AFTER-UPGRADE"), "{typed_before}");
    let view = hub.session(&busy.id).await;
    assert!(view["stale"].is_null(), "{view}");
    busy.hook("SessionStart", json!({})).await;
    busy.typed_has("AFTER-UPGRADE").await;
    assert!(
        !busy.typed()[..typed_before.len()].contains("AFTER-UPGRADE"),
        "delivered into the old process"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaunch_all_relaunches_every_agent_at_its_next_safe_point() {
    let mut hub = TestHub::start().await;
    let idle = hub.claude("idle", None, json!({})).await;
    let busy = hub.claude("busy", None, json!({})).await;
    idle.turn().await;
    busy.hook("UserPromptSubmit", json!({"prompt": "long job"}))
        .await;
    let idle_before = idle.env(None).await[report::SECRET_ENV].clone();
    let busy_before = busy.env(None).await[report::SECRET_ENV].clone();

    let done = hub
        .post("/api/sessions/relaunch-all", json!({ "kinds": ["claude"] }))
        .await;
    assert_eq!(done["relaunched"], true, "{done}");
    assert_eq!(done["updates"], json!([]), "{done}");
    assert_eq!(done["sessions"].as_array().unwrap().len(), 2, "{done}");
    assert_eq!(
        done["message"], "2 sessions relaunch at their next safe point, one at a time",
        "{done}"
    );

    respawned(&hub, &idle, &idle_before).await;
    sleep(WOULD_HAVE).await;
    assert_eq!(busy.env(None).await[report::SECRET_ENV], busy_before);
    let view = hub.session(&busy.id).await;
    assert_eq!(
        view["stale"]["cause"], "on the operator's relaunch of every session",
        "{view}"
    );
    assert_eq!(view["stale"]["waits"], "working", "{view}");

    busy.hook("Stop", json!({})).await;
    respawned(&hub, &busy, &busy_before).await;
}

fn fail_updates(program: &Path) {
    let real = program.with_extension("real");
    let moved = std::fs::rename(program, &real);
    assert!(moved.is_ok(), "{}: {moved:?}", program.display());
    support::write_script(
        program,
        &format!(
            "#!/bin/sh\n[ \"$1\" = update ] && {{ echo 'no network'; exit 1; }}\n\
             exec '{}' \"$@\"\n",
            real.display()
        ),
    );
}

async fn started_as(hub: &TestHub, kind: &str, name: &str) -> Agent {
    let view = hub
        .post(
            "/api/sessions",
            json!({"workspace_id": hub.workspace, "kind": kind, "name": name,
                   "cols": 100, "rows": 30}),
        )
        .await;
    Agent {
        name: name.into(),
        id: support::text(&view, "id").to_owned(),
        log: hub.root.join("log"),
        transcript: hub.root.join("log/none.jsonl"),
        hub: format!("http://{}", hub.addr),
        http: hub.http.clone(),
    }
}

async fn resumable_codex(hub: &TestHub, name: &str) -> Agent {
    let thread = "01a07c85-9201-7123-8801-041350ceed6a";
    let day = hub.root.join("codex-home/sessions/2026/11/02");
    let meta = json!({"timestamp": "2026-11-02T10:00:00Z", "type": "session_meta",
        "payload": {"id": thread, "timestamp": "2026-11-02T10:00:00Z"}});
    support::write(
        &day.join(format!("rollout-2026-11-02T10-00-00-{thread}.jsonl")),
        &format!("{meta}\n"),
    );
    let agent = started_as(hub, "codex", name).await;
    let done = json!({"type": "agent-turn-complete", "thread-id": thread, "turn-id": "t1",
                      "last-assistant-message": "done"});
    support::report(&agent.env(None).await, "codex", "notify", done).await;
    agent
}

async fn resumable_gemini(hub: &TestHub, name: &str) -> Agent {
    let conversation = "3e7043a5-65fe-47b0-beeb-e65c36376721";
    let logs = hub.root.join(format!(
        "gemini-home/brain/{conversation}/.system_generated/logs"
    ));
    support::write(&logs.join("transcript_full.jsonl"), "");
    let agent = started_as(hub, "gemini", name).await;
    let of = json!({"conversationId": conversation, "rootConversationId": conversation,
                    "invocationNum": 0, "lastUserInput": "hi"});
    for event in ["SessionStart", "PreInvocation", "Stop"] {
        support::report(&agent.env(None).await, "gemini", event, of.clone()).await;
    }
    agent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_relaunch_goes_on_with_the_conversation_while_it_exists() {
    let mut hub = TestHub::start().await;
    hub.claude("cl", None, json!({})).await;
    for other in ["no-codex", "no-agy"] {
        std::fs::copy(
            hub.root.join("bin/claude"),
            hub.root.join("bin").join(other),
        )
        .unwrap();
    }
    let codex = resumable_codex(&hub, "cx").await;
    let gemini = resumable_gemini(&hub, "gm").await;
    for (agent, flag, gone) in [
        (&codex, "resume", "codex-home/sessions"),
        (&gemini, "--conversation", "gemini-home/brain"),
    ] {
        let relaunched = async || {
            let before = agent.env(None).await[report::SECRET_ENV].clone();
            hub.post(&format!("/api/sessions/{}/kill", agent.id), json!({}))
                .await;
            support::eventually_async("the end", WAIT, async || {
                hub.session(&agent.id).await["state"] == "exited"
            })
            .await;
            hub.post(&format!("/api/sessions/{}/relaunch", agent.id), json!({}))
                .await;
            respawned(&hub, agent, &before).await;
            argv(agent)
        };
        let known = hub.session(&agent.id).await["agent_session_id"].clone();
        let args = relaunched().await;
        let at = args.iter().position(|a| a == flag);
        let at = at.unwrap_or_else(|| panic!("{} came back blank: {args:?}", agent.name));
        assert_eq!(args[at + 1], known.as_str().unwrap(), "{args:?}");
        std::fs::remove_dir_all(hub.root.join(gone)).unwrap();
        let args = relaunched().await;
        assert!(!args.iter().any(|a| a == flag), "{args:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_agent_update_holds_back_only_that_agents_sessions() {
    for (fails, label, program) in [
        ("codex", "Codex", "no-codex"),
        ("claude", "Claude Code", "claude"),
        ("gemini", "Gemini", "no-agy"),
    ] {
        let mut hub = TestHub::start().await;
        for other in ["no-codex", "no-agy"] {
            std::fs::copy(
                hub.root.join("bin/claude"),
                hub.root.join("bin").join(other),
            )
            .unwrap();
        }
        let claude = hub.claude("cl", None, json!({})).await;
        claude.turn().await;
        let codex = resumable_codex(&hub, "cx").await;
        let gemini = resumable_gemini(&hub, "gm").await;
        let agents = [("claude", &claude), ("codex", &codex), ("gemini", &gemini)];
        let (kept, moved): (Vec<_>, Vec<_>) =
            agents.into_iter().partition(|(kind, _)| *kind == fails);
        let kept = kept[0].1;
        fail_updates(&hub.root.join("bin").join(program));
        let kept_before = kept.env(None).await[report::SECRET_ENV].clone();
        let mut before = Vec::new();
        for (_, agent) in &moved {
            before.push(agent.env(None).await[report::SECRET_ENV].clone());
        }

        let done = hub
            .post("/api/sessions/relaunch-all", json!({ "update": true }))
            .await;
        assert_eq!(done["relaunched"], true, "{done}");
        let names: Vec<&str> = done["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert_eq!(names.len(), 2, "{done}");
        assert!(!names.contains(&kept.name.as_str()), "{done}");
        let updates = done["updates"].as_array().unwrap();
        assert_eq!(updates.len(), 3, "{done}");
        for update in updates {
            assert_eq!(update["ok"], update["kind"] != fails, "{done}");
        }
        let message = done["message"].as_str().unwrap();
        assert!(
            message.contains(&format!(
                "{label} update failed: no network ({} keeps running as it is)",
                kept.name
            )) && message.contains("2 sessions relaunch at their next safe point"),
            "{message}"
        );

        for ((_, agent), before) in moved.iter().zip(&before) {
            respawned(&hub, agent, before).await;
        }
        sleep(WOULD_HAVE).await;
        assert_eq!(kept.env(None).await[report::SECRET_ENV], kept_before);
        let view = hub.session(&kept.id).await;
        assert!(view["stale"].is_null(), "{view}");
        assert_eq!(view["state"], "running", "{view}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaunching_a_selection_relaunches_only_those() {
    let mut hub = TestHub::start().await;
    let picked = hub.claude("picked", None, json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    picked.turn().await;
    other.turn().await;
    let picked_before = picked.env(None).await[report::SECRET_ENV].clone();
    let other_before = other.env(None).await[report::SECRET_ENV].clone();

    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            "/api/sessions/relaunch-all",
            Some(json!({ "ids": [picked.id, "nope"] })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(hub.session(&picked.id).await["stale"].is_null());

    let done = hub
        .post("/api/sessions/relaunch-all", json!({ "ids": [picked.id] }))
        .await;
    assert_eq!(
        done["message"], "picked relaunches at its next safe point",
        "{done}"
    );
    respawned(&hub, &picked, &picked_before).await;
    sleep(WOULD_HAVE).await;
    assert_eq!(other.env(None).await[report::SECRET_ENV], other_before);
    assert!(hub.session(&other.id).await["stale"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relaunch_now_stops_what_an_idle_agent_left_running() {
    let mut hub = TestHub::start().await;
    std::fs::write(hub.root.join("log/spawn-next"), "").unwrap();
    let agent = hub.claude("server", None, json!({})).await;
    let job: u32 = std::fs::read_to_string(agent.path("bg"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    agent.turn().await;
    let before = agent.env(None).await[report::SECRET_ENV].clone();

    hub.post("/api/sessions/relaunch-all", json!({ "ids": [agent.id] }))
        .await;
    sleep(WOULD_HAVE).await;
    assert_eq!(agent.env(None).await[report::SECRET_ENV], before);
    let view = hub.session(&agent.id).await;
    let waits = view["stale"]["waits"].as_str().unwrap_or_default();
    assert!(
        waits.contains("it started still run")
            && waits.contains(": ")
            && waits.contains(" sleep 300"),
        "{view}"
    );

    hub.post(
        "/api/sessions/relaunch-all",
        json!({ "ids": [agent.id], "now": true }),
    )
    .await;
    respawned(&hub, &agent, &before).await;
    let deadline = Instant::now() + WAIT;
    while std::fs::read_to_string(format!("/proc/{job}/stat"))
        .is_ok_and(|stat| !stat.contains(") Z "))
    {
        assert!(Instant::now() < deadline, "the job outlived the relaunch");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_close_leaves_work_outside_the_terminal_running_and_the_session_on_the_hub() {
    let mut hub = TestHub::start().await;
    std::fs::write(hub.root.join("log/spawn-next"), "").unwrap();
    let agent = hub.claude("server", None, json!({})).await;
    let job: u32 = std::fs::read_to_string(agent.path("bg"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let alive = |pid: u32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z "))
    };
    agent.turn().await;

    let done = support::eventually_async("the session at rest", WAIT, async || {
        let (status, done) = hub
            .call(
                reqwest::Method::POST,
                &format!("/api/sessions/{}/close", agent.id),
                Some(json!({})),
            )
            .await;
        if status == StatusCode::OK {
            Ok(done)
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{done}");
            Err(done)
        }
    })
    .await;
    assert_eq!(done["dropped"], false, "{done}");
    let view = hub.ended(&agent.id).await;
    assert_eq!(view["ended"]["by"], json!({"kind": "operator"}), "{view}");
    assert_eq!(view["ended"]["kept"], true, "{view}");
    assert!(
        view["ended"]["killed"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|p| p["pid"] != job),
        "{view}"
    );
    let gone = timeout(WOULD_HAVE, hub.gone(&agent.id)).await;
    assert!(gone.is_err(), "the Close dropped it off the hub");
    assert!(alive(job), "the Close killed the job outside the terminal");
    let stopped = std::process::Command::new("kill")
        .arg(job.to_string())
        .status();
    assert!(stopped.as_ref().is_ok_and(|s| s.success()), "{stopped:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_report_inside_an_open_turn_does_not_relaunch_it() {
    let mut hub = TestHub::start().await;
    let agent = hub.claude("thinking", None, json!({})).await;
    agent.turn().await;
    agent
        .hook(
            "UserPromptSubmit",
            json!({"prompt": "(a background task finished)"}),
        )
        .await;
    let call = json!({"tool_name": "Bash", "tool_use_id": "tu1",
                      "tool_input": {"command": "true"}});
    agent.hook("PreToolUse", call.clone()).await;
    agent.hook("PostToolUse", call).await;
    agent
        .hook("Notification", json!({"notification_type": "idle_prompt"}))
        .await;
    let before = agent.env(None).await[report::SECRET_ENV].clone();
    hub.hub.mark_stale("0.0.1");
    sleep(WOULD_HAVE).await;
    assert_eq!(agent.env(None).await[report::SECRET_ENV], before);
    let view = hub.session(&agent.id).await;
    assert_eq!(view["stale"]["waits"], "its turn is still open", "{view}");

    agent.hook("Stop", json!({})).await;
    respawned(&hub, &agent, &before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_answers_are_formatted_by_the_hub_and_reach_the_asker() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("typed", None, json!({})).await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": "set up"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu1",
        "tool_input": {"kind": "answer", "text": "Four facts before I set up the profile.",
            "questions": [
                {"theme": "Shell", "text": "Which shell?", "options": ["bash", "fish"], "recommended": 0},
                {"theme": "Targets", "text": "Which targets?", "type": "multi",
                 "options": ["linux musl", "macOS aarch64"], "recommended": [0]},
                {"theme": "Author email", "text": "Which email?", "type": "text", "format": "email"},
                {"theme": "Ship", "text": "Ship today?", "type": "confirm", "recommended": "yes"},
                {"text": "sw_vers output:", "type": "output", "command": "sw_vers"}]}});
    asker.hook("PreToolUse", ask.clone()).await;
    asker.hook("PostToolUse", ask).await;
    asker
        .hook("Stop", json!({"last_assistant_message": "Asked."}))
        .await;
    let deadline = Instant::now() + WAIT;
    while hub.session(&asker.id).await["agent"]["state"] != "asking" {
        assert!(Instant::now() < deadline, "never asking");
        sleep(Duration::from_millis(25)).await;
    }
    let path = format!("/api/sessions/{}/answer", asker.id);
    let answers = |email: &str| {
        json!([{"index": 1}, {"indices": [1, 0]}, {"text": email}, {"yes": true},
               {"text": "ProductVersion: 15.1\n"}])
    };
    let (status, said) = hub
        .call(
            reqwest::Method::POST,
            &path,
            Some(json!({"answers": answers("jordan"), "note": "thanks"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{said}");
    assert!(
        said.to_string()
            .contains("question 3: Enter an email address"),
        "{said}"
    );
    let (status, said) = hub
        .call(
            reqwest::Method::POST,
            &path,
            Some(json!({"since": 1, "answers": answers("jordan@example.com")})),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{said}");
    let want = "1. Shell: fish\n2. Targets: linux musl, macOS aarch64\n\
                3. Author email: jordan@example.com\n4. Ship: Yes (recommended)\n\
                5. sw_vers output:\n```\nProductVersion: 15.1\n```\nNote: thanks";
    let preview = hub
        .post(
            &path,
            json!({"answers": answers("jordan@example.com"), "note": "thanks", "preview": true}),
        )
        .await;
    assert_eq!(preview["text"], want, "{preview}");
    sleep(QUIET).await;
    assert!(
        !asker.typed().contains("Shell: fish"),
        "a preview sends nothing"
    );
    let done = hub
        .post(
            &path,
            json!({"answers": answers("jordan@example.com"), "note": "thanks"}),
        )
        .await;
    assert_eq!(done["text"], want, "{done}");
    assert_eq!(done["results"][0]["result"], "sent", "{done}");
    assert!(done["hold"].as_str().unwrap().starts_with("ask:"), "{done}");
    asker
        .typed_has(&String::from_utf8(flywheel_hub::pty::typed_prompt_bytes(want)).unwrap())
        .await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": want}))
        .await;
    let deadline = Instant::now() + WAIT;
    loop {
        let (status, _) = hub
            .call(
                reqwest::Method::POST,
                &path,
                Some(json!({"answers": answers("jordan@example.com")})),
            )
            .await;
        if status == StatusCode::NOT_FOUND {
            break;
        }
        assert!(Instant::now() < deadline, "the ask stayed open: {status}");
        sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_sent_again_while_it_waits_is_queued_once() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("repeats", None, json!({})).await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": "set up"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu1",
        "tool_input": {"kind": "answer", "text": "Open the tunnel?",
            "questions": [{"theme": "Access", "text": "Open it?", "type": "confirm",
                           "recommended": "yes"}]}});
    asker.hook("PreToolUse", ask.clone()).await;
    asker.hook("PostToolUse", ask).await;
    asker
        .hook("Stop", json!({"last_assistant_message": "Asked."}))
        .await;
    support::eventually_async("the ask", WAIT, async || {
        hub.session(&asker.id).await["agent"]["state"] == "asking"
    })
    .await;
    let queue = format!("/api/sessions/{}/queue", asker.id);
    hub.post(&format!("{queue}/pause"), json!({})).await;
    let path = format!("/api/sessions/{}/answer", asker.id);
    let first = hub.post(&path, json!({"answers": [{"yes": true}]})).await;
    assert_eq!(first["results"][0]["result"], "queued", "{first}");
    let again = hub.post(&path, json!({"answers": [{"yes": true}]})).await;
    assert_eq!(
        again["results"][0]["item"], first["results"][0]["item"],
        "{again}"
    );
    let held = hub
        .post(
            "/api/holds/answer",
            json!({"holds": [first["hold"]], "answer": first["text"]}),
        )
        .await;
    assert_eq!(held["results"][0]["said"], "queued", "{held}");
    let pending = async || {
        let (_, view) = hub.call(reqwest::Method::GET, &queue, None).await;
        view["pending"].clone()
    };
    assert_eq!(pending().await, 1);
    let changed = hub.post(&path, json!({"answers": [{"yes": false}]})).await;
    assert_ne!(
        changed["results"][0]["item"], first["results"][0]["item"],
        "{changed}"
    );
    assert_eq!(pending().await, 2);
    hub.post(&path, json!({"answers": [{"yes": true}]})).await;
    assert_eq!(
        pending().await,
        3,
        "an answer changed back is the last word"
    );
    hub.post(&format!("{queue}/clear"), json!({})).await;
    assert_eq!(pending().await, 0);
    let resent = hub.post(&path, json!({"answers": [{"yes": true}]})).await;
    assert_eq!(resent["results"][0]["result"], "queued", "{resent}");
    assert_eq!(pending().await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_asking_the_operator_is_relaunched_only_once_answered() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("asker", None, json!({})).await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu1",
                     "tool_input": {"kind": "answer", "text": "Which region?"}});
    asker.hook("PreToolUse", ask.clone()).await;
    asker.hook("PostToolUse", ask).await;
    asker
        .hook("Stop", json!({"last_assistant_message": "Which region?"}))
        .await;
    let before = asker.env(None).await[report::SECRET_ENV].clone();
    hub.hub.mark_stale("0.0.1");
    sleep(WOULD_HAVE).await;
    assert_eq!(asker.env(None).await[report::SECRET_ENV], before);
    let view = hub.session(&asker.id).await;
    assert_eq!(view["agent"]["state"], "asking", "{view}");

    hub.post(
        &format!("/api/sessions/{}/input", asker.id),
        json!({ "data": "eu-west\r" }),
    )
    .await;
    asker.typed_has("eu-west").await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": "eu-west"}))
        .await;
    sleep(WOULD_HAVE).await;
    assert_eq!(asker.env(None).await[report::SECRET_ENV], before);
    asker.hook("Stop", json!({})).await;
    respawned(&hub, &asker, &before).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagents_cut_short_by_an_exit_do_not_hold_a_relaunch() {
    let mut hub = TestHub::start().await;
    let agent = hub.claude("leaked", None, json!({})).await;
    agent
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    agent
        .hook(
            "SubagentStart",
            json!({"agent_id": "sub1", "agent_type": "general-purpose"}),
        )
        .await;
    agent.hook("Stop", json!({})).await;
    let first = agent.env(None).await[report::SECRET_ENV].clone();
    hub.hub.kill_session(&agent.id).unwrap();
    let deadline = Instant::now() + WAIT;
    while hub.session(&agent.id).await["state"] != "exited" {
        assert!(Instant::now() < deadline, "never exited");
        sleep(Duration::from_millis(25)).await;
    }
    hub.post(&format!("/api/sessions/{}/relaunch", agent.id), json!({}))
        .await;
    let second = agent.env(Some(&first)).await[report::SECRET_ENV].clone();
    agent.hook("SessionStart", json!({})).await;

    hub.hub.mark_stale("0.0.1");
    respawned(&hub, &agent, &second).await;
}

async fn group_of(hub: &TestHub, kind: &str, cause: &str, n: usize) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let listed = hub.get("/api/holds").await;
        let found = listed["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["kind"] == kind && g["cause"] == cause)
            .cloned();
        if let Some(group) = found.filter(|g| g["holds"].as_array().unwrap().len() == n) {
            return group;
        }
        assert!(
            Instant::now() < deadline,
            "never {n} {kind} holds for {cause:?}: {listed}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

async fn decisions(hub: &TestHub, query: &str) -> Vec<Value> {
    hub.get(&format!("/api/decisions?{query}")).await["decisions"]
        .as_array()
        .unwrap()
        .clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn like_holds_are_answered_as_one_and_every_answer_is_kept() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;

    for n in 1..=3 {
        let said = lead
            .ok(
                "start_session",
                json!({"name": format!("w{n}"), "prompt": format!("task {n}")}),
            )
            .await;
        assert!(said.contains("operator"), "{said}");
    }
    let group = group_of(&hub, "awaiting_approval", "start_session from lead", 3).await;
    let ids: Vec<String> = group["holds"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(group["holds"][0]["answers"], json!(["approve", "decline"]));
    let answered = hub
        .post(
            "/api/holds/answer",
            json!({"holds": ids, "answer": "approve", "overrides": {ids[2].clone(): "decline"}}),
        )
        .await;
    let batch = answered["batch"].as_str().expect("a batch").to_owned();
    assert!(
        answered["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["ok"] == true),
        "{answered}"
    );
    assert!(hub.named("w1").await.is_some() && hub.named("w2").await.is_some());
    assert!(hub.named("w3").await.is_none());
    hub.told(&lead, "declined your start request").await;
    let kept = decisions(&hub, "kind=awaiting_approval").await;
    assert_eq!(kept.len(), 3, "{kept:?}");
    let mut answers: Vec<&str> = kept.iter().map(|d| d["answer"].as_str().unwrap()).collect();
    answers.sort_unstable();
    assert_eq!(answers, ["approved", "approved", "declined"]);
    for d in &kept {
        assert_eq!(d["batch"], batch.as_str(), "{d}");
        assert_eq!(d["by"], "operator");
        assert_eq!(d["session_name"], "lead");
        assert!(
            d["question"]
                .as_str()
                .unwrap()
                .starts_with("lead asks to start"),
            "{d}"
        );
    }
    let deadline = Instant::now() + WAIT;
    loop {
        let rows = hub.get("/api/activity?kind=decision.made").await;
        let rows = rows["rows"].as_array().cloned().unwrap_or_default();
        if rows.len() == 3 {
            let text = serde_json::to_string(&rows).unwrap();
            assert!(
                !text.contains("asks to start") && !text.contains("task 1"),
                "{text}"
            );
            assert!(
                text.contains("awaiting approval hold answered by operator"),
                "{text}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "no decision rows: {rows:?}");
        sleep(Duration::from_millis(50)).await;
    }
    let (status, again) = hub
        .call(
            reqwest::Method::POST,
            "/api/holds/answer",
            Some(json!({"holds": [ids[0].clone()], "answer": "approve"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["results"][0]["ok"], false, "{again}");

    let a = hub.claude("asker-a", None, json!({})).await;
    let b = hub.claude("asker-b", None, json!({})).await;
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/owner", a.id),
            Some(json!({ "owner": "lead" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    for agent in [&a, &b] {
        agent
            .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
            .await;
        let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu1",
                         "tool_input": {"kind": "decide", "text": "Which region?",
                                        "options": ["eu-west", "us-east"], "hold": "awaiting_approval",
                                        "recommendation": "eu-west",
                                        "context": "Most users are in Europe; us-east doubles their latency.",
                                        "cause": "deploy region", "recommendation": "eu-west"}});
        agent.hook("PreToolUse", ask.clone()).await;
        agent.hook("PostToolUse", ask).await;
        agent
            .hook("Stop", json!({"last_assistant_message": "Which region?"}))
            .await;
    }
    let group = group_of(&hub, "awaiting_approval", "deploy region", 2).await;
    assert_eq!(group["holds"][0]["recommendation"], "eu-west");
    let hold_of = |agent: &Agent| {
        group["holds"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["session"] == agent.id.as_str())
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (ha, hb) = (hold_of(&a), hold_of(&b));
    let answered = hub
        .post(
            "/api/holds/answer",
            json!({"holds": [ha, hb.clone()], "answer": "eu-west", "overrides": {hb: "skip"}}),
        )
        .await;
    assert!(answered["batch"].is_null(), "one answered: {answered}");
    a.typed_has("eu-west").await;
    assert!(!b.typed().contains("eu-west"));
    a.hook("UserPromptSubmit", json!({"prompt": "eu-west"}))
        .await;
    b.hook(
        "UserPromptSubmit",
        json!({"prompt": "us-east, it is cheaper"}),
    )
    .await;
    let kept = decisions(&hub, "kind=awaiting_approval&session=asker-a").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["question"], "Which region?");
    assert_eq!(kept[0]["recommendation"], "eu-west");
    assert_eq!(kept[0]["answer"], "eu-west");
    assert_eq!(kept[0]["cause"], "deploy region");
    let kept = decisions(&hub, &format!("session={}", b.id)).await;
    assert_eq!(kept[0]["answer"], "us-east, it is cheaper");
    assert_eq!(kept[0]["by"], "operator");
    let c = hub.claude("asker-c", None, json!({})).await;
    c.hook("UserPromptSubmit", json!({"prompt": "deploy"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu2",
                     "tool_input": {"kind": "decide", "text": "Which region now?",
                                    "options": ["eu-west", "us-east"], "hold": "awaiting_approval",
                                    "recommendation": "eu-west",
                                    "context": "Same choice as before, for the new service.",
                                    "cause": "deploy region"}});
    c.hook("PreToolUse", ask.clone()).await;
    c.hook("PostToolUse", ask).await;
    c.hook(
        "Stop",
        json!({"last_assistant_message": "Which region now?"}),
    )
    .await;
    let group = group_of(&hub, "awaiting_approval", "deploy region", 1).await;
    assert_eq!(
        group["previous"]["answer"], "us-east, it is cheaper",
        "{group}"
    );
    assert_eq!(group["previous"]["session_name"], "asker-b");
    assert_eq!(group["previous"]["question"], "Which region?");
    c.hook("UserPromptSubmit", json!({"prompt": "eu-west"}))
        .await;
    a.hook("Stop", json!({"last_assistant_message": "Ship it now?"}))
        .await;
    a.hook(
        "UserPromptSubmit",
        json!({"prompt": "From lead in repo: a message from that agent session\n\nyes"}),
    )
    .await;
    let kept = decisions(&hub, "session=asker-a&kind=needs_input").await;
    assert_eq!(kept[0]["by"], "agent:lead", "{kept:?}");
    assert_eq!(kept[0]["question"], "Ship it now?");
    a.hook(
        "Stop",
        json!({"last_assistant_message": "Restart live now?"}),
    )
    .await;
    for relayed in [
        "<task-notification>\n<status>completed</status>\n</task-notification>",
        "<pasted_content id=\"a405\">\nA worker changed state.\n\n[watch wbda3dfb on `children=x`] 1 event\n</pasted_content id=\"a405\">",
        "From asker-b in repo: a message from that agent session\n\nFYI, nothing needed",
    ] {
        a.hook("UserPromptSubmit", json!({"prompt": relayed})).await;
        a.hook("Stop", json!({"last_assistant_message": "Noted."}))
            .await;
    }
    let kept = decisions(&hub, "session=asker-a&kind=needs_input").await;
    assert_eq!(kept.len(), 1, "a relay answered it: {kept:?}");
    let waiting = hub.get("/api/holds").await.to_string();
    assert!(waiting.contains("Restart live now?"), "{waiting}");
    a.hook("UserPromptSubmit", json!({"prompt": "yes, restart"}))
        .await;
    let kept = decisions(&hub, "session=asker-a&kind=needs_input").await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert_eq!(
        (&kept[0]["question"], &kept[0]["answer"], &kept[0]["by"]),
        (
            &json!("Restart live now?"),
            &json!("yes, restart"),
            &json!("operator")
        )
    );
    let all = decisions(&hub, "").await;
    assert_eq!(all.len(), 8);
    let newest = all[0]["at"].as_i64().unwrap();
    assert_eq!(decisions(&hub, &format!("since={newest}")).await.len(), 1);
    let (status, _) = hub
        .call(reqwest::Method::GET, "/api/decisions?kind=bogus", None)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_ruling_change_tells_the_board_and_a_dropped_link_is_named() {
    use flywheel_hub::rulings::{Enforcement, EnforcementKind, NewRuling, RulingAction};
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let scripts = hub.root.join("repo").join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("guard.sh"), "").unwrap();
    let new = |text: &str, enforced_by: Option<Enforcement>| {
        RulingAction::Record(NewRuling {
            text: text.into(),
            topic: Some("build".into()),
            note: None,
            enforced_by,
            once: false,
        })
    };
    let hook = Enforcement {
        kind: EnforcementKind::Hook,
        pointer: Some("scripts/guard.sh".into()),
    };
    let mut events = hub.hub.subscribe();
    let mut said = Vec::new();
    for action in [
        new("cargo check only", Some(hook.clone())),
        RulingAction::Link("build".into(), hook),
        new("cargo build is fine", None),
        RulingAction::Retire("build".into()),
    ] {
        while events.try_recv().is_ok() {}
        said.push(hub.hub.agent_ruling(&lead.id, action).unwrap());
        let told = timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(flywheel_hub::HubEvent::Sessions) = events.recv().await {
                    break;
                }
            }
        })
        .await;
        assert!(told.is_ok(), "no Sessions event after {:?}", said.last());
    }
    assert!(
        said[2].starts_with(
            "Recorded r2 (replaces r1; its link [hook: scripts/guard.sh] is dropped: link r2 again if it still enforces this)."
        ),
        "{}",
        said[2]
    );
    assert!(said[3].starts_with("Retired r2."), "{}", said[3]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_rulings_survive_its_compaction_and_pass_to_its_successor() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    for agent in [&top, &lead] {
        agent.turn().await;
    }
    let ruling = "record_ruling";
    lead.ok(
        ruling,
        json!({"text": "Keep the old schema for phase 2.", "topic": "schema"}),
    )
    .await;
    lead.ok(
        ruling,
        json!({"text": "Never merge without a review.", "note": "covers workers too"}),
    )
    .await;
    let said = lead
        .ok(
            ruling,
            json!({"text": "Phase 2 moves to schema v2.", "topic": "Schema"}),
        )
        .await;
    assert!(said.starts_with("Recorded r3 (replaces r1).\nCan it be a check? Land one, then record_ruling link r3 with enforced_by and pointer; if it is judgment only, link r3 enforced_by judgment.\nYour rulings"), "{said}");
    assert!(!said.contains("old schema"), "{said}");
    let said = lead
        .ok(
            ruling,
            json!({"text": "No deploys on Fridays.", "enforced_by": "judgment"}),
        )
        .await;
    assert!(said.starts_with("Recorded r4.\nYour rulings"), "{said}");
    let said = lead.ok(ruling, json!({"retire": "r4"})).await;
    assert!(said.starts_with("Retired r4."), "{said}");
    assert!(!said.contains("Fridays"), "{said}");
    let (refused, why) = lead.tool(ruling, json!({"retire": "r4"})).await;
    assert!(refused, "{why}");
    let (refused, why) = lead
        .tool(ruling, json!({"text": "x", "retire": "r2"}))
        .await;
    assert!(refused, "{why}");
    let (refused, why) = lead
        .tool(
            ruling,
            json!({"link": "schema", "enforced_by": "hook", "pointer": "scripts/guard.sh"}),
        )
        .await;
    assert!(
        refused && why.contains("does not exist under your folder"),
        "{why}"
    );
    let (refused, why) = lead.tool(ruling, json!({"link": "schema"})).await;
    assert!(refused && why.contains("link needs enforced_by"), "{why}");
    let (refused, why) = lead
        .tool(ruling, json!({"link": "r9", "enforced_by": "judgment"}))
        .await;
    assert!(refused, "{why}");
    let scripts = hub.root.join("repo").join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("guard.sh"), "").unwrap();
    let said = lead
        .ok(
            ruling,
            json!({"link": "Schema", "enforced_by": "hook", "pointer": "scripts/guard.sh:3"}),
        )
        .await;
    assert!(
        said.starts_with("Linked r3 to [hook: scripts/guard.sh:3]."),
        "{said}"
    );
    assert!(said.contains("[unenforced]"), "{said}");
    let said = lead
        .ok(ruling, json!({"link": "r2", "enforced_by": "judgment"}))
        .await;
    assert!(!said.contains("[unenforced]"), "{said}");
    let status = top.ok("session_status", json!({"to": "lead"})).await;
    assert!(status.contains("operator rulings it holds: 2"), "{status}");

    let env = lead.env(None).await;
    let compacted = report::send(
        std::path::Path::new(&env[report::SOCKET_ENV]),
        &flywheel_hub::report::Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: "SessionStart".into(),
            detail: None,
            payload: Some(json!({"source": "compact"})),
        },
    )
    .unwrap()
    .expect("a compacted session gets a brief");
    assert!(
        compacted.contains("The operator's rulings you recorded"),
        "{compacted}"
    );
    assert!(
        compacted.contains("\n- r2 \"Never merge without a review.\" -- covers workers too"),
        "{compacted}"
    );
    for dropped in ["(lead,", "[judgment]", "[hook:", "schema v2", "left out"] {
        assert!(!compacted.contains(dropped), "{dropped}: {compacted}");
    }
    assert!(!compacted.contains("old schema"), "{compacted}");

    top.ok(
        "replace_session",
        json!({"to": "lead", "name": "lead-2", "prompt": "Carry on.", "final_prompt": "Wrap up."}),
    )
    .await;
    lead.typed_has("Wrap up.").await;
    lead.turn().await;
    hub.gone(&lead.id).await;
    let next = hub.named("lead-2").await.expect("the successor started");
    let next = hub.agent(&next);
    next.env(None).await;
    let prompt = argv(&next).join(" ");
    assert!(
        prompt.contains("- r2 \"Never merge without a review.\" -- covers workers too"),
        "{prompt}"
    );
    assert!(!prompt.contains("schema v2"), "{prompt}");
    next.turn().await;
    let held = next.ok(ruling, json!({})).await;
    assert!(held.starts_with("Your rulings (2):"), "{held}");
    assert!(held.contains("Never merge without a review."), "{held}");
    assert!(held.contains("[hook: scripts/guard.sh:3]"), "{held}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn velocity_shows_the_verifying_spend_share_from_status_lines_and_marks_a_gate_regression() {
    use flywheel_hub::telemetry::{Draft, What, claude, now_ms};
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "feat: f").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let rev = hub.claude("rev", None, json!({})).await;
    rev.turn().await;
    let (code, out, err) = hub_cli(&hub, &["velocity", "--workspace", "ws", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let page: Value = serde_json::from_str(&out).unwrap();
    let repo = format!("{}/.git", page["repo"].as_str().unwrap());

    let now = now_ms();
    let day = 86_400_000;
    let status = |at: i64, cost: f64, input: u64, output: u64| {
        claude::status_line(
            &json!({
                "context_window": {"total_input_tokens": input, "total_output_tokens": output,
                    "used_percentage": input as f64 / 10_000.0, "context_window_size": 1_000_000},
                "cost": {"total_cost_usd": cost}
            }),
            at,
        )
    };
    let tool = |at: i64, id: &str, name: &str, summary: &str| {
        vec![Draft::new(
            at,
            What::ToolStarted {
                id: id.into(),
                name: name.into(),
                summary: Some(summary.into()),
                subagent: None,
            },
        )]
    };
    let hub_event = |at: i64, event: &str, data: Value| {
        Draft::new(
            at,
            What::Hub {
                event: event.into(),
                data,
            },
        )
    };
    let telemetry = hub.hub.telemetry();
    telemetry.record(
        &lead.id,
        [
            status(now - 9000, 1.00, 202_363, 57),
            tool(now - 8000, "t1", "Edit", "/w/src/lib.rs"),
            status(now - 7000, 1.60, 204_603, 7),
            tool(now - 6000, "t2", "Bash", "bash -c 'cargo test -p x'"),
            status(now - 5500, 2.00, 40_000, 973),
            status(now - 5000, 0.10, 3_000, 4),
            tool(now - 4800, "t3", "Read", "/w/src/lib.rs"),
            status(now - 4500, 0.30, 9_000, 216),
        ]
        .concat(),
    );
    telemetry.record(
        &rev.id,
        [
            status(now - 9000, 0.10, 50_000, 5),
            status(now - 4000, 0.70, 30_000, 627),
        ]
        .concat(),
    );
    let gate = |at: i64, held: i64| {
        hub_event(
            at,
            "lease.released",
            json!({"resource": "cpu:test-suite", "holder": {"session": lead.id}, "granted_at": at - held, "waited_ms": 0}),
        )
    };
    let verdict = |at: i64, passes: bool| {
        hub_event(
            at,
            "verdict.recorded",
            json!({"repo": repo, "reviewer": rev.id, "round": 1, "passes": passes}),
        )
    };
    let mut drafts: Vec<Draft> = (0..3)
        .flat_map(|i| {
            [
                gate(now - 8 * day - i, 300_000),
                gate(now - 3000 - i, 600_000),
            ]
        })
        .collect();
    drafts.extend([verdict(now - 8 * day, false), verdict(now - 2000, true)]);
    telemetry.record("hub", drafts);

    let (code, out, err) = hub_cli(&hub, &["velocity", "--workspace", "ws", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let page: Value = serde_json::from_str(&out).unwrap();
    let cents = |v: &Value| v.as_f64().map(|usd| (usd * 100.0).round() as i64);
    let spend = &page["spend"];
    assert_eq!(
        (
            cents(&spend["total_usd"]),
            cents(&spend["verifying_usd"]),
            spend["reviewer_sessions"].as_u64()
        ),
        (Some(180), Some(100), Some(1)),
        "{out}"
    );
    let week = page["weeks"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(
        (cents(&week["spend_usd"]), cents(&week["verify_usd"])),
        (Some(180), Some(100)),
        "{out}"
    );
    let row = |key: &str| {
        page["scorecard"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["key"] == key)
            .cloned()
            .unwrap_or_else(|| panic!("no {key} in {out}"))
    };
    assert_eq!(
        (row("gate")["now"].as_f64(), row("gate")["before"].as_f64()),
        (Some(10.0), Some(5.0)),
        "{out}"
    );
    assert_eq!(row("gate")["verdict"], "regressed", "{out}");
    assert_eq!(
        (
            row("review_pass")["n_now"].as_u64(),
            &row("review_pass")["verdict"]
        ),
        (Some(1), &Value::Null),
        "{out}"
    );
    assert_eq!(page["scorecard"]["regressed"], 1, "{out}");

    let (code, out, err) = hub_cli(&hub, &["velocity", "--workspace", "ws"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains("verifying spend: 55% ($1.00 of $1.80 since "),
        "{out}"
    );
    assert!(
        out.contains("scorecard: last 7 days vs the 7 before, 1 regressed"),
        "{out}"
    );
    assert!(
        out.contains("  gate median (min)           10 n=3       5 n=3  +100%  REGRESSED"),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_already_holding_every_ruling_still_links_its_lineage() {
    use flywheel_hub::rulings::{NewRuling, RulingAction};
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let next = hub.claude("next", None, json!({})).await;
    next.turn().await;
    for id in [&lead.id, &next.id] {
        hub.hub
            .agent_ruling(
                id,
                RulingAction::Record(NewRuling {
                    text: "No AI trailers.".into(),
                    topic: Some("trailers".into()),
                    note: None,
                    enforced_by: None,
                    once: false,
                }),
            )
            .unwrap();
    }
    hub.hub.inherit_rulings(&lead.id, &next.id);
    assert_eq!(hub.hub.rulings(&next.id).len(), 1);
    let links: Vec<_> = hub
        .hub
        .telemetry()
        .ruling_events()
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == flywheel_hub::rulings::INHERITED_EVENT)
        .map(|e| (e.session, e.body))
        .collect();
    assert_eq!(
        links,
        [(next.id.clone(), json!({"from": lead.id, "count": 0}))]
    );
}

async fn hub_cli(hub: &TestHub, verb: &[&str]) -> (i32, String, String) {
    let url = format!("http://{}", hub.addr);
    let token = hub.hub.token().expose().to_owned();
    let mut args: Vec<String> = verb.iter().map(|s| (*s).to_owned()).collect();
    args.extend(["--url".to_owned(), url, "--token".to_owned(), token]);
    tokio::task::spawn_blocking(move || {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = flywheel_hub::cli::run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rulings_are_listed_with_their_link_and_the_unenforced_counted() {
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "feat: f").unwrap();
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    for agent in [&top, &lead] {
        agent.turn().await;
    }
    let (code, out, err) = hub_cli(&hub, &["rulings"]).await;
    assert_eq!((code, out.as_str()), (0, "No rulings held.\n"), "{err}");
    let ruling = "record_ruling";
    lead.ok(
        ruling,
        json!({"text": "No CARGO_TARGET_DIR.", "topic": "build"}),
    )
    .await;
    lead.ok(ruling, json!({"text": "Recommend and proceed."}))
        .await;
    lead.ok(ruling, json!({"text": "No AI trailers."})).await;
    top.ok(ruling, json!({"text": "Land after one review."}))
        .await;
    let scripts = hub.root.join("repo").join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(scripts.join("guard.sh"), "").unwrap();
    lead.ok(
        ruling,
        json!({"link": "build", "enforced_by": "hook", "pointer": "scripts/guard.sh"}),
    )
    .await;
    lead.ok(ruling, json!({"link": "r2", "enforced_by": "judgment"}))
        .await;

    let (code, out, err) = hub_cli(&hub, &["rulings"]).await;
    assert_eq!(code, 0, "{err}");
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 5, "{out}");
    let line = |id: &str, who: &str| {
        lines
            .iter()
            .find(|l| l.starts_with(&format!("{who}  {id}  ")))
            .copied()
            .unwrap_or_else(|| panic!("no {who} {id} in {out}"))
    };
    assert!(
        line("r1", "lead").starts_with("lead  r1  build  hook: scripts/guard.sh  ")
            && line("r1", "lead").ends_with("\"No CARGO_TARGET_DIR.\""),
        "{out}"
    );
    assert!(line("r2", "lead").contains("  -  judgment  "), "{out}");
    assert!(line("r3", "lead").contains("  -  unenforced  "), "{out}");
    assert!(line("r1", "top").contains("  -  unenforced  "), "{out}");
    assert_eq!(lines[4], "4 rulings, 2 unenforced", "{out}");

    let (code, out, err) = hub_cli(&hub, &["rulings", "--unenforced"]).await;
    assert_eq!(code, 0, "{err}");
    let shown: Vec<&str> = out.lines().collect();
    assert_eq!(shown.len(), 3, "{out}");
    assert!(
        shown
            .iter()
            .all(|l| !l.contains("judgment") && !l.contains("hook:"))
    );
    assert_eq!(shown[2], "4 rulings, 2 unenforced");

    let (code, out, err) = hub_cli(
        &hub,
        &["rulings", "--session", "lead", "--unenforced", "--json"],
    )
    .await;
    assert_eq!(code, 0, "{err}");
    let found: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        (found["held"].as_u64(), found["unenforced"].as_u64()),
        (Some(3), Some(1))
    );
    let listed = found["rulings"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{out}");
    assert_eq!(listed[0]["id"], "r3");
    assert_eq!(listed[0]["session_name"], "lead");
    assert_eq!(listed[0]["unenforced"], true);

    let (code, _, err) = hub_cli(&hub, &["rulings", "--session", "nobody"]).await;
    assert_eq!(code, 1);
    assert!(
        err.contains("no session has id or name \"nobody\""),
        "{err}"
    );

    let (code, out, err) = hub_cli(&hub, &["velocity", "--workspace", "ws", "--json"]).await;
    assert_eq!(code, 0, "{err}");
    let page: Value = serde_json::from_str(&out).unwrap();
    let rules = &page["rules"];
    assert_eq!(
        (rules["before"].as_u64(), rules["now"].as_u64()),
        (Some(0), Some(1)),
        "{out}"
    );
    assert_eq!(rules["steps"][0]["added"], 1, "{out}");
    let (code, out, err) = hub_cli(&hub, &["velocity", "--workspace", "ws"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(
        out.contains(
            "enforced rules: 1 rulings linked to a hook, lint, test, or structure check, +1 since"
        ),
        "{out}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_state_is_one_snapshot_restored_after_compaction_and_inherited() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    for agent in [&top, &lead] {
        agent.turn().await;
    }
    let save = "save_state";
    let said = lead.ok(save, json!({})).await;
    assert_eq!(said, "You have no saved state.");
    let said = lead
        .ok(save, json!({"text": "Decided: v1 schema. Next: migrate."}))
        .await;
    assert!(said.starts_with("Saved (34 of 1500 chars)."), "{said}");
    let said = lead
        .ok(
            save,
            json!({"text": "Decided: v2 schema (v1 lost rows). In flight: w1 migrates. Next: land."}),
        )
        .await;
    assert!(
        said.contains("; replaces the one saved just now)"),
        "{said}"
    );
    let read = lead.ok(save, json!({})).await;
    assert!(read.contains("In flight: w1 migrates."), "{read}");
    assert!(!read.contains("v1 schema."), "{read}");
    let past = lead.ok(save, json!({"history": 5})).await;
    assert!(
        past.starts_with("Your last 2 saves, newest first:"),
        "{past}"
    );
    let (v2, v1) = (
        past.find("Decided: v2 schema").unwrap(),
        past.find("Decided: v1 schema").unwrap(),
    );
    assert!(v2 < v1, "{past}");
    let api = hub.get(&format!("/api/sessions/{}/state", lead.id)).await;
    assert!(
        api["current"]["text"]
            .as_str()
            .unwrap()
            .starts_with("Decided: v2"),
        "{api}"
    );
    assert_eq!(api["history"].as_array().unwrap().len(), 2, "{api}");
    assert_eq!(api["history"][1]["by"], "lead", "{api}");
    let (refused, why) = lead.tool(save, json!({"text": "x".repeat(1501)})).await;
    assert!(
        refused && why.contains("at most 1500") && why.contains("a tool call"),
        "{why}"
    );
    let status = top.ok("session_status", json!({"to": "lead"})).await;
    assert!(
        status.contains("\nsaved state: 70 chars, saved just now by lead"),
        "{status}"
    );

    let env = lead.env(None).await;
    let compacted = report::send(
        std::path::Path::new(&env[report::SOCKET_ENV]),
        &flywheel_hub::report::Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: "SessionStart".into(),
            detail: None,
            payload: Some(json!({"source": "compact"})),
        },
    )
    .unwrap()
    .expect("a compacted session gets a brief");
    assert!(
        compacted.contains("Your saved state (save_state"),
        "{compacted}"
    );
    assert!(compacted.contains("In flight: w1 migrates."), "{compacted}");

    top.ok(
        "replace_session",
        json!({"to": "lead", "name": "lead-2", "prompt": "Carry on.", "final_prompt": "Wrap up."}),
    )
    .await;
    lead.typed_has("Wrap up.").await;
    lead.turn().await;
    hub.gone(&lead.id).await;
    let next = hub.named("lead-2").await.expect("the successor started");
    let next = hub.agent(&next);
    next.env(None).await;
    let prompt = argv(&next).join(" ");
    assert!(prompt.contains("Saved state (just now):"), "{prompt}");
    assert!(prompt.contains("In flight: w1 migrates."), "{prompt}");
    next.turn().await;
    let held = next.ok(save, json!({})).await;
    assert!(held.contains("by lead):\nDecided: v2 schema"), "{held}");
    next.ok(save, json!({"text": "Landed v2."})).await;
    let past = next.ok(save, json!({"history": 20})).await;
    assert!(
        past.starts_with("Your last 3 saves, newest first:"),
        "{past}"
    );
    assert!(past.contains("by lead-2 ---\nLanded v2."), "{past}");
    assert!(past.contains("by lead ---\nDecided: v1 schema"), "{past}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handover_note_stays_short_drops_once_rulings_and_is_shown_to_the_one_handing_off() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let ruling = "record_ruling";
    lead.ok(
        ruling,
        json!({"text": "Skip the flaky test this run only.", "scope": "once"}),
    )
    .await;
    for n in 2..=40 {
        lead.ok(
            ruling,
            json!({"text": format!("Rule {n}: {}", "keep it so. ".repeat(80))}),
        )
        .await;
    }
    let (refused, why) = lead
        .tool(ruling, json!({"retire": "r2", "scope": "once"}))
        .await;
    assert!(refused && why.contains("scope goes with text"), "{why}");
    let listed = lead.ok(ruling, json!({})).await;
    assert!(listed.starts_with("Your rulings (40):"), "{listed}");
    assert!(listed.contains("- r1 (once) \"Skip the flaky"), "{listed}");
    std::fs::write(hub.root.join("repo").join("guard.sh"), "").unwrap();
    lead.ok(
        ruling,
        json!({"link": "r40", "enforced_by": "hook", "pointer": "guard.sh"}),
    )
    .await;
    let state = format!("STOPPED by r3. {}", "s".repeat(1485));
    lead.ok("save_state", json!({"text": state})).await;
    for n in 0..10 {
        lead.ok(
            "watch",
            json!({"check": format!("cat secret-{n}.txt"), "every": "5m", "prompt": "Look."}),
        )
        .await;
    }
    lead.hook(
        "PreToolUse",
        json!({"tool_name": "mcp__flywheel__report_progress", "tool_use_id": "p1",
               "tool_input": {"items": [
                   {"title": "Write the parser", "status": "completed"},
                   {"title": "Wire the CLI", "status": "in_progress"},
                   {"title": "Land it", "status": "pending"},
                   {"title": "z".repeat(400), "status": "pending"}]}}),
    )
    .await;
    lead.hook(
        "Stop",
        json!({"last_assistant_message": format!("Ready. Should I deploy {}?", "it now ".repeat(80))}),
    )
    .await;
    support::eventually_async("the ask", WAIT, async || {
        let snap = hub
            .get(&format!("/api/telemetry/sessions/{}", lead.id))
            .await;
        if snap["session"]["ask"].is_null() {
            Err(snap)
        } else {
            Ok(())
        }
    })
    .await;

    let (refused, why) = lead
        .tool("handoff", json!({"prompt": "g".repeat(1501)}))
        .await;
    assert!(refused && why.contains("at most 1500"), "{why}");
    let goal = "Goal: finish the parser.";
    let said = lead
        .ok("handoff", json!({"prompt": goal, "name": "lead 2"}))
        .await;
    let (head, rest) = said
        .split_once(&format!("\n\n{goal}"))
        .unwrap_or_else(|| panic!("{said}"));
    let composed = format!("{goal}{rest}");
    assert!(
        head.contains(&format!("({} chars;", composed.chars().count())),
        "{said}"
    );
    let note = composed.split_once("\n\n").unwrap().1;
    assert!(
        note.starts_with("--- Handed over by the hub from lead ---"),
        "{note}"
    );
    assert!(note.chars().count() <= 3000, "{}", note.chars().count());
    assert!(
        note.contains("Wire the CLI (in progress); Land it"),
        "{note}"
    );
    assert!(!note.contains("Write the parser"), "{note}");
    assert!(!note.contains("flaky"), "{note}");
    assert!(note.contains(&format!("\n{state}\n")), "{note}");
    assert!(note.contains("- r3 \"Rule 3: keep it so."), "{note}");
    assert!(!note.contains("Rule 40:"), "{note}");
    assert!(
        note.contains("shortened: record_ruling with no arguments lists them.)"),
        "{note}"
    );
    assert!(
        note.contains("Waiting on the operator, whose answer comes to you: "),
        "{note}"
    );
    assert!(note.contains(" check every 5m; "), "{note}");
    assert!(
        note.contains(" more (session_status on yourself lists them)"),
        "{note}"
    );
    assert!(!note.contains("secret-"), "{note}");

    let next = hub
        .post(&format!("/api/sessions/{}/continue", lead.id), json!({}))
        .await;
    let lead2 = hub.agent(&next);
    lead2.env(None).await;
    let prompt = argv(&lead2).join("\n");
    assert!(prompt.contains(&state), "{prompt}");
    assert!(prompt.contains("- r3 \"Rule 3:"), "{prompt}");
    assert!(!prompt.contains("flaky"), "{prompt}");
    lead2.turn().await;
    let held = lead2.ok(ruling, json!({})).await;
    assert!(held.starts_with("Your rulings (39):"), "{held}");
    assert!(!held.contains("flaky"), "{held}");
    let state = lead2.ok("save_state", json!({"history": 1})).await;
    assert!(state.contains(&"s".repeat(1485)), "{state}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_cost_counts_the_sessions_under_it() {
    let mut hub = TestHub::start().await;
    let top = hub.claude("top", None, json!({})).await;
    hub.policy(&top, "allowed").await;
    let lead = hub.claude("lead", Some(&top), json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    for (agent, cost) in [(&top, 1.0), (&lead, 2.0), (&kid, 0.5)] {
        agent.turn().await;
        agent
            .hook("statusline", json!({"cost": {"total_cost_usd": cost}}))
            .await;
    }
    let status = |to: &'static str| top.ok("session_status", json!({"to": to}));
    let deadline = Instant::now() + WAIT;
    loop {
        let said = status("lead").await;
        if said.contains("\ncost: $2.00; $2.50 with the 1 session under it") {
            break;
        }
        assert!(Instant::now() < deadline, "{said}");
        sleep(Duration::from_millis(50)).await;
    }
    let said = status("kid").await;
    assert!(said.contains("\ncost: $0.50\n"), "{said}");
    let said = lead.ok("session_status", json!({"to": "top"})).await;
    assert!(
        said.contains("cost: $1.00; $3.50 with the 2 sessions under it"),
        "{said}"
    );
}

async fn pinned_answer(hub: &TestHub, id: &str) -> Value {
    hub.session(id).await["answer"].clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_answer_to_the_operators_last_prompt_stays_pinned() {
    let mut hub = TestHub::start().await;
    let agent = hub.claude("solo", None, json!({})).await;
    agent
        .hook("UserPromptSubmit", json!({"prompt": "Simplify the plan?"}))
        .await;
    agent
        .hook(
            "Stop",
            json!({"last_assistant_message": "Yes: three steps.\n\n1. A\n2. B\n3. C"}),
        )
        .await;
    let deadline = Instant::now() + WAIT;
    while pinned_answer(&hub, &agent.id).await.is_null() {
        assert!(Instant::now() < deadline, "nothing pinned");
        sleep(Duration::from_millis(50)).await;
    }
    let answer = pinned_answer(&hub, &agent.id).await;
    assert_eq!(answer["prompt"], "Simplify the plan?");
    assert!(
        answer["text"].as_str().unwrap().ends_with("3. C"),
        "{answer}"
    );
    agent
        .hook(
            "UserPromptSubmit",
            json!({"prompt": "From the flywheel hub: your message abc was delivered."}),
        )
        .await;
    agent
        .hook("Stop", json!({"last_assistant_message": "Noted."}))
        .await;
    sleep(WOULD_HAVE).await;
    assert_eq!(pinned_answer(&hub, &agent.id).await, answer);
    agent
        .hook("UserPromptSubmit", json!({"prompt": "And step 2?"}))
        .await;
    agent
        .hook(
            "Stop",
            json!({"last_assistant_message": "B is the migration."}),
        )
        .await;
    let deadline = Instant::now() + WAIT;
    while pinned_answer(&hub, &agent.id).await["prompt"] != "And step 2?" {
        assert!(Instant::now() < deadline, "not replaced");
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        pinned_answer(&hub, &agent.id).await["text"],
        "B is the migration."
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_dies_wakes_its_lead_and_one_it_ended_does_not() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let ended = hub.claude("ended-kid", Some(&lead), json!({})).await;
    let dead = hub.claude("dead-kid", Some(&lead), json!({})).await;
    for agent in [&lead, &ended, &dead] {
        agent.turn().await;
    }
    let watches = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    assert!(
        !watches["watches"][0]["filter"]["states"]
            .as_array()
            .unwrap()
            .contains(&json!("ended")),
        "{watches}"
    );
    let (status, _) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/kill", dead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    lead.typed_has("session.finished").await;
    assert!(lead.typed().contains("dead-kid"), "{}", lead.typed());
    lead.turn().await;
    lead.ok("end_session", json!({"to": "ended-kid", "mode": "at_rest"}))
        .await;
    hub.gone(&ended.id).await;
    sleep(Duration::from_secs(4)).await;
    let typed = lead.typed();
    assert_eq!(typed.matches("session.finished").count(), 1, "{typed}");
    assert!(!typed.contains("ended-kid (id"), "{typed}");
    let log = hub.get("/api/log?limit=1000").await;
    let finished: Vec<&Value> = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| {
            e["session"] == ended.id.as_str()
                && e["kind"] == "session.finished"
                && e["body"]["reason"] == "exited"
        })
        .collect();
    assert_eq!(finished.len(), 1, "{log}");
    assert_eq!(finished[0]["body"]["by"], lead.id.as_str(), "{log}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workers_status_shows_its_branch_tip_and_what_it_has_not_read() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "1\n").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-q", "-m", "fix the bench"]);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    let peer = hub.claude("peer", None, json!({})).await;
    for agent in [&lead, &kid, &peer] {
        agent.turn().await;
    }
    kid.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    peer.ok(
        "message_session",
        json!({"to": "kid", "text": "Rebase first."}),
    )
    .await;
    let status = lead.ok("session_status", json!({"to": "kid"})).await;
    assert!(status.contains("\ntip: main at "), "{status}");
    assert!(status.contains(" fix the bench"), "{status}");
    assert!(
        status.contains("unread: 1 queued message (oldest ") && status.contains("from peer)"),
        "{status}"
    );
    kid.hook("Stop", json!({})).await;
    kid.typed_has("Rebase first.").await;
    kid.hook("UserPromptSubmit", json!({"prompt": "Rebase first."}))
        .await;
    let deadline = Instant::now() + WAIT;
    loop {
        let status = lead.ok("session_status", json!({"to": "kid"})).await;
        if !status.contains("unread:") {
            break;
        }
        assert!(Instant::now() < deadline, "still unread: {status}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_agent_rewrites_its_own_watch_prompt_and_no_one_elses() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    for agent in [&lead, &other] {
        agent.turn().await;
    }
    let armed = lead
        .ok(
            "watch",
            json!({"every": "6h", "prompt": "Drive the release."}),
        )
        .await;
    let listed = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    let id = listed["watches"][0]["id"].as_str().unwrap().to_owned();
    assert!(armed.contains(&id[..7]), "{armed}");
    let said = lead
        .ok(
            "watch",
            json!({"id": id, "prompt": "Release shipped: check the soak."}),
        )
        .await;
    assert!(said.contains("now says: Release shipped"), "{said}");
    let listed = hub.get(&format!("/api/watches?session={}", lead.id)).await;
    assert_eq!(
        listed["watches"][0]["prompt"],
        "Release shipped: check the soak."
    );
    assert!(listed["watches"][0]["time"].is_object(), "{listed}");
    let (refused, why) = other
        .tool("watch", json!({"id": id, "prompt": "mine now"}))
        .await;
    assert!(refused && why.contains("not yours"), "{why}");
    let (refused, why) = lead
        .tool("watch", json!({"id": id, "prompt": "x", "every": "1h"}))
        .await;
    assert!(refused && why.contains("give only prompt"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_message_goes_into_its_workers_running_turn_and_a_peers_waits() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let kid = hub.claude("kid", Some(&lead), json!({})).await;
    let peer = hub.claude("peer", None, json!({})).await;
    for agent in [&lead, &kid, &peer] {
        agent.turn().await;
    }
    kid.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    let said = lead
        .ok(
            "message_session",
            json!({"to": "kid", "text": "Rebase first."}),
        )
        .await;
    assert!(said.contains("Delivered to kid mid-turn"), "{said}");
    kid.typed_has("Rebase first.").await;
    let said = lead
        .ok(
            "message_session",
            json!({"to": "kid", "text": "Then run the tests."}),
        )
        .await;
    assert!(said.contains("mid-turn if it is still working"), "{said}");
    let said = peer
        .ok(
            "message_session",
            json!({"to": "kid", "text": "FYI the bench moved."}),
        )
        .await;
    assert!(said.contains("when its turn is done"), "{said}");
    sleep(Duration::from_millis(400)).await;
    assert!(
        !kid.typed().contains("Then run the tests."),
        "{}",
        kid.typed()
    );
    kid.hook("UserPromptSubmit", json!({"prompt": "Rebase first."}))
        .await;
    kid.typed_has("Then run the tests.").await;
    assert!(!kid.typed().contains('\u{18}'), "Enter, not send-now");
    kid.hook("UserPromptSubmit", json!({"prompt": "Then run the tests."}))
        .await;
    kid.hook("statusline", json!({"version": "2.1.330"})).await;
    peer.ok(
        "message_session",
        json!({"to": "kid", "text": "Stop: main is broken.", "priority": true}),
    )
    .await;
    kid.typed_has("Stop: main is broken.").await;
    kid.typed_has("\u{18}\u{13}").await;
    sleep(Duration::from_millis(400)).await;
    assert!(
        !kid.typed().contains("FYI the bench moved."),
        "{}",
        kid.typed()
    );
    kid.hook(
        "UserPromptSubmit",
        json!({"prompt": "Stop: main is broken."}),
    )
    .await;
    kid.hook("Stop", json!({})).await;
    kid.typed_has("FYI the bench moved.").await;
}

#[tokio::test]
async fn a_lead_and_its_workers_are_one_workstream_told_from_evidence() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "0\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let done = hub
        .claude(
            "done-w",
            Some(&lead),
            json!({"worktree": {"task": "feat-a"}}),
        )
        .await;
    let messy = hub
        .claude(
            "messy-w",
            Some(&lead),
            json!({"worktree": {"task": "feat-b"}}),
        )
        .await;
    let solo = hub.claude("solo", None, json!({})).await;
    for agent in [&lead, &done, &messy, &solo] {
        agent.turn().await;
    }
    lead.hook(
        "PreToolUse",
        json!({"tool_name": "mcp__flywheel__report_progress", "tool_use_id": "p1",
               "tool_input": {"items": [{"title": "Land the board", "status": "in_progress"}]}}),
    )
    .await;
    let dir_of = |view: &Value| PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    let wt = dir_of(&hub.session(&done.id).await);
    let base = git(&wt, &["rev-parse", "HEAD"]);
    for n in 1..=2 {
        std::fs::write(wt.join("f"), format!("{n}\n")).unwrap();
        git(&wt, &["commit", "-q", "-am", &format!("a{n}")]);
    }
    let head = git(&wt, &["rev-parse", "HEAD"]);
    lead.ok(
        "record_review",
        json!({"repo": wt, "base": base, "head": head, "verdict": "READY"}),
    )
    .await;
    std::fs::write(dir_of(&hub.session(&messy.id).await).join("new.txt"), "x").unwrap();
    done.turn().await;
    messy.turn().await;

    let mut last = Value::Null;
    for _ in 0..100 {
        last = hub.get("/api/workstreams").await;
        let first = &last["workstreams"][0];
        if first["committed"] == 1 && first["reviewed"] == 1 && first["uncommitted"] == 1 {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let streams = last["workstreams"].as_array().unwrap();
    assert_eq!(streams.len(), 2, "{last}");
    let first = &streams[0];
    assert_eq!(first["lead"]["name"], "lead", "{last}");
    assert_eq!(first["members"].as_array().unwrap().len(), 2, "{last}");
    assert_eq!(
        first["headline"],
        "On: Land the board. 3 sessions: 1 working, 2 done. 1 with commits (1 reviewed), 1 uncommitted.",
        "{last}"
    );
    let worker = first["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "done-w")
        .unwrap();
    assert_eq!(worker["branch"], "feat-a", "{worker}");
    assert_eq!(
        (worker["ahead"].as_u64(), worker["reviewed"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(streams[1]["lead"]["name"], "solo");
    assert_eq!(streams[1]["headline"], "On: go. 1 done.");
}

#[tokio::test]
async fn the_map_is_read_from_the_code_and_binds_each_sessions_work() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    let write = |path: &str, text: &str| {
        let path = repo.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    write("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n");
    write("crates/core/Cargo.toml", "[package]\nname = \"app-core\"\n");
    write("crates/core/src/lib.rs", "pub mod task;\npub mod store;\n");
    write("crates/core/src/task.rs", "use crate::store::Store;\n");
    write("crates/core/src/store.rs", "pub struct Store;\n");
    write("crates/cli/Cargo.toml", "[package]\nname = \"app-cli\"\n");
    write(
        "crates/cli/src/main.rs",
        "use app_core::task;\nfn main() {}\n",
    );
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let a = hub
        .claude(
            "worker-a",
            Some(&lead),
            json!({"worktree": {"task": "feat-a"}}),
        )
        .await;
    let b = hub
        .claude(
            "worker-b",
            Some(&lead),
            json!({"worktree": {"task": "feat-b"}}),
        )
        .await;
    let helper = hub.claude("helper", Some(&lead), json!({})).await;
    for agent in [&lead, &a, &b, &helper] {
        agent.turn().await;
    }
    let dir_of = |view: &Value| PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    let wa = dir_of(&hub.session(&a.id).await);
    std::fs::write(
        wa.join("crates/cli/src/main.rs"),
        "use app_core::task;\nfn main() { app_core::store::open(); }\n",
    )
    .unwrap();
    git(&wa, &["commit", "-q", "-am", "cli"]);
    let wb = dir_of(&hub.session(&b.id).await);
    std::fs::write(wb.join("crates/core/src/cache.rs"), "pub struct Cache;\n").unwrap();
    std::fs::write(wb.join("crates/cli/src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(repo.join("crates/core/src/extra.rs"), "pub struct X;\n").unwrap();
    a.turn().await;
    b.turn().await;

    let workspace = hub.workspace.clone().unwrap();
    let mut view = Value::Null;
    for _ in 0..100 {
        view = hub.get(&format!("/api/map?workspace={workspace}")).await;
        let stage_of = |id: &str| {
            view["components"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["id"] == id)
                .map(|c| c["stage"].clone())
        };
        if stage_of("cli/(root)") == Some(json!("committed")) {
            break;
        }
        sleep(Duration::from_millis(100)).await;
    }
    let ids: Vec<&str> = view["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        [
            "(root)/(root)",
            "cli/(root)",
            "core/(root)",
            "core/cache",
            "core/extra",
            "core/store",
            "core/task"
        ],
        "{view}"
    );
    let edges: Vec<(String, String)> = view["edges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["from"].as_str().unwrap().into(),
                e["to"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        edges,
        [
            ("cli/(root)".to_owned(), "core/task".to_owned()),
            ("core/task".to_owned(), "core/store".to_owned())
        ]
    );
    let component = |id: &str| {
        view["components"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        component("cli/(root)")["stage"],
        "committed",
        "the most advanced work"
    );
    assert_eq!(
        component("core/cache")["stage"],
        "changing",
        "a new module is placed"
    );
    assert_eq!(component("core/store")["stage"], "on-main");
    let work = view["work"].as_array().unwrap();
    let names: Vec<(&str, &str)> = work
        .iter()
        .map(|w| (w["name"].as_str().unwrap(), w["stage"].as_str().unwrap()))
        .collect();
    assert_eq!(
        names,
        [
            ("worker-a", "committed"),
            ("helper", "changing"),
            ("lead", "changing"),
            ("worker-b", "changing")
        ]
    );
    assert_eq!(work[1]["shared"], true, "{view}");
    assert_eq!(
        work[0]["drift"]["added_edges"],
        json!(["cli/(root) -> core/store"]),
        "{view}"
    );
    assert_eq!(work[0]["drift"]["new_cycles"], json!([]));
    assert_eq!(work[3].get("drift"), None, "no commits, no drift");
    assert_eq!(work[3].get("shared"), None);
    assert_eq!(view["contested"].as_array().unwrap().len(), 1, "{view}");
    assert_eq!(view["contested"][0]["component"], "cli/(root)", "{view}");
    assert_eq!(
        view["contested"][0]["sessions"].as_array().unwrap().len(),
        2
    );
    assert_eq!(view["cycles"], json!([]));
    let missing = hub
        .http
        .get(format!("http://{}/api/map?workspace=nope", hub.addr))
        .bearer_auth(hub.hub.token().expose())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn a_loop_runs_to_its_stop_with_receipts_and_no_prompt_in_between() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let lead = hub.claude("lead", None, json!({})).await;
    let workspace = hub.workspace.clone().unwrap();
    let created = hub
        .post(
            "/api/loops",
            json!({
                "name": "research",
                "goal": "Write found.md naming three things.",
                "workspace_id": workspace,
                "checks": [
                    {"id": "D-1", "command": "test -f found.md"},
                    {"id": "D-2", "command": "grep -q three found.md", "held_out": true},
                    {"id": "F-1", "kind": "form", "command": "test -f README.md"}
                ],
                "stops": {"iterations": 6, "quota_pct": 50, "stall": 3, "minutes": 5},
                "start": true
            }),
        )
        .await;
    let id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(created["state"], "running", "{created}");

    let mut seen = 0;
    let mut prompts = Vec::new();
    for (n, text) in [(1, Some("one\n")), (2, None), (3, Some("one two three\n"))] {
        let current = loop {
            let lp = hub.get(&format!("/api/loops/{id}")).await;
            if lp["current"]["n"] == n && lp["current"]["phase"] == "working" {
                break lp["current"].clone();
            }
            assert!(lp["iterations"].as_array().unwrap().len() < n, "{lp}");
            sleep(Duration::from_millis(100)).await;
        };
        let view = hub.session(current["session"].as_str().unwrap()).await;
        let agent = hub.agent(&view);
        agent.env(None).await;
        let argv = std::fs::read(agent.path("argv")).unwrap();
        prompts.push(String::from_utf8_lossy(&argv).into_owned());
        let dir = PathBuf::from(view["worktree"]["path"].as_str().unwrap());
        assert!(
            dir.ends_with("loop-research"),
            "its own worktree: {}",
            dir.display()
        );
        if let Some(text) = text {
            std::fs::write(dir.join("found.md"), text).unwrap();
        } else {
            std::fs::write(dir.join("scratch.md"), "a dead end\n").unwrap();
        }
        agent
            .hook("UserPromptSubmit", json!({"prompt": "go"}))
            .await;
        agent
            .hook(
                "PreToolUse",
                json!({"tool_name": "WebFetch", "tool_use_id": format!("w{n}"),
                       "tool_input": {"url": format!("https://example.com/{n}")}}),
            )
            .await;
        agent.hook("Stop", json!({})).await;
        seen = n;
    }
    assert_eq!(seen, 3);
    let lp = loop {
        let lp = hub.get(&format!("/api/loops/{id}")).await;
        if lp["state"] != "running" {
            break lp;
        }
        sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(lp["state"], "done", "{lp}");
    assert_eq!(lp["stop_reason"], "all 2 deliverable check(s) pass");
    let rows = lp["iterations"].as_array().unwrap();
    let outcomes: Vec<&str> = rows
        .iter()
        .map(|r| r["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["kept", "negative", "kept"], "{lp}");
    let delivered: Vec<u64> = rows
        .iter()
        .map(|r| r["delivered"].as_u64().unwrap())
        .collect();
    assert_eq!(delivered, [1, 1, 2]);
    assert!(rows[0]["commit"].is_string() && rows[1]["commit"].is_null());
    assert_eq!(rows[1]["changed"], json!(["scratch.md"]));
    assert_eq!(
        rows[0]["receipts"]["fetched"],
        json!(["https://example.com/1"]),
        "{lp}"
    );
    let wt = PathBuf::from(lp["worktree"]["path"].as_str().unwrap());
    assert!(!wt.join("scratch.md").exists());
    assert_eq!(
        std::fs::read_to_string(wt.join("found.md")).unwrap(),
        "one two three\n"
    );
    for prompt in &prompts {
        assert!(prompt.contains("Write found.md naming three things."));
        assert!(
            !prompt.contains("D-2") && !prompt.contains("grep -q three"),
            "{prompt}"
        );
    }
    assert!(prompts[1].contains("iteration 1: kept"), "{}", prompts[1]);
    let queue = hub.get(&format!("/api/sessions/{}/queue", lead.id)).await;
    assert_eq!(queue["items"].as_array().map_or(0, Vec::len), 0, "{queue}");
    let view = hub.session(rows[2]["session"].as_str().unwrap()).await;
    assert_eq!(view["labels"]["loop"], "research", "{view}");
}

#[tokio::test]
async fn a_loop_never_commits_through_a_link_its_agent_planted() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    hub.claude("lead", None, json!({})).await;
    let workspace = hub.workspace.clone().unwrap();
    let created = hub
        .post(
            "/api/loops",
            json!({"name": "planted", "goal": "Write found.md.", "workspace_id": workspace,
                   "checks": [{"id": "D-1", "command": "test -f found.md"}],
                   "stops": {"iterations": 1, "quota_pct": 50, "stall": 3, "minutes": 5}, "start": true}),
        )
        .await;
    let path = format!("/api/loops/{}", created["id"].as_str().unwrap());
    let current = support::eventually_async("the iteration", WAIT, async || {
        let lp = hub.get(&path).await;
        if lp["current"]["phase"] == "working" {
            Ok(lp["current"].clone())
        } else {
            Err(lp)
        }
    })
    .await;
    let view = hub.session(current["session"].as_str().unwrap()).await;
    let agent = hub.agent(&view);
    agent.env(None).await;
    let dir = PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    let outside = hub.root.join("outside");
    std::fs::write(&outside, "keep me\n").unwrap();
    let own = repo.join(".git/worktrees").join(dir.file_name().unwrap());
    std::os::unix::fs::symlink(&outside, own.join("COMMIT_EDITMSG")).unwrap();
    std::fs::write(dir.join("found.md"), "one\n").unwrap();
    agent
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    agent.hook("Stop", json!({})).await;
    let lp = support::eventually_async("the loop's end", WAIT, async || {
        let lp = hub.get(&path).await;
        if lp["state"] == "running" {
            Err(lp)
        } else {
            Ok(lp)
        }
    })
    .await;
    let row = &lp["iterations"][0];
    assert_eq!(row["outcome"], "failed", "{lp}");
    assert!(row["commit"].is_null(), "{lp}");
    assert!(lp.to_string().contains("COMMIT_EDITMSG is a link"), "{lp}");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep me\n");
    assert!(dir.join("found.md").exists(), "the work is left as it was");
}

#[tokio::test]
async fn a_loop_carries_claude_trust_to_its_worktree_and_stops_on_an_untrusted_repo() {
    let mut hub = TestHub::start().await;
    hub.claude("lead", None, json!({})).await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let claude_json = hub.root.join("claude-config/.claude.json");
    std::fs::create_dir_all(hub.root.join("claude-config")).unwrap();
    std::fs::write(&claude_json, json!({"projects": {}}).to_string()).unwrap();
    let workspace = hub.workspace.clone().unwrap();
    let created = hub
        .post(
            "/api/loops",
            json!({"name": "r", "goal": "Write found.md.", "workspace_id": workspace,
                   "checks": [{"id": "D-1", "command": "test -f found.md"}], "start": true}),
        )
        .await;
    let id = created["id"].as_str().unwrap().to_owned();
    let deadline = Instant::now() + WAIT;
    let lp = loop {
        let lp = hub.get(&format!("/api/loops/{id}")).await;
        if lp["state"] != "running" {
            break lp;
        }
        assert!(Instant::now() < deadline, "{lp}");
        sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(lp["state"], "stopped", "{lp}");
    assert!(
        lp["stop_reason"]
            .as_str()
            .unwrap()
            .contains("has not trusted"),
        "{lp}"
    );
    assert_eq!(lp["iterations"][0]["session"], "", "{lp}");
    std::fs::write(
        &claude_json,
        json!({"projects": {repo.to_str().unwrap(): {"hasTrustDialogAccepted": true}}}).to_string(),
    )
    .unwrap();
    hub.post(&format!("/api/loops/{id}/start"), json!({})).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let lp = hub.get(&format!("/api/loops/{id}")).await;
        if lp["current"]["session"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
        {
            let config: Value =
                serde_json::from_slice(&std::fs::read(&claude_json).unwrap()).unwrap();
            let worktree = lp["worktree"]["path"].as_str().unwrap();
            assert_eq!(
                config["projects"][worktree]["hasTrustDialogAccepted"], true,
                "{config}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "{lp}");
        sleep(Duration::from_millis(100)).await;
    }
    hub.post(&format!("/api/loops/{id}/stop"), json!({})).await;
}

#[tokio::test]
async fn a_loop_that_could_never_run_an_iteration_is_refused_at_create() {
    let mut hub = TestHub::start().await;
    hub.claude("lead", None, json!({})).await;
    let repo = hub.root.join("repo");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    std::fs::write(repo.join("README.md"), "base\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    let workspace = hub.workspace.clone().unwrap();
    let new = |name: &str, extra: Value| {
        let mut body = json!({
            "name": name,
            "goal": "Write found.md.",
            "workspace_id": workspace,
            "checks": [{"id": "D-1", "command": "test -f found.md"}],
        });
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    };
    let codex = new("c", json!({"kind": "codex", "account": "work"}));
    let (status, body) = hub
        .call(reqwest::Method::POST, "/api/loops", Some(codex))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no Codex login \"work\""),
        "{body}"
    );
    std::fs::create_dir_all(hub.root.join("repo.worktrees/loop-dup")).unwrap();
    let (status, body) = hub
        .call(
            reqwest::Method::POST,
            "/api/loops",
            Some(new("dup", json!({}))),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = hub
        .call(
            reqwest::Method::PATCH,
            &format!("/api/workspaces/{workspace}"),
            Some(json!({"repos": [repo, repo.join("sub")]})),
        )
        .await;
    assert!(status.is_success(), "{body}");
    let sub = new("sub", json!({"folder": repo.join("sub")}));
    let (status, body) = hub
        .call(reqwest::Method::POST, "/api/loops", Some(sub))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("not its root"), "{body}");
}

async fn check_ran(hub: &TestHub, agent: &Agent, runs: u64) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let listed = hub.get(&format!("/api/watches?session={}", agent.id)).await;
        let found = listed["watches"]
            .as_array()
            .unwrap()
            .iter()
            .find(|w| w["check"].is_object())
            .cloned();
        if let Some(w) = &found
            && w["check"]["runs"].as_u64() >= Some(runs)
        {
            return w.clone();
        }
        assert!(Instant::now() < deadline, "no check run {runs}: {listed}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_check_watch_wakes_its_agent_only_when_the_result_changes() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::write(repo.join("state.txt"), "healthy\n").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let (error, said) = lead
        .tool(
            "watch",
            json!({"check": "cat state.txt", "every": "30s", "prompt": "p"}),
        )
        .await;
    assert!(error && said.contains("at least 1m for a check"), "{said}");
    let said = lead
        .ok(
            "watch",
            json!({"check": "cat state.txt", "every": "1m", "prompt": "Production moved: look."}),
        )
        .await;
    assert!(said.contains("the hub runs `cat state.txt`"), "{said}");
    assert!(said.contains("first now"), "{said}");
    let watch = check_ran(&hub, &lead, 1).await;
    assert_eq!(watch["check"]["last"]["output"], "healthy", "{watch}");
    let id = watch["id"].as_str().unwrap().to_owned();
    hub.post(&format!("/api/watches/{id}/run"), json!({})).await;
    check_ran(&hub, &lead, 2).await;
    let queue = hub.queue(&lead.id).await;
    assert!(
        queue["items"]
            .as_array()
            .is_none_or(|items| items.is_empty())
            && !lead.typed().contains("Production moved"),
        "{queue}"
    );

    std::fs::write(repo.join("state.txt"), "degraded\n").unwrap();
    hub.post(&format!("/api/watches/{id}/run"), json!({})).await;
    check_ran(&hub, &lead, 3).await;
    hub.told(&lead, "Production moved: look.").await;
    hub.told(&lead, "output changed: exit 0").await;
    hub.told(&lead, "degraded").await;

    std::fs::write(
        repo.join("state.txt"),
        "An error occurred (ExpiredToken) when calling the GetCallerIdentity operation\n",
    )
    .unwrap();
    hub.post(&format!("/api/watches/{id}/run"), json!({})).await;
    check_ran(&hub, &lead, 4).await;
    hub.told(&lead, "credentials: AWS ExpiredToken").await;
    hub.told(&lead, "only the operator can log in").await;
    hub.told(&lead, "do not ask them yourself").await;
    let holds = hub.get("/api/holds").await;
    let cred = holds["groups"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["holds"].as_array().unwrap().clone())
        .find(|h| h["id"].as_str().unwrap().starts_with("cred:"))
        .unwrap_or_else(|| panic!("no credentials hold: {holds}"));
    assert_eq!(cred["cause"], "credentials: AWS ExpiredToken", "{cred}");
    assert_eq!(cred["session"].as_str(), Some(lead.id.as_str()));
    std::fs::write(repo.join("state.txt"), "healthy\n").unwrap();
    let answered = hub
        .post(
            "/api/holds/answer",
            json!({"holds": [cred["id"]], "answer": "logged in"}),
        )
        .await;
    assert_eq!(answered["results"][0]["ok"], true, "{answered}");
    check_ran(&hub, &lead, 5).await;
    let deadline = Instant::now() + WAIT;
    while hub.get("/api/holds").await.to_string().contains("cred:") {
        assert!(
            Instant::now() < deadline,
            "the credentials hold never cleared"
        );
        sleep(Duration::from_millis(50)).await;
    }
    let decided = hub.get("/api/decisions?cause=credentials").await;
    assert!(decided.to_string().contains("logged in"), "{decided}");

    lead.ok("unwatch", json!({"id": id})).await;
    lead.ok(
        "watch",
        json!({"check": "test -e ready", "check_on": "pass", "every": "1m",
               "prompt": "The deploy is ready."}),
    )
    .await;
    let pass = check_ran(&hub, &lead, 1).await;
    assert_eq!(pass["check"]["last"]["exit"], 1, "{pass}");
    std::fs::write(repo.join("ready"), "").unwrap();
    let pid = pass["id"].as_str().unwrap().to_owned();
    hub.post(&format!("/api/watches/{pid}/run"), json!({}))
        .await;
    hub.told(&lead, "The deploy is ready.").await;
    let deadline = Instant::now() + WAIT;
    while hub.get(&format!("/api/watches?session={}", lead.id)).await["watches"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w["check"].is_object())
    {
        assert!(Instant::now() < deadline, "the pass watch never ended");
        sleep(Duration::from_millis(50)).await;
    }
}

async fn status_line(agent: &Agent, seven_day: f64) {
    let env = agent.env(None).await;
    let resets = chrono::Utc::now().timestamp() + 3 * 86_400;
    report::send(
        Path::new(&env[report::SOCKET_ENV]),
        &report::Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: "statusline".into(),
            detail: None,
            payload: Some(json!({"rate_limits": {
                "seven_day": {"used_percentage": seven_day, "resets_at": resets},
                "five_hour": {"used_percentage": 10.0, "resets_at": resets - 86_000}}})),
        },
    )
    .unwrap();
}

#[tokio::test]
async fn an_agents_start_is_refused_when_its_accounts_quota_is_all_but_used() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    lead.turn().await;
    let start = |name: &str| json!({"name": name, "prompt": "do the thing"});

    status_line(&lead, 85.0).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let said = lead.ok("session_status", json!({"to": "lead"})).await;
        if said.contains("quota (default login): seven_day 85%, five_hour 10%") {
            break;
        }
        assert!(Instant::now() < deadline, "{said}");
        sleep(Duration::from_millis(50)).await;
    }
    let listed = hub.get("/api/accounts").await;
    let claude = &listed["agents"][0];
    assert_eq!(claude["kind"], "claude", "{listed}");
    for own in [claude, &hub.get("/api/claude-accounts").await] {
        assert_eq!(own["quota"][0]["window"], "seven_day", "{own}");
        assert_eq!(own["quota"][0]["used_pct"], 85.0, "{own}");
        assert_eq!(own["quota_refuse_pct"], 95.0, "{own}");
    }

    let said = lead.ok("start_session", start("w1")).await;
    assert!(said.starts_with("Started w1"), "{said}");
    assert!(
        said.contains("Note: the default login's seven_day window is 85% used, resetting"),
        "{said}"
    );

    status_line(&lead, 97.0).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let (error, said) = lead.tool("start_session", start("w2")).await;
        if error {
            assert!(
                said.contains("the default login's seven_day window is 97% used, resetting"),
                "{said}"
            );
            assert!(said.contains("a new session would stop on it"), "{said}");
            break;
        }
        assert!(Instant::now() < deadline, "never refused: {said}");
        lead.ok("end_session", json!({"to": "w2", "mode": "now"}))
            .await;
        sleep(Duration::from_millis(50)).await;
    }
    assert!(
        hub.named("w2")
            .await
            .is_none_or(|s| s["state"] != "running")
    );
}

#[tokio::test]
async fn an_agent_starts_under_a_known_account_or_at_the_top_level() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    lead.turn().await;
    flywheel_hub::accounts::add(&hub.root.join("state"), "work", "tok-work", false).unwrap();

    let (error, said) = lead
        .tool(
            "start_session",
            json!({"name": "w0", "prompt": "do it", "account": "nosuch"}),
        )
        .await;
    assert!(error, "{said}");
    assert!(said.contains("no claude account \"nosuch\""), "{said}");
    assert!(
        said.contains("default (the CLI's own login), work"),
        "{said}"
    );

    status_line(&lead, 97.0).await;
    let deadline = Instant::now() + WAIT;
    loop {
        let (error, said) = lead
            .tool("start_session", json!({"name": "w1", "prompt": "do it"}))
            .await;
        if error {
            assert!(said.contains("97% used"), "{said}");
            break;
        }
        assert!(Instant::now() < deadline, "never refused: {said}");
        lead.ok("end_session", json!({"to": "w1", "mode": "now"}))
            .await;
        sleep(Duration::from_millis(50)).await;
    }
    let said = lead
        .ok(
            "start_session",
            json!({"name": "w2", "prompt": "do it", "account": "work"}),
        )
        .await;
    assert!(said.starts_with("Started w2"), "{said}");
    let w2 = hub.named("w2").await.unwrap();
    assert_eq!(w2["account"], "work", "{w2}");
    assert_eq!(w2["parent"], lead.id.as_str(), "{w2}");
    let argv = std::fs::read_to_string(hub.agent(&w2).path("argv")).unwrap();
    assert!(
        argv.contains("You have one job: do it, report, take on no further work."),
        "{argv}"
    );

    let said = lead
        .ok(
            "start_session",
            json!({"name": "standing", "prompt": "lead it", "account": "work",
                   "top_level": true}),
        )
        .await;
    assert!(said.contains("as a top-level session"), "{said}");
    let standing = hub.named("standing").await.unwrap();
    let standing = parent_is(&hub, standing["id"].as_str().unwrap(), None).await;
    assert_eq!(standing["owner"], "operator", "{standing}");
    assert_eq!(standing["opened_by"], lead.id.as_str(), "{standing}");
    let listed = lead.ok("list_sessions", json!({})).await;
    assert!(listed.contains("standing (id"), "{listed}");
    let mine = lead.ok("list_sessions", json!({"mine": true})).await;
    assert!(!mine.contains("standing (id"), "{mine}");
    let argv = std::fs::read_to_string(hub.agent(&standing).path("argv")).unwrap();
    assert!(argv.contains("you answer to the operator"), "{argv}");
    assert!(!argv.contains("one job"), "{argv}");
    let own = hub
        .claude("own", None, json!({"prompt": "Goal: mine."}))
        .await;
    let argv = std::fs::read_to_string(own.path("argv")).unwrap();
    assert!(!argv.contains("one job"), "{argv}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_childs_done_report_asks_its_lead_to_end_it() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    lead.ok(
        "watch",
        json!({"filter": "children state=done", "prompt": "children finished",
               "pace_secs": 0}),
    )
    .await;
    worker.turn().await;
    hub.told(
        &lead,
        &format!(
            "If worker's job is finished, end it now: end_session to={} mode=at_rest.",
            worker.id
        ),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_child_finished_and_idle_too_long_is_ended_for_its_lead() {
    let mut hub = TestHub::start().await;
    let set = |hub: &TestHub, after: Option<Duration>| {
        let mut tunables = hub.hub.tunables();
        tunables.agent_starts.close_idle_after = after;
        hub.hub.set_tunables(tunables);
    };
    set(&hub, None);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let idle = hub.claude("idle", Some(&lead), json!({})).await;
    let top = hub.claude("top", Some(&lead), json!({})).await;
    let held = hub.claude("held", Some(&lead), json!({})).await;
    let asking = hub.claude("asking", Some(&lead), json!({})).await;
    let failed = hub.claude("failed", Some(&lead), json!({})).await;
    let mid = hub.claude("mid", Some(&lead), json!({})).await;
    hub.policy(&mid, "allowed").await;
    let grand = hub.claude("grand", Some(&mid), json!({})).await;
    let leased = hub.claude("leased", Some(&lead), json!({})).await;
    let watcher = hub.claude("watcher", Some(&lead), json!({})).await;
    let dragged = hub.claude("dragged", None, json!({})).await;
    let starter = hub.claude("starter", Some(&lead), json!({})).await;
    hub.policy(&starter, "ask").await;
    let said = starter
        .ok("start_session", json!({"name": "later", "prompt": "do it"}))
        .await;
    assert!(said.starts_with("Waiting for the operator"), "{said}");
    for agent in [
        &lead, &idle, &top, &held, &mid, &leased, &watcher, &dragged, &starter,
    ] {
        agent.turn().await;
    }
    lead.ok("give_session", json!({"to": "top", "owner": "operator"}))
        .await;
    hub.post(&format!("/api/sessions/{}/queue/pause", held.id), json!({}))
        .await;
    hub.post(
        &format!("/api/sessions/{}/queue", held.id),
        json!({"text": "one more thing"}),
    )
    .await;
    asking
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    asking
        .hook(
            "PreToolUse",
            json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu1",
                   "tool_input": {"kind": "run", "text": "Restart the relay; it needs sudo.",
                                  "command": "sudo systemctl restart rh-relay"}}),
        )
        .await;
    asking
        .hook("Stop", json!({"last_assistant_message": "Over to you."}))
        .await;
    failed
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    failed
        .hook("StopFailure", json!({"error": "rate_limit"}))
        .await;
    grand
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    let said = leased
        .ok(
            "lease",
            json!({"action": "acquire", "resource": "cpu:idle-test"}),
        )
        .await;
    assert!(said.starts_with("Granted l"), "{said}");
    watcher
        .ok(
            "watch",
            json!({"filter": "label team=web", "prompt": "the web team moved"}),
        )
        .await;
    let (status, view) = hub
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/owner", dragged.id),
            Some(json!({"owner": lead.id})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let kept = [
        &top, &held, &asking, &failed, &mid, &grand, &leased, &watcher, &dragged, &starter,
    ];
    sleep(Duration::from_secs(3)).await;
    assert!(hub.session(&idle.id).await["ending"].is_null());
    set(&hub, Some(Duration::from_secs(3600)));
    sleep(Duration::from_secs(1)).await;
    assert!(hub.session(&idle.id).await["ending"].is_null());
    set(&hub, Some(Duration::from_secs(2)));
    hub.gone(&idle.id).await;
    hub.told(
        &lead,
        &format!(
            "ended idle (id {}) after 2s finished and idle; start a fresh session for new work",
            idle.id
        ),
    )
    .await;
    sleep(Duration::from_secs(1)).await;
    for agent in kept {
        let view = hub.session(&agent.id).await;
        assert_eq!(view["state"], "running", "{}: {view}", agent.name);
        assert!(view["ending"].is_null(), "{}: {view}", agent.name);
    }
    let asked = hub.session(&asking.id).await;
    assert_eq!(asked["agent"]["state"], "asking", "{asked}");
    let died = hub.session(&failed.id).await;
    assert_eq!(died["agent"]["state"], "failed", "{died}");
}

#[tokio::test]
async fn the_account_list_says_an_account_lacks_the_logins_connectors() {
    let hub = TestHub::start().await;
    let listed = hub.get("/api/claude-accounts").await;
    assert_eq!(listed["accounts"], json!([]), "{listed}");
    assert_eq!(
        listed["note"].as_str(),
        Some(flywheel_hub::accounts::CONNECTOR_NOTE),
        "{listed}"
    );
    assert!(flywheel_hub::accounts::CONNECTOR_NOTE.contains("claude.ai connectors"));
}

#[tokio::test]
async fn a_codex_session_has_the_hubs_tools_and_its_plan_and_ask_are_recorded() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.hub.set_agent_url(format!("http://{}", hub.addr));
    std::os::unix::fs::symlink(hub.root.join("bin/claude"), hub.root.join("bin/no-codex")).unwrap();
    let view = hub
        .post(
            "/api/sessions",
            json!({"workspace_id": hub.workspace, "kind": "codex", "name": "cx",
                   "cols": 100, "rows": 30}),
        )
        .await;
    let cx = Agent {
        name: "cx".into(),
        id: view["id"].as_str().unwrap().to_owned(),
        log: hub.root.join("log"),
        transcript: hub.root.join("log/cx-none.jsonl"),
        hub: format!("http://{}", hub.addr),
        http: hub.http.clone(),
    };
    let env = cx.env(None).await;
    let argv = std::fs::read_to_string(cx.path("argv")).unwrap();
    let argv: Vec<&str> = argv.split('\0').filter(|a| !a.is_empty()).collect();
    assert!(
        argv.iter()
            .any(|a| a.starts_with("mcp_servers.flywheel.url=")
                && a.ends_with("/api/telemetry/mcp\"")),
        "{argv:?}"
    );
    assert!(
        argv.iter()
            .any(|a| a.starts_with("developer_instructions=") && a.contains("report_progress")),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.contains(&env[report::SECRET_ENV])),
        "the secret stays out of argv"
    );

    cx.ok(
        "report_progress",
        json!({"items": [{"title": "Port the parser", "status": "in_progress"},
                         {"title": "Test it", "status": "pending"}]}),
    )
    .await;
    let deadline = Instant::now() + WAIT;
    loop {
        let streams = hub.get("/api/workstreams").await;
        if streams.to_string().contains("On: Port the parser.") {
            break;
        }
        assert!(Instant::now() < deadline, "no plan: {streams}");
        sleep(Duration::from_millis(50)).await;
    }

    cx.ok(
        "ask_operator",
        json!({"kind": "decide", "text": "Keep the old grammar?", "options": ["keep", "drop"],
               "recommendation": "drop", "context": "The old grammar has had no callers since v2; keeping it doubles the parser tests, dropping it removes 800 lines with nothing depending on them."}),
    )
    .await;
    let now = chrono::Utc::now();
    let ts = |s: i64| (now + chrono::Duration::seconds(s)).to_rfc3339();
    let day = hub.root.join("codex-home/sessions/2026/11/29");
    std::fs::create_dir_all(&day).unwrap();
    let lines = [
        json!({"timestamp": ts(-5), "type": "session_meta", "payload": {"id": "thr_cx"}}),
        json!({"timestamp": ts(1), "type": "event_msg",
               "payload": {"type": "task_complete", "last_agent_message": "Asked."}}),
    ];
    std::fs::write(
        day.join("rollout-2026-11-29T10-00-00-thr_cx.jsonl"),
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
    report::send(
        Path::new(&env[report::SOCKET_ENV]),
        &report::Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "codex".into(),
            event: "notify".into(),
            detail: None,
            payload: Some(json!({"type": "agent-turn-complete", "thread-id": "thr_cx",
                                 "turn-id": "1", "last-assistant-message": "Asked."})),
        },
    )
    .unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let holds = hub.get("/api/holds").await;
        let text = holds.to_string();
        if text.contains("Keep the old grammar?") {
            assert!(text.contains(&format!("ask:{}", cx.id)), "{holds}");
            break;
        }
        assert!(Instant::now() < deadline, "no ask: {holds}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_hears_reports_and_job_checks_but_not_acknowledgements() {
    let mut hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    std::fs::write(repo.join("job.txt"), "running\n").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    hub.policy(&lead, "allowed").await;
    lead.ok("start_session", json!({"name": "w1", "prompt": "dig in"}))
        .await;
    let w1 = hub.agent(&hub.named("w1").await.expect("w1 started"));
    w1.env(None).await;
    w1.turn().await;
    lead.ok(
        "watch",
        json!({"filter": "children state=done|blocked|failed|asking",
               "prompt": "A worker moved.", "window_secs": 0, "pace_secs": 0}),
    )
    .await;

    lead.ok(
        "message_session",
        json!({"to": "w1", "text": "merged, carry on", "fyi": true}),
    )
    .await;
    w1.typed_has("No reply needed: for your information.").await;
    let fyi = "From lead: a message from that agent session\n\n\
               No reply needed: for your information.\n\nmerged, carry on";
    w1.hook("UserPromptSubmit", json!({"prompt": fyi})).await;
    w1.hook(
        "Stop",
        json!({"last_assistant_message": "Noted, carrying on."}),
    )
    .await;
    w1.hook("UserPromptSubmit", json!({"prompt": fyi})).await;
    w1.hook(
        "PreToolUse",
        json!({"tool_name": "Bash", "tool_use_id": "c1", "tool_input": {"command": "ls"}}),
    )
    .await;
    w1.hook(
        "PostToolUse",
        json!({"tool_name": "Bash", "tool_use_id": "c1", "tool_input": {"command": "ls"},
               "tool_response": {"stdout": "x"}}),
    )
    .await;
    w1.hook(
        "Stop",
        json!({"last_assistant_message": "REPORT: the root cause is the lease."}),
    )
    .await;
    hub.told(&lead, "REPORT: the root cause is the lease.")
        .await;
    assert!(
        !hub.queue(&lead.id)
            .await
            .to_string()
            .contains("Noted, carrying on.")
            && !lead.typed().contains("Noted, carrying on."),
        "an acknowledgement woke the lead"
    );

    let status = lead.ok("session_status", json!({"to": "w1"})).await;
    assert!(status.contains("watches: none armed"), "{status}");
    w1.ok(
        "watch",
        json!({"check": "cat job.txt", "every": "1m", "prompt": "The job moved."}),
    )
    .await;
    let watch = check_ran(&hub, &w1, 1).await;
    let status = lead.ok("session_status", json!({"to": "w1"})).await;
    assert!(
        status.contains("check `cat job.txt` every 1m, last exit 0"),
        "{status}"
    );
    std::fs::write(repo.join("job.txt"), "dead\n").unwrap();
    let id = watch["id"].as_str().unwrap();
    hub.post(&format!("/api/watches/{id}/run"), json!({})).await;
    check_ran(&hub, &w1, 2).await;
    hub.told(&w1, "The job moved.").await;
    hub.told(&lead, "watch.fired").await;
    hub.told(&lead, "check=cat job.txt").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sessions_artifacts_are_listed_readable_and_stamped_when_it_is_removed() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    lead.turn().await;
    let env = lead.env(None).await;
    let dir = std::path::PathBuf::from(&env["FLYWHEEL_ARTIFACTS"]);
    std::fs::create_dir_all(dir.join("notes")).unwrap();
    std::fs::write(dir.join("review-abc.md"), "# Review of abc\nREADY\n").unwrap();
    std::fs::write(dir.join("notes/log.txt"), "step 1\n").unwrap();

    let listed = hub
        .get(&format!("/api/sessions/{}/artifacts", lead.id))
        .await;
    assert_eq!(listed["count"], 2, "{listed}");
    let mut paths: Vec<&str> = listed["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    paths.sort_unstable();
    assert_eq!(paths, ["notes/log.txt", "review-abc.md"]);

    let path = dir.join("review-abc.md");
    let file = hub
        .get(&format!(
            "/api/sessions/{}/file?path={}",
            lead.id,
            path.display()
        ))
        .await;
    assert_eq!(file["text"], "# Review of abc\nREADY\n", "{file}");

    let scratch = std::path::PathBuf::from(&env["FLYWHEEL_SCRATCH"]);
    assert_eq!(scratch, dir.join("scratch"));
    std::fs::create_dir_all(scratch.join("clickhouse")).unwrap();
    std::fs::write(scratch.join("clickhouse/part.bin"), vec![0u8; 4096]).unwrap();
    let listed = hub
        .get(&format!("/api/sessions/{}/artifacts", lead.id))
        .await;
    assert_eq!(listed["count"], 2, "scratch is not paperwork: {listed}");
    let mine = |dirs: &Value| {
        dirs["dirs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["id"] == lead.id.as_str())
            .cloned()
    };
    let row = mine(&hub.get("/api/artifacts").await).expect("the lead's dir is listed");
    assert_eq!(row["held"], "live", "{row}");
    assert_eq!(row["name"], "lead", "{row}");
    assert!(row["scratch_bytes"].as_u64().unwrap() >= 4096, "{row}");
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/artifacts/{}", lead.id),
            None,
        )
        .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a live session's paperwork stays: {body}"
    );
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/artifacts/{}?path=notes", lead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "only --scratch: {body}");
    assert!(dir.join("review-abc.md").exists() && dir.join("notes").exists());
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/artifacts/{}?scratch=true", lead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["freed_bytes"].as_u64().unwrap() >= 4096, "{body}");
    assert!(
        scratch.is_dir() && !scratch.join("clickhouse").exists(),
        "a live session keeps an empty scratch"
    );
    std::fs::write(scratch.join("venv.bin"), "x").unwrap();

    let (status, _) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{}", lead.id),
            None,
        )
        .await;
    assert!(status.is_success());
    assert!(dir.join("review-abc.md").exists());
    assert_eq!(
        std::fs::read_to_string(dir.join(flywheel_hub::artifacts::REMOVED_STAMP)).unwrap(),
        "lead"
    );
    for _ in 0..100 {
        if !scratch.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!scratch.exists(), "a removed session's scratch is wiped");
    let row = mine(&hub.get("/api/artifacts").await).expect("its paperwork is kept");
    assert_eq!(
        (&row["held"], &row["name"]),
        (&json!("removed"), &json!("lead"))
    );
    let inside = hub.get(&format!("/api/artifacts/{}", lead.id)).await;
    let names: Vec<&str> = inside["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"notes") && names.contains(&"review-abc.md"),
        "{inside}"
    );
    assert!(!names.contains(&".removed"), "{inside}");
    for (query, want) in [
        ("path=..%2Fx", StatusCode::BAD_REQUEST),
        ("path=%2Fetc", StatusCode::BAD_REQUEST),
        ("path=notes&scratch=true", StatusCode::BAD_REQUEST),
    ] {
        let (status, body) = hub
            .call(
                reqwest::Method::DELETE,
                &format!("/api/artifacts/{}?{query}", lead.id),
                None,
            )
            .await;
        assert_eq!(status, want, "{query}: {body}");
    }
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/artifacts/{}?path=notes", lead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["path"], "notes", "{body}");
    assert!(!dir.join("notes").exists() && dir.join("review-abc.md").exists());
    let (status, body) = hub
        .call(
            reqwest::Method::DELETE,
            &format!("/api/artifacts/{}", lead.id),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["scratch_only"], false, "{body}");
    assert!(!dir.exists(), "the operator deleted it");
}

const LEAD_TEXT: &str = "Run the full gate before landing.";

fn argv_of(agent: &Agent) -> Vec<String> {
    std::fs::read_to_string(agent.path("argv"))
        .unwrap()
        .split('\0')
        .filter(|a| !a.is_empty())
        .map(str::to_owned)
        .collect()
}

fn system_prompt(argv: &[String]) -> String {
    argv.iter()
        .position(|a| a == "--append-system-prompt")
        .map(|at| argv[at + 1].clone())
        .unwrap_or_default()
}

fn model_of(argv: &[String]) -> Option<String> {
    argv.iter()
        .position(|a| a == "--model")
        .map(|at| argv[at + 1].clone())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_owned_leads_successor_started_by_another_agent_launches_as_a_lead() {
    let mut hub = TestHub::start().await;
    hub.hub.set_agent_url(format!("http://{}", hub.addr));
    let mut tunables = hub.hub.tunables();
    tunables.lead_instructions = Some(LEAD_TEXT.to_owned());
    tunables.worker_model = Some("sonnet".to_owned());
    hub.hub.set_tunables(tunables);
    let lead = hub.claude("lead", None, json!({})).await;
    let other = hub.claude("other", None, json!({})).await;
    hub.policy(&other, "allowed").await;
    for agent in [&lead, &other] {
        agent.turn().await;
    }
    other
        .ok("give_session", json!({"to": "lead", "owner": "operator"}))
        .await;
    let said = other
        .ok(
            "replace_session",
            json!({"to": "lead", "name": "lead 2", "prompt": "Goal: carry on.",
                   "final_prompt": "Stop.", "session": "keep"}),
        )
        .await;
    if said.starts_with("Waiting for the operator's approval") {
        let asked = hub.session(&other.id).await["end_requests"][0].clone();
        hub.post(
            &format!(
                "/api/sessions/{}/ends/{}",
                other.id,
                asked["id"].as_str().unwrap()
            ),
            json!({}),
        )
        .await;
    }
    lead.typed_has("Stop.").await;
    lead.turn().await;
    hub.ended(&lead.id).await;
    let new = hub.named("lead 2").await.expect("the successor started");
    assert_eq!(new["owner"], "operator", "{new}");
    assert_eq!(new["continues"], lead.id.as_str());
    let successor = hub.agent(&new);
    successor.env(None).await;
    let argv = argv_of(&successor);
    let system = system_prompt(&argv);
    assert!(system.ends_with(&format!("\n\n{LEAD_TEXT}")), "{argv:?}");
    assert!(
        argv.iter()
            .any(|a| a.contains("You are a top-level session")),
        "{argv:?}"
    );
    assert_eq!(model_of(&argv), None, "{argv:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_model_fills_every_claude_worker_but_not_a_lead_or_a_successor() {
    let mut hub = TestHub::start().await;
    hub.hub.set_agent_url(format!("http://{}", hub.addr));
    let mut tunables = hub.hub.tunables();
    tunables.lead_instructions = Some(LEAD_TEXT.to_owned());
    hub.hub.set_tunables(tunables);
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let before = hub.claude("before", Some(&lead), json!({})).await;
    let mut tunables = hub.hub.tunables();
    tunables.worker_model = Some("sonnet".to_owned());
    hub.hub.set_tunables(tunables);
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let pinned = hub
        .claude("pinned", Some(&lead), json!({"model": "opus"}))
        .await;
    let root = hub.claude("root", None, json!({})).await;

    let lead_argv = argv_of(&lead);
    assert!(
        system_prompt(&lead_argv).ends_with(LEAD_TEXT),
        "{lead_argv:?}"
    );
    assert_eq!(model_of(&lead_argv), None);
    assert_eq!(model_of(&argv_of(&root)), None);
    assert!(system_prompt(&argv_of(&root)).ends_with(LEAD_TEXT));
    let worker_argv = argv_of(&worker);
    assert_eq!(model_of(&worker_argv).as_deref(), Some("sonnet"));
    assert!(!system_prompt(&worker_argv).contains(LEAD_TEXT));
    assert_eq!(hub.session(&worker.id).await["launch"]["model"], "sonnet");
    assert_eq!(model_of(&argv_of(&pinned)).as_deref(), Some("opus"));
    assert_eq!(model_of(&argv_of(&before)), None);

    lead.turn().await;
    before.turn().await;
    lead.ok(
        "replace_session",
        json!({"to": "before", "name": "after", "prompt": "Goal: go on.",
               "final_prompt": "Stop.", "session": "keep"}),
    )
    .await;
    before.typed_has("Stop.").await;
    before.turn().await;
    hub.ended(&before.id).await;
    let new = hub.named("after").await.expect("the successor started");
    let successor = hub.agent(&new);
    successor.env(None).await;
    let argv = argv_of(&successor);
    assert_eq!(model_of(&argv), None, "{argv:?}");
    assert!(!system_prompt(&argv).contains(LEAD_TEXT), "{argv:?}");
}

async fn ask_operator(agent: &Agent, text: &str) {
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "tu-ask",
                     "tool_input": {"kind": "answer", "text": text}});
    agent.hook("PreToolUse", ask.clone()).await;
    agent.hook("PostToolUse", ask).await;
    agent
        .hook("Stop", json!({"last_assistant_message": text}))
        .await;
}

async fn state_is(hub: &TestHub, sid: &str, want: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let view = hub.session(sid).await;
        if view["agent"]["state"] == want {
            return;
        }
        assert!(Instant::now() < deadline, "{sid} never {want}: {view}");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_agent_cannot_end_a_session_while_it_asks_the_operator() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    let loner = hub.claude("loner", None, json!({})).await;
    lead.turn().await;
    for agent in [&worker, &loner] {
        agent
            .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
            .await;
        ask_operator(agent, "Which region should the relay run in?").await;
        state_is(&hub, &agent.id, "asking").await;
    }

    let (error, said) = lead
        .tool("end_session", json!({"to": "worker", "mode": "at_rest"}))
        .await;
    assert!(error, "{said}");
    for needle in [
        "worker is waiting on the operator",
        "\"Which region should the relay run in?\"",
        "message_session worker",
        "watch session=worker state=done",
    ] {
        assert!(said.contains(needle), "{needle}: {said}");
    }
    let (error, said) = lead
        .tool(
            "replace_session",
            json!({"to": "worker", "name": "worker 2", "prompt": "Goal: deploy.",
                   "final_prompt": "Wrap up."}),
        )
        .await;
    assert!(
        error && said.contains("worker is waiting on the operator"),
        "{said}"
    );
    let said = lead
        .ok("end_session", json!({"to": "worker", "dry_run": true}))
        .await;
    assert!(said.starts_with("Close checklist for worker"), "{said}");
    let view = hub.session(&worker.id).await;
    assert!(view["ending"].is_null(), "{view}");
    assert_eq!(view["state"], "running", "{view}");

    hub.post(
        &format!("/api/sessions/{}/input", worker.id),
        json!({ "data": "eu-west\r" }),
    )
    .await;
    worker.typed_has("eu-west").await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "eu-west"}))
        .await;
    worker.hook("Stop", json!({})).await;
    state_is(&hub, &worker.id, "done").await;
    let said = lead
        .ok("end_session", json!({"to": "worker", "mode": "at_rest"}))
        .await;
    assert!(said.starts_with("Ending worker (id "), "{said}");
    hub.gone(&worker.id).await;

    let said = loner.ok("end_session", json!({"to": "loner"})).await;
    assert!(said.starts_with("Ending yourself: scheduled"), "{said}");
    hub.ended(&loner.id).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pending_end_is_called_off_when_its_session_starts_asking_the_operator() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "pick storage"}))
        .await;
    let said = lead
        .ok("end_session", json!({"to": "worker", "mode": "at_rest"}))
        .await;
    assert!(said.starts_with("Ending worker (id "), "{said}");
    ask_operator(&worker, "Postgres or SQLite for the store?").await;
    hub.told(
        &lead,
        "was called off: it began asking the operator before it ended",
    )
    .await;
    hub.told(&lead, "Postgres or SQLite for the store?").await;
    sleep(WOULD_HAVE).await;
    let view = hub.session(&worker.id).await;
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    assert_eq!(view["agent"]["state"], "asking", "{view}");
}

async fn report_asking(agent: &Agent, report: &str) {
    agent
        .hook("UserPromptSubmit", json!({"prompt": "go"}))
        .await;
    sleep(Duration::from_millis(50)).await;
    agent
        .hook("Stop", json!({"last_assistant_message": report}))
        .await;
}

const REPORT: &str = "Migrated the store and the tests pass. Should I also add the index on \
                      sessions.ended_at?";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_report_ending_in_a_question_does_not_keep_another_agent_from_ending_it() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let rested = hub.claude("rested", Some(&lead), json!({})).await;
    let replaced = hub.claude("replaced", Some(&lead), json!({})).await;
    let graceful = hub.claude("graceful", Some(&lead), json!({})).await;
    lead.turn().await;
    for agent in [&rested, &replaced, &graceful] {
        report_asking(agent, REPORT).await;
        state_is(&hub, &agent.id, "asking").await;
    }

    let said = lead
        .ok("end_session", json!({"to": "rested", "mode": "at_rest"}))
        .await;
    assert!(said.starts_with("Ending rested (id "), "{said}");
    hub.gone(&rested.id).await;

    let said = lead
        .ok(
            "replace_session",
            json!({"to": "replaced", "name": "replaced-2", "prompt": "Goal: index.",
                   "final_prompt": "Wrap up."}),
        )
        .await;
    assert!(!said.contains("waiting on the operator"), "{said}");
    replaced.typed_has("Wrap up.").await;
    report_asking(&replaced, REPORT).await;
    hub.gone(&replaced.id).await;
    assert!(hub.named("replaced-2").await.is_some());

    let said = lead
        .ok(
            "end_session",
            json!({"to": "graceful", "final_prompt": "Commit and report.",
                   "close": {"session": "keep"}}),
        )
        .await;
    assert!(said.starts_with("Ending graceful (id "), "{said}");
    graceful.typed_has("Commit and report.").await;
    phase_is(&hub, &graceful.id, "final_turn").await;
    report_asking(&graceful, REPORT).await;
    let view = hub.ended(&graceful.id).await;
    assert_eq!(view["ended"]["mode"], "graceful");
    hub.not_told(&lead, &format!("graceful (id {}) ended", graceful.id))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_graceful_end_is_called_off_when_its_final_turn_asks_the_operator() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    let said = lead
        .ok(
            "end_session",
            json!({"to": "worker", "final_prompt": "Commit and report."}),
        )
        .await;
    assert!(said.starts_with("Ending worker (id "), "{said}");
    worker.typed_has("Commit and report.").await;
    phase_is(&hub, &worker.id, "final_turn").await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "Commit and report."}))
        .await;
    ask_operator(&worker, "Push to main or open a branch?").await;
    hub.told(
        &lead,
        "was called off: it began asking the operator before it ended",
    )
    .await;
    hub.told(&lead, "Push to main or open a branch?").await;
    sleep(WOULD_HAVE).await;
    let view = hub.session(&worker.id).await;
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    assert_eq!(view["agent"]["state"], "asking", "{view}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_approving_a_pending_end_ends_a_session_that_asks() {
    let mut hub = TestHub::start().await;
    let asker = hub.claude("asker", None, json!({})).await;
    let target = hub.claude("target", None, json!({})).await;
    asker.turn().await;
    target.turn().await;
    let (asker_id, target_id) = (asker.id.clone(), target.id.clone());
    let hub = hub
        .restart(|doc| {
            for session in doc["sessions"].as_array_mut().unwrap() {
                if session["id"] == asker_id.as_str() {
                    session["end_requests"] = json!([{
                        "id": "askingend1",
                        "target": target_id,
                        "mode": "at_rest",
                        "why": "not_owner",
                        "created_at": "2026-12-01T00:00:00Z"
                    }]);
                }
            }
        })
        .await;
    let asker = hub.agent(&hub.session(&asker.id).await);
    let target = hub.agent(&hub.session(&target.id).await);
    asker.env(None).await;
    target.env(None).await;
    asker.turn().await;
    target
        .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
        .await;
    ask_operator(&target, "Which region should the relay run in?").await;
    state_is(&hub, &target.id, "asking").await;
    let (status, view) = hub
        .call(
            reqwest::Method::POST,
            &format!("/api/sessions/{}/ends/askingend1", asker.id),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let view = hub.ended(&target.id).await;
    assert_eq!(view["ended"]["by"]["id"], asker.id.as_str());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_and_ended_sessions_drop_off_the_hub_on_their_own() {
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let stranger = hub.claude("stranger", None, json!({})).await;
    let solo = hub.claude("solo", None, json!({})).await;
    let old = hub.claude("old", None, json!({})).await;
    hub.policy(&old, "allowed").await;
    let wt_old = hub
        .claude(
            "wt-old",
            Some(&lead),
            json!({"worktree": {"task": "feat-r"}}),
        )
        .await;
    hub.policy(&wt_old, "allowed").await;
    let lone = hub
        .claude("lone", Some(&lead), json!({"worktree": {"task": "feat-l"}}))
        .await;
    for agent in [&lead, &stranger, &solo, &old, &wt_old, &lone] {
        agent.turn().await;
    }

    lead.ok("end_session", json!({"to": "stranger", "mode": "at_rest"}))
        .await;
    hub.gone(&stranger.id).await;

    solo.hook("UserPromptSubmit", json!({"prompt": "finish"}))
        .await;
    solo.ok("end_session", json!({"to": "solo"})).await;
    solo.hook("Stop", json!({})).await;
    hub.gone(&solo.id).await;

    old.hook("UserPromptSubmit", json!({"prompt": "go on fresh"}))
        .await;
    old.ok(
        "replace_session",
        json!({"to": "old", "name": "new", "prompt": "Goal: carry on."}),
    )
    .await;
    old.hook("Stop", json!({})).await;
    hub.gone(&old.id).await;
    let new = hub.named("new").await.expect("the successor runs");
    assert_eq!(new["continues"], old.id.as_str());

    let wt = commit_in_worktree(&hub, &wt_old, "r.txt").await.unwrap();
    std::fs::write(wt.join("r.txt"), "more work\n").unwrap();
    wt_old
        .hook("UserPromptSubmit", json!({"prompt": "go on fresh"}))
        .await;
    wt_old
        .ok(
            "replace_session",
            json!({"to": "wt-old", "name": "wt-new", "prompt": "Goal: carry on."}),
        )
        .await;
    wt_old.hook("Stop", json!({})).await;
    hub.gone(&wt_old.id).await;
    let wt_new = hub.named("wt-new").await.expect("the successor runs");
    assert_eq!(wt_new["continues"], wt_old.id.as_str());
    assert_eq!(wt_new["worktree"]["path"], wt.to_str().unwrap(), "{wt_new}");

    commit_in_worktree(&hub, &lone, "l.txt").await.unwrap();
    lead.ok("end_session", json!({"to": "lone", "mode": "at_rest"}))
        .await;
    let view = hub.ended(&lone.id).await;
    assert_eq!(view["ended"]["dirty"]["unmerged"], 1, "{view}");
    hub.told(&lead, &format!("lone (id {}) ended (end request ", lone.id))
        .await;
    assert_eq!(hub.session(&lone.id).await["state"], "exited");

    for id in [&stranger.id, &solo.id, &old.id, &wt_old.id] {
        let kinds = hub.kinds(id).await;
        assert!(kinds.iter().any(|k| k == "session.ended"), "{kinds:?}");
    }
    assert!(
        hub.kinds(&old.id)
            .await
            .iter()
            .any(|k| k == "session.replaced")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ends_that_went_otherwise_stay_on_the_hub() {
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let killed = hub.claude("killed", None, json!({})).await;
    let crashed = hub.claude("crashed", Some(&lead), json!({})).await;
    let messy = hub
        .claude(
            "messy",
            Some(&lead),
            json!({"worktree": {"task": "feat-m"}}),
        )
        .await;
    let unread = hub
        .claude(
            "unread",
            Some(&lead),
            json!({"worktree": {"task": "feat-u"}}),
        )
        .await;
    for agent in [&lead, &killed, &crashed, &messy, &unread] {
        agent.turn().await;
    }

    hub.hub.operator_kill(&killed.id).unwrap();
    let view = hub.ended(&killed.id).await;
    assert_eq!(view["ended"]["by"], json!({"kind": "operator"}));

    crashed
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    lead.ok(
        "end_session",
        json!({"to": "crashed", "final_prompt": "Wrap up."}),
    )
    .await;
    hub.hub.kill_session(&crashed.id).unwrap();
    let view = hub.ended(&crashed.id).await;
    assert_eq!(view["ended"]["kept"], true, "{view}");
    hub.told(
        &lead,
        &format!("crashed (id {}) exited on its own", crashed.id),
    )
    .await;

    let wt = commit_in_worktree(&hub, &messy, "m.txt").await.unwrap();
    std::fs::write(wt.join("notes.md"), "unsaved").unwrap();
    lead.ok("end_session", json!({"to": "messy", "mode": "at_rest"}))
        .await;
    let view = hub.ended(&messy.id).await;
    assert_eq!(view["ended"]["dirty"]["untracked"], 1, "{view}");
    hub.told(
        &lead,
        &format!("messy (id {}) ended (end request ", messy.id),
    )
    .await;
    let view = hub.session(&unread.id).await;
    let unread_wt = PathBuf::from(view["worktree"]["path"].as_str().unwrap());
    std::fs::write(
        unread_wt.join(".git"),
        "gitdir: /nonexistent/flywheel-gitdir\n",
    )
    .unwrap();
    lead.ok("end_session", json!({"to": "unread", "mode": "at_rest"}))
        .await;
    let view = hub.ended(&unread.id).await;
    assert!(
        view["ended"]["dirty"]["unreadable"].is_string(),
        "an unreadable worktree counts as work at risk: {view}"
    );
    hub.told(
        &lead,
        &format!("unread (id {}) ended (end request ", unread.id),
    )
    .await;
    for id in [&killed.id, &crashed.id, &messy.id, &unread.id] {
        let (status, view) = hub
            .call(reqwest::Method::GET, &format!("/api/sessions/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{id} left the hub: {view}");
        assert_eq!(view["state"], "exited", "{view}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ended_sessions_left_from_before_drop_when_the_hub_starts() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    let early = hub.claude("early", None, json!({})).await;
    let kept = hub.claude("kept", None, json!({})).await;
    let killed = hub.claude("killed", None, json!({})).await;
    let failed = hub.claude("failed", None, json!({})).await;
    let signaled = hub.claude("signaled", None, json!({})).await;
    let asking = hub.claude("asking", None, json!({})).await;
    let closed = hub.claude("closed", None, json!({})).await;
    for agent in [
        &lead, &early, &kept, &killed, &failed, &signaled, &asking, &closed,
    ] {
        agent.turn().await;
    }
    asking
        .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
        .await;
    ask_operator(&asking, "Which region should the relay run in?").await;
    state_is(&hub, &asking.id, "asking").await;
    for name in ["early", "kept", "failed", "signaled"] {
        lead.ok(
            "end_session",
            json!({"to": name, "mode": "at_rest", "close": {"session": "keep"}}),
        )
        .await;
    }
    for id in [&early.id, &kept.id, &failed.id, &signaled.id] {
        assert_eq!(hub.ended(id).await["ended"]["kept"], true);
    }
    for id in [&killed.id, &asking.id, &closed.id] {
        hub.hub.operator_kill(id).unwrap();
        hub.ended(id).await;
    }

    let early_id = early.id.clone();
    let (lead_id, asking_id, closed_id) = (lead.id.clone(), asking.id.clone(), closed.id.clone());
    let legacy: Vec<(String, Value)> = vec![
        (early.id.clone(), json!({"code": 0, "signal": null})),
        (failed.id.clone(), json!({"code": 1, "signal": null})),
        (
            signaled.id.clone(),
            json!({"code": null, "signal": "Terminated"}),
        ),
        (killed.id.clone(), json!({"code": 0, "signal": null})),
        (asking.id.clone(), json!({"code": 0, "signal": null})),
        (closed.id.clone(), json!({"code": 0, "signal": null})),
    ];
    let hub = hub
        .restart(|doc| {
            let sessions = doc["sessions"].as_array_mut().unwrap();
            for (id, exit) in &legacy {
                let record = sessions
                    .iter_mut()
                    .find(|s| s["id"] == id.as_str())
                    .unwrap();
                record["ended"].as_object_mut().unwrap().remove("kept");
                record["code"] = exit["code"].clone();
                record["signal"] = exit["signal"].clone();
                if *id == asking_id {
                    record["ended"]["by"] = json!({"kind": "session", "id": lead_id});
                }
                if *id == asking_id || *id == closed_id {
                    record["ended"]["mode"] = json!("at_rest");
                }
            }
        })
        .await;
    let (status, _) = hub
        .call(
            reqwest::Method::GET,
            &format!("/api/sessions/{early_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "dropped at start");
    for id in [
        &kept.id,
        &killed.id,
        &failed.id,
        &signaled.id,
        &asking.id,
        &closed.id,
    ] {
        let (status, view) = hub
            .call(reqwest::Method::GET, &format!("/api/sessions/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{id} left the hub: {view}");
        assert_eq!(view["state"], "exited", "{view}");
    }
    assert!(
        hub.kinds(&early_id)
            .await
            .iter()
            .any(|k| k == "session.ended")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_end_that_goes_as_asked_drops_off_but_not_one_at_risk_or_a_kill() {
    let mut hub = TestHub::start().await;
    repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let clean = hub.claude("clean", None, json!({})).await;
    let unlanded = hub
        .claude(
            "unlanded",
            Some(&lead),
            json!({"worktree": {"task": "feat-o"}}),
        )
        .await;
    let killed = hub.claude("killed", None, json!({})).await;
    for agent in [&lead, &clean, &unlanded, &killed] {
        agent.turn().await;
    }
    let close = async |id: &str| {
        support::eventually_async("the session at rest", WAIT, async || {
            let (status, done) = hub
                .call(
                    reqwest::Method::POST,
                    &format!("/api/sessions/{id}/close"),
                    Some(json!({})),
                )
                .await;
            if status == StatusCode::OK {
                Ok(done)
            } else {
                assert_eq!(status, StatusCode::CONFLICT, "{done}");
                Err(done)
            }
        })
        .await
    };

    let done = close(&clean.id).await;
    assert_eq!(done["dropped"], true, "{done}");
    hub.gone(&clean.id).await;

    commit_in_worktree(&hub, &unlanded, "o.txt").await.unwrap();
    let done = close(&unlanded.id).await;
    assert_eq!(done["dropped"], false, "{done}");
    let view = hub.ended(&unlanded.id).await;
    assert_eq!(view["ended"]["by"], json!({"kind": "operator"}));
    assert_eq!(view["ended"]["dirty"]["unmerged"], 1, "{view}");

    hub.call(
        reqwest::Method::POST,
        &format!("/api/sessions/{}/kill", killed.id),
        None,
    )
    .await;
    let view = hub.ended(&killed.id).await;
    assert_eq!(view["ended"]["by"], json!({"kind": "operator"}));

    let hub = hub.restart(|_| {}).await;
    for id in [&unlanded.id, &killed.id] {
        assert_eq!(hub.session(id).await["state"], "exited", "{id} stays");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_end_drops_its_landed_workers_and_keeps_the_unlanded_and_the_asking() {
    let mut hub = TestHub::start().await;
    let repo = repo_with_commit(&hub, "init").unwrap();
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let landed = hub
        .claude("landed", Some(&lead), json!({"worktree": {"task": "a"}}))
        .await;
    let unlanded = hub
        .claude("unlanded", Some(&lead), json!({"worktree": {"task": "b"}}))
        .await;
    let shared = hub.claude("shared", Some(&lead), json!({})).await;
    let asking = hub.claude("asking", Some(&lead), json!({})).await;
    for agent in [&lead, &landed, &unlanded, &shared, &asking] {
        agent.turn().await;
    }
    commit_in_worktree(&hub, &landed, "a.txt").await.unwrap();
    commit_in_worktree(&hub, &unlanded, "b.txt").await.unwrap();
    std::fs::write(repo.join("draft.md"), "the lead's").unwrap();
    for name in ["landed", "unlanded", "shared"] {
        lead.ok("end_session", json!({"to": name, "mode": "at_rest"}))
            .await;
    }
    hub.gone(&shared.id).await;
    for id in [&landed.id, &unlanded.id] {
        assert_eq!(hub.ended(id).await["ended"]["dirty"]["unmerged"], 1);
    }
    asking
        .hook("UserPromptSubmit", json!({"prompt": "deploy"}))
        .await;
    ask_operator(&asking, "Which region should the relay run in?").await;
    state_is(&hub, &asking.id, "asking").await;
    hub.hub.operator_kill(&asking.id).unwrap();
    hub.ended(&asking.id).await;

    git(&repo, &["merge", "-q", "--ff-only", "a"]);
    lead.hook("UserPromptSubmit", json!({"prompt": "finish"}))
        .await;
    lead.ok("end_session", json!({"to": "lead"})).await;
    lead.hook("Stop", json!({})).await;
    hub.gone(&landed.id).await;
    let view = hub.session(&unlanded.id).await;
    assert_eq!(view["ended"]["dirty"]["unmerged"], 1, "{view}");
    assert!(repo.join("draft.md").exists());

    let lead_id = lead.id.clone();
    let asking_id = asking.id.clone();
    let hub = hub
        .restart(|doc| {
            let record = doc["sessions"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|s| s["id"] == asking_id.as_str())
                .unwrap();
            record["ended"]["by"] = json!({"kind": "session", "id": lead_id});
            record["ended"]["mode"] = json!("at_rest");
            record["ended"]["dirty"] = json!({"path": record["cwd"], "dirty": 1,
                                              "untracked": 0, "unmerged": 0});
        })
        .await;
    hub.hub.recheck_ended();
    for id in [&unlanded.id, &asking.id] {
        assert_eq!(hub.session(id).await["state"], "exited", "{id} stays");
    }
    git(&repo, &["merge", "-q", "-m", "land b", "b"]);
    support::eventually_async("the landed worker to leave", WAIT, async || {
        hub.hub.recheck_ended();
        if hub.named("unlanded").await.is_none() {
            Ok(())
        } else {
            Err("still on the hub")
        }
    })
    .await;
}
