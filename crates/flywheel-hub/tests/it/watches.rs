use crate::support;

use flywheel_hub::report::{self, Report};
use flywheel_hub::{Hub, HubOptions, ServerOptions, serve};
use reqwest::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};

const WAIT: Duration = Duration::from_secs(60);
const QUIET: Duration = Duration::from_secs(2);

fn fake_claude(bin: &Path, log: &Path) -> PathBuf {
    let path = bin.join("claude");
    support::write_script(
        &path,
        &format!(
            "#!/bin/sh\nn='{log}/claude-'\"$FLYWHEEL_HUB_SESSION\"\n\
             env > \"$n.env.tmp\" && mv \"$n.env.tmp\" \"$n.env\"\n\
             stty raw -echo\nprintf '\\033[?2004h'\n\
             case \"$*\" in *new-folder*) sed 's/$/\r/' '{trust}';; esac\n\
             exec cat >> \"$n.in\"\n",
            log = log.display(),
            trust = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("detect/fixtures/claude-354-trust.txt")
                .display()
        ),
    );
    path
}

struct TestHub {
    _dir: tempfile::TempDir,
    root: PathBuf,
    addr: SocketAddr,
    hub: Arc<Hub>,
    http: reqwest::Client,
    _stop: oneshot::Sender<()>,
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
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["repo/.git", "bin", "log"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        flywheel_hub::install_crypto_provider();
        let mut options = HubOptions::new(root.join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.agents.claude = fake_claude(&root.join("bin"), &root.join("log"))
            .to_string_lossy()
            .into_owned();
        options.agents.codex = root.join("bin/no-codex").to_string_lossy().into_owned();
        options.report_command = Some(vec!["/opt/flywheel/bin/fw".into(), "hub".into()]);
        options.claude_config_dir = Some(root.join("claude-config"));
        options.queue_typing_quiet = QUIET;
        let hub = support::open_hub(options);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(serve(
            listener,
            Arc::clone(&hub),
            ServerOptions::default(),
            async {
                let _ = stopped.await;
            },
        ));
        Self {
            _dir: dir,
            root,
            addr,
            hub,
            http: reqwest::Client::new(),
            _stop: stop,
        }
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
        let text = response.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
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

    async fn workspace(&self, name: &str) -> String {
        let ws = self
            .post(
                "/api/workspaces",
                json!({ "name": name, "folders": [self.root.join("repo")] }),
            )
            .await;
        ws["id"].as_str().unwrap().to_owned()
    }

    async fn session(&self, workspace: &str, kind: &str, name: &str) -> String {
        let session = self
            .post(
                "/api/sessions",
                json!({ "workspace_id": workspace, "kind": kind, "name": name, "cols": 100, "rows": 30 }),
            )
            .await;
        session["id"].as_str().unwrap().to_owned()
    }

    async fn claude(&self, workspace: &str, name: &str) -> Agent {
        let id = self.session(workspace, "claude", name).await;
        let agent = Agent {
            id,
            log: self.root.join("log"),
        };
        agent.env().await;
        agent
    }
}

struct Agent {
    id: String,
    log: PathBuf,
}

impl Agent {
    fn path(&self, ext: &str) -> PathBuf {
        self.log.join(format!("claude-{}.{ext}", self.id))
    }

    async fn env(&self) -> HashMap<String, String> {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Ok(text) = std::fs::read_to_string(self.path("env")) {
                let env: HashMap<String, String> = text
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                if env.contains_key(report::SECRET_ENV) {
                    return env;
                }
            }
            assert!(
                Instant::now() < deadline,
                "claude {} never started",
                self.id
            );
            sleep(Duration::from_millis(25)).await;
        }
    }

    async fn fire(&self, event: &str, detail: Option<&str>) {
        let env = self.env().await;
        report::send(
            Path::new(&env[report::SOCKET_ENV]),
            &Report {
                session: env[report::SESSION_ENV].clone(),
                secret: env[report::SECRET_ENV].clone(),
                source: "claude".into(),
                event: event.into(),
                detail: detail.map(str::to_owned),
                payload: None,
            },
        )
        .unwrap();
    }

    async fn fire_with(&self, event: &str, payload: Value) {
        let env = self.env().await;
        report::send(
            Path::new(&env[report::SOCKET_ENV]),
            &Report {
                session: env[report::SESSION_ENV].clone(),
                secret: env[report::SECRET_ENV].clone(),
                source: "claude".into(),
                event: event.into(),
                detail: None,
                payload: Some(payload),
            },
        )
        .unwrap();
    }

    fn typed(&self) -> Vec<u8> {
        std::fs::read(self.path("in")).unwrap_or_default()
    }
}

async fn queue_of(t: &TestHub, sid: &str) -> Value {
    t.get(&format!("/api/sessions/{sid}/queue")).await
}

async fn watch_items(t: &TestHub, sid: &str, lines: usize) -> Vec<Value> {
    let deadline = Instant::now() + WAIT;
    loop {
        let queue = queue_of(t, sid).await;
        let items: Vec<Value> = queue["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["watch"].is_string() && i["state"] == "pending")
            .cloned()
            .collect();
        if items
            .iter()
            .any(|i| i["text"].as_str().unwrap().matches("\n- ").count() >= lines)
        {
            return items;
        }
        assert!(
            Instant::now() < deadline,
            "never queued {lines} lines: {queue}"
        );
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_is_woken_once_for_children_finishing_together() {
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    lead.fire("UserPromptSubmit", None).await;
    support::status_is(&t, &lead.id, "working").await;
    let (status, _) = t
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/start-policy", lead.id),
            Some(json!({ "policy": "allowed" })),
        )
        .await;
    assert!(status.is_success());
    let mut children = Vec::new();
    for name in ["c1", "c2", "c3"] {
        let made = t
            .post(
                "/api/sessions",
                json!({ "workspace_id": ws, "kind": "claude", "name": name,
                        "opened_by": lead.id, "cols": 100, "rows": 30 }),
            )
            .await;
        assert_eq!(made["labels"]["fw.parent"], lead.id.as_str(), "{made}");
        let child = Agent {
            id: made["id"].as_str().unwrap().to_owned(),
            log: t.root.join("log"),
        };
        child.env().await;
        child.fire("SessionStart", None).await;
        children.push(child);
    }
    let shell = t.session(&ws, "shell", "sh").await;
    let (status, refused) = t
        .call(
            reqwest::Method::POST,
            "/api/watches",
            Some(json!({ "owner": shell, "filter": "state=done", "prompt": "x" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let watch = t
        .post(
            "/api/watches",
            json!({ "owner": "lead", "filter": "children state=done|asking",
                    "prompt": "Children finished: review them.", "window_secs": 1,
                    "pace_secs": 30 }),
        )
        .await;
    assert_eq!(watch["owner"], lead.id.as_str());
    assert_eq!(watch["filter"]["children"], lead.id.as_str());
    assert_eq!(watch["pace_secs"], 30);
    for child in &children[..2] {
        child.fire("UserPromptSubmit", None).await;
        child.fire("Stop", None).await;
    }
    sleep(Duration::from_secs(2)).await;
    let queue = queue_of(&t, &lead.id).await;
    assert!(
        queue["items"].as_array().unwrap().is_empty(),
        "finished turns wait for the pace: {queue}"
    );
    children[2].fire("UserPromptSubmit", None).await;
    children[2]
        .fire_with(
            "Stop",
            json!({ "last_assistant_message": "Built it. Should I merge c3 now?" }),
        )
        .await;
    let items = watch_items(&t, &lead.id, 3).await;
    assert_eq!(items.len(), 1, "coalesced into one prompt: {items:?}");
    assert!(
        items[0]["text"].as_str().unwrap().contains("-> asking"),
        "{items:?}"
    );
    let text = items[0]["text"].as_str().unwrap().to_owned();
    assert!(
        text.starts_with("Children finished: review them."),
        "{text}"
    );
    for name in ["c1", "c2", "c3"] {
        assert!(text.contains(&format!(" {name} (")), "{text}");
    }
    assert!(text.contains("-> done"), "{text}");
    children[0].fire("UserPromptSubmit", None).await;
    children[0]
        .fire_with(
            "Stop",
            json!({ "last_assistant_message": "REPORT: c1 is done." }),
        )
        .await;
    let deadline = Instant::now() + WAIT;
    let joined = loop {
        let items = watch_items(&t, &lead.id, 3).await;
        assert_eq!(items.len(), 1, "{items:?}");
        let text = items[0]["text"].as_str().unwrap().to_owned();
        if text.contains("folded") {
            break text;
        }
        assert!(Instant::now() < deadline, "never folded: {text}");
        sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(joined.matches(" c1 (").count(), 1, "{joined}");
    assert!(joined.contains("REPORT: c1 is done."), "{joined}");
    assert!(joined.contains("1 earlier finished turn"), "{joined}");
    assert!(joined.contains("-> asking"), "{joined}");
    assert!(
        !joined.contains(" lead ("),
        "the lead's own events never match: {joined}"
    );
    let listed = t.get(&format!("/api/watches?session={}", lead.id)).await;
    assert_eq!(listed["watches"][0]["fired"], 1, "{listed}");
    assert_eq!(listed["watches"][0]["events"], 4, "{listed}");
    assert_eq!(
        queue_of(&t, &lead.id).await["watches"][0]["id"],
        watch["id"]
    );
    lead.fire("Stop", None).await;
    let deadline = Instant::now() + WAIT;
    while !String::from_utf8_lossy(&lead.typed()).contains("review them.") {
        assert!(Instant::now() < deadline, "never delivered");
        sleep(Duration::from_millis(50)).await;
    }
    let typed = String::from_utf8_lossy(&lead.typed()).to_string();
    assert_eq!(typed.matches("review them.").count(), 1, "{typed}");
    let (status, _) = t
        .call(
            reqwest::Method::DELETE,
            &format!("/api/sessions/{}", lead.id),
            None,
        )
        .await;
    assert!(status.is_success());
    let after = t.get("/api/watches").await;
    assert_eq!(after["watches"].as_array().unwrap().len(), 0, "{after}");
}

#[tokio::test(flavor = "multi_thread")]
async fn five_hundred_children_finishing_at_once_are_one_prompt() {
    use flywheel_hub::telemetry::{Draft, What, claude, now_ms};
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    lead.fire("UserPromptSubmit", None).await;
    support::status_is(&t, &lead.id, "working").await;
    t.post(
        "/api/watches",
        json!({ "owner": lead.id, "filter": "children state=done|failed",
                "prompt": "Batch done.", "window_secs": 2, "pace_secs": 0 }),
    )
    .await;
    let telemetry = t.hub.telemetry();
    let ts = now_ms();
    for n in 0..500 {
        let child = format!("child-{n}");
        let mut drafts = vec![Draft::new(
            ts,
            What::LabelsChanged {
                set: [("fw.parent".to_owned(), Some(lead.id.clone()))].into(),
                before: Default::default(),
            },
        )];
        drafts.extend(claude::hook(
            "UserPromptSubmit",
            &json!({"prompt": "go"}),
            ts + 1,
        ));
        drafts.extend(claude::hook("Stop", &json!({}), ts + 2));
        telemetry.record(&child, drafts);
    }
    let items = watch_items(&t, &lead.id, flywheel_hub::watch::MAX_LINES).await;
    assert_eq!(items.len(), 1, "one prompt for the burst");
    let text = items[0]["text"].as_str().unwrap();
    assert!(text.contains("] 500 events"), "{text}");
    assert!(
        text.contains("- and 460 more: fw hub tail --after "),
        "{text}"
    );
    assert!(text.len() < 16 * 1024, "{} bytes", text.len());
}

async fn shown(t: &TestHub, sid: &str) -> Value {
    t.get("/api/sessions").await["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == sid)
        .map_or(Value::Null, |s| s["agent"]["state"].clone())
}

async fn shown_is(t: &TestHub, sid: &str, want: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let now = shown(t, sid).await;
        if now == want {
            return;
        }
        assert!(Instant::now() < deadline, "{sid} shows {now}, never {want}");
        sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_started_child_reports_by_its_closing_message_and_holds_its_lead() {
    use flywheel_hub::watch::{DEFAULT_CHILDREN_FILTER, DEFAULT_CHILDREN_PROMPT};
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    lead.fire_with("UserPromptSubmit", json!({ "prompt": "lead the work" }))
        .await;
    support::status_is(&t, &lead.id, "working").await;
    let (status, _) = t
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/start-policy", lead.id),
            Some(json!({ "policy": "allowed" })),
        )
        .await;
    assert!(status.is_success());
    let made = t
        .post(
            "/api/sessions",
            json!({ "workspace_id": ws, "kind": "claude", "name": "c1",
                    "opened_by": lead.id, "cols": 100, "rows": 30 }),
        )
        .await;
    let child = Agent {
        id: made["id"].as_str().unwrap().to_owned(),
        log: t.root.join("log"),
    };
    child.fire("SessionStart", None).await;
    child
        .fire_with("UserPromptSubmit", json!({ "prompt": "do it" }))
        .await;
    support::status_is(&t, &child.id, "working").await;

    let listed = t.get(&format!("/api/watches?session={}", lead.id)).await;
    let watches = listed["watches"].as_array().unwrap();
    assert_eq!(watches.len(), 1, "{listed}");
    assert_eq!(watches[0]["filter"]["children"], lead.id.as_str());
    assert_eq!(watches[0]["prompt"], DEFAULT_CHILDREN_PROMPT);
    let armed = watches[0]["id"].clone();
    t.post(
        "/api/watches",
        json!({ "owner": lead.id, "filter": DEFAULT_CHILDREN_FILTER, "prompt": "Mine.",
                "pace_secs": 0 }),
    )
    .await;
    let listed = t.get(&format!("/api/watches?session={}", lead.id)).await;
    let watches = listed["watches"].as_array().unwrap();
    assert_eq!(watches.len(), 1, "{listed}");
    assert_eq!(watches[0]["id"], armed);
    assert_eq!(watches[0]["prompt"], "Mine.");
    assert_eq!(watches[0]["pace_secs"], 0, "re-arming sets its pace");

    lead.fire_with(
        "Stop",
        json!({ "last_assistant_message": "Waiting on c1." }),
    )
    .await;
    shown_is(&t, &lead.id, "background").await;

    let report = "Outcome: shipped.\nbranch c1 at abc123\nNeeds: review.";
    child
        .fire_with("Stop", json!({ "last_assistant_message": report }))
        .await;
    let deadline = Instant::now() + WAIT;
    let want =
        "closing message:\r    Outcome: shipped.\r    branch c1 at abc123\r    Needs: review.";
    let alt =
        "closing message:\n    Outcome: shipped.\n    branch c1 at abc123\n    Needs: review.";
    loop {
        let typed = String::from_utf8_lossy(&lead.typed())
            .replace("\x1b[200~", "")
            .replace("\x1b[201~", "");
        if typed.contains(want) || typed.contains(alt) {
            assert!(typed.contains("Mine."), "{typed}");
            break;
        }
        assert!(Instant::now() < deadline, "never delivered: {typed:?}");
        sleep(Duration::from_millis(50)).await;
    }
    shown_is(&t, &lead.id, "done").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lead_is_told_once_of_a_child_waiting_at_the_folder_trust_dialog() {
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    lead.fire("UserPromptSubmit", None).await;
    support::status_is(&t, &lead.id, "working").await;
    t.call(
        reqwest::Method::PUT,
        &format!("/api/sessions/{}/start-policy", lead.id),
        Some(json!({ "policy": "allowed" })),
    )
    .await;
    let made = t
        .post(
            "/api/sessions",
            json!({ "workspace_id": ws, "kind": "claude", "name": "c1", "prompt": "new-folder",
                    "opened_by": lead.id, "cols": 120, "rows": 30 }),
        )
        .await;
    let child = Agent {
        id: made["id"].as_str().unwrap().to_owned(),
        log: t.root.join("log"),
    };
    support::status_is(&t, &child.id, "blocked").await;
    let items = watch_items(&t, &lead.id, 1).await;
    let text = items[0]["text"].as_str().unwrap();
    assert!(text.contains("-> blocked"), "{text}");
    assert!(text.contains("asks whether to trust this folder"), "{text}");
    assert_eq!(text.matches("-> blocked").count(), 1, "{text}");
    child.env().await;
    let typed = std::fs::read_to_string(t.root.join(format!("log/claude-{}.in", child.id)));
    assert_eq!(typed.unwrap_or_default(), "", "the hub accepts no trust");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_inbox_lists_a_trust_dialog_as_needs_you_does() {
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let made = t
        .post(
            "/api/sessions",
            json!({ "workspace_id": ws, "kind": "claude", "name": "c1", "prompt": "new-folder",
                    "cols": 120, "rows": 30 }),
        )
        .await;
    let id = made["id"].as_str().unwrap();
    support::status_is(&t, id, "blocked").await;
    let hub = format!("http://{}", t.addr);
    let token = t.hub.token().expose().to_owned();
    let said = tokio::task::spawn_blocking(move || {
        let args = ["inbox", "--url", &hub, "--token", &token].map(str::to_owned);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = flywheel_hub::cli::run(&args, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap() + &String::from_utf8(err).unwrap(),
        )
    })
    .await
    .unwrap();
    assert_eq!(said.0, 0, "{}", said.1);
    assert!(said.1.starts_with("1 needs you\n"), "{}", said.1);
    assert!(said.1.contains("trust this folder"), "{}", said.1);
}

async fn hook_context(agent: &Agent, event: &str, payload: Value) -> Option<String> {
    let env = agent.env().await;
    report::send(
        Path::new(&env[report::SOCKET_ENV]),
        &Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: event.into(),
            detail: None,
            payload: Some(payload),
        },
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_compacted_lead_gets_its_children_watches_and_ask_back() {
    let t = TestHub::start().await;
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    let (status, _) = t
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/start-policy", lead.id),
            Some(json!({ "policy": "allowed" })),
        )
        .await;
    assert!(status.is_success());
    let made = t
        .post(
            "/api/sessions",
            json!({ "workspace_id": ws, "kind": "claude", "name": "c1",
                    "opened_by": lead.id, "cols": 100, "rows": 30 }),
        )
        .await;
    let child = Agent {
        id: made["id"].as_str().unwrap().to_owned(),
        log: t.root.join("log"),
    };
    child.fire("SessionStart", None).await;
    lead.fire_with("UserPromptSubmit", json!({ "prompt": "lead" }))
        .await;
    lead.fire_with(
        "Stop",
        json!({ "last_assistant_message": "Ready. Should I deploy 665691e6?" }),
    )
    .await;
    support::status_is(&t, &lead.id, "done").await;

    for source in ["startup", "resume"] {
        assert_eq!(
            hook_context(&lead, "SessionStart", json!({ "source": source })).await,
            None
        );
    }
    let watch = t.get(&format!("/api/watches?session={}", lead.id)).await["watches"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, edited) = t
        .call(
            reqwest::Method::PATCH,
            &format!("/api/watches/{}", &watch[..6]),
            Some(json!({ "prompt": "Review each report, then merge." })),
        )
        .await;
    assert!(status.is_success(), "{edited}");
    assert_eq!(edited["prompt"], "Review each report, then merge.");
    let (status, _) = t
        .call(
            reqwest::Method::PATCH,
            &format!("/api/watches/{watch}"),
            Some(json!({ "prompt": "  " })),
        )
        .await;
    assert_eq!(status, reqwest::StatusCode::BAD_REQUEST);
    let brief = hook_context(&lead, "SessionStart", json!({ "source": "compact" }))
        .await
        .expect("a compacted session gets a brief");
    assert!(brief.contains("Restored by the flywheel hub"), "{brief}");
    assert!(
        brief.contains("select:mcp__flywheel__message_session"),
        "{brief}"
    );
    assert!(
        brief.contains("1 session answers to you (list_sessions mine: true)"),
        "{brief}"
    );
    assert!(!brief.contains(&child.id), "{brief}");
    assert!(brief.contains("Your watches (a stale prompt"), "{brief}");
    assert!(
        brief.contains("`: \"Review each report, then merge.\""),
        "{brief}"
    );
    assert!(!brief.contains(", pace "), "{brief}");
    assert!(brief.contains("Should I deploy 665691e6?"), "{brief}");
    let alone = hook_context(&child, "SessionStart", json!({ "source": "compact" }))
        .await
        .unwrap();
    assert!(!alone.contains("answers to you"), "{alone}");
}

async fn lead_with_children(t: &TestHub, names: &[&str]) -> (Agent, Vec<Agent>) {
    let ws = t.workspace("w").await;
    let lead = t.claude(&ws, "lead").await;
    lead.fire("SessionStart", None).await;
    lead.fire("UserPromptSubmit", None).await;
    support::status_is(t, &lead.id, "working").await;
    let (status, _) = t
        .call(
            reqwest::Method::PUT,
            &format!("/api/sessions/{}/start-policy", lead.id),
            Some(json!({ "policy": "allowed" })),
        )
        .await;
    assert!(status.is_success());
    let mut children = Vec::new();
    for name in names {
        let made = t
            .post(
                "/api/sessions",
                json!({ "workspace_id": ws, "kind": "claude", "name": name,
                        "opened_by": lead.id, "cols": 100, "rows": 30 }),
            )
            .await;
        let child = Agent {
            id: made["id"].as_str().unwrap_or_default().to_owned(),
            log: t.root.join("log"),
        };
        child.fire("SessionStart", None).await;
        child.fire("UserPromptSubmit", None).await;
        support::status_is(t, &child.id, "working").await;
        children.push(child);
    }
    (lead, children)
}

async fn finishes(t: &TestHub, child: &Agent, said: &str) {
    child
        .fire_with("Stop", json!({ "last_assistant_message": said }))
        .await;
    support::eventually_async("the log to hold the finished turn", WAIT, async || {
        let log = t.get("/api/log?limit=1000").await;
        let logged = log["events"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|e| e["session"] == child.id.as_str() && e["kind"] == "turn.finished");
        if logged { Ok(()) } else { Err(log.to_string()) }
    })
    .await;
}

async fn queued_text(t: &TestHub, sid: &str) -> String {
    queue_of(t, sid).await["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|i| i["watch"].is_string())
        .filter_map(|i| i["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

async fn queued_has(t: &TestHub, sid: &str, wanted: &[&str]) -> String {
    support::eventually_async(&format!("{sid} to be sent {wanted:?}"), WAIT, async || {
        let text = queued_text(t, sid).await;
        if wanted.iter().all(|w| text.contains(w)) {
            Ok(text)
        } else {
            Err(text)
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leads_own_children_watch_takes_over_what_the_automatic_one_had_not_delivered() {
    let t = TestHub::start().await;
    let (lead, children) = lead_with_children(&t, &["c1", "c2", "c3"]).await;
    finishes(&t, &children[0], "REPORT: one is in.").await;
    finishes(&t, &children[1], "REPORT: two is in.").await;
    let armed = t
        .post(
            "/api/watches",
            json!({ "owner": lead.id, "filter": "children state=done|failed",
                    "prompt": "Mine.", "window_secs": 1, "pace_secs": 0 }),
        )
        .await;
    queued_has(
        &t,
        &lead.id,
        &["Mine.", "REPORT: one is in.", "REPORT: two is in."],
    )
    .await;
    finishes(&t, &children[2], "REPORT: three is in.").await;
    let text = queued_has(&t, &lead.id, &["REPORT: three is in."]).await;
    for said in ["one is in", "two is in", "three is in"] {
        assert_eq!(text.matches(said).count(), 1, "{said}: {text}");
    }
    let listed = t.get(&format!("/api/watches?session={}", lead.id)).await;
    let watches = listed["watches"].as_array().unwrap();
    assert_eq!(watches.len(), 1, "{listed}");
    assert_eq!(watches[0]["id"], armed["id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_children_watch_armed_after_a_wake_up_does_not_repeat_it() {
    let t = TestHub::start().await;
    let (lead, children) = lead_with_children(&t, &["c1", "c2"]).await;
    finishes(&t, &children[0], "REPORT: one is in.").await;
    queued_has(&t, &lead.id, &["REPORT: one is in."]).await;
    t.post(
        "/api/watches",
        json!({ "owner": lead.id, "filter": "children state=done|failed",
                "prompt": "Mine.", "window_secs": 1, "pace_secs": 0 }),
    )
    .await;
    finishes(&t, &children[1], "REPORT: two is in.").await;
    let text = queued_has(&t, &lead.id, &["Mine.", "REPORT: two is in."]).await;
    assert_eq!(text.matches("one is in").count(), 1, "{text}");
    assert_eq!(text.matches("two is in").count(), 1, "{text}");
}
