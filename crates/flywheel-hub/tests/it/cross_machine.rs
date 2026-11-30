//! A lead on one hub works with a child on another (vision M9, spec
//! 00095), end to end: two real hubs on 127.0.0.1:0, each with its own
//! clone of one bare origin, registered as each other's machines, the
//! child's hub forwarding its telemetry to the lead's. The lead starts the
//! child there, the child messages the lead, the child's report wakes the
//! lead through its children watch, and the lead reads its status and ends
//! it.

use crate::support;

use flywheel_hub::agent::{SECRET_HEADER, SESSION_HEADER};
use flywheel_hub::report;
use flywheel_hub::{Hub, HubOptions, ServerOptions, serve};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};

const WAIT: Duration = Duration::from_secs(60);

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

struct Machine {
    _stop: oneshot::Sender<()>,
    addr: SocketAddr,
    hub: Arc<Hub>,
    root: PathBuf,
    workspace: String,
    http: reqwest::Client,
}

impl Machine {
    /// A hub in `root` with one workspace: a clone of `origin`.
    async fn start(root: &Path, origin: &Path, upstream: Option<&str>) -> Self {
        flywheel_hub::install_crypto_provider();
        for sub in ["bin", "log"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        git(
            root,
            &["clone", "--quiet", &origin.display().to_string(), "repo"],
        );
        let log = root.join("log");
        let claude = root.join("bin/claude");
        support::write_script(
            &claude,
            &format!(
                "#!/bin/sh\nn='{log}/claude-'\"$FLYWHEEL_HUB_SESSION\"\n\
                 env > \"$n.env.tmp\" && mv \"$n.env.tmp\" \"$n.env\"\n\
                 stty raw -echo\nprintf '\\033[?2004h'\nexec cat >> \"$n.in\"\n",
                log = log.display()
            ),
        );
        let mut options = HubOptions::new(root.join("state"));
        options.default_shell = vec!["/bin/sh".into()];
        options.agents.claude = claude.to_string_lossy().into_owned();
        options.agents.codex = root.join("bin/no-codex").to_string_lossy().into_owned();
        options.report_command = Some(vec!["/opt/flywheel/bin/fw".into(), "hub".into()]);
        options.codex_home = Some(root.join("codex-home"));
        options.claude_config_dir = Some(root.join("claude-config"));
        options.queue_typing_quiet = Duration::from_millis(500);
        let hub = support::open_hub(options);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let server_options = ServerOptions {
            telemetry_upstream: upstream.map(str::to_owned),
            ..ServerOptions::default()
        };
        tokio::spawn(serve(listener, Arc::clone(&hub), server_options, async {
            let _ = stopped.await;
        }));
        let mut machine = Self {
            _stop: stop,
            addr,
            hub,
            root: root.to_owned(),
            workspace: String::new(),
            http: reqwest::Client::new(),
        };
        let ws = machine
            .api(
                reqwest::Method::POST,
                "/api/workspaces",
                json!({"name": "w", "folders": [root.join("repo").canonicalize().unwrap()]}),
            )
            .await;
        machine.workspace = ws["id"].as_str().unwrap().to_owned();
        machine
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    async fn api(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let response = self
            .http
            .request(method, format!("{}{path}", self.url()))
            .bearer_auth(self.hub.token().expose())
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    /// Register `other` here as machine `name` (a peer credential minted
    /// there with its token).
    async fn add_machine(&self, name: &str, other: &Machine) {
        self.api(
            reqwest::Method::POST,
            "/api/machines",
            json!({"name": name, "url": other.url(), "token": other.hub.token().expose()}),
        )
        .await;
    }

    async fn agent(&self, name: &str) -> Agent {
        let view = self
            .api(
                reqwest::Method::POST,
                "/api/sessions",
                json!({"workspace_id": self.workspace, "kind": "claude", "name": name}),
            )
            .await;
        self.agent_by_id(view["id"].as_str().unwrap()).await
    }

    async fn agent_by_id(&self, id: &str) -> Agent {
        let path = self.root.join(format!("log/claude-{id}.env"));
        let deadline = Instant::now() + WAIT;
        let env = loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let env: HashMap<String, String> = text
                    .lines()
                    .filter_map(|l| l.split_once('='))
                    .map(|(k, v)| (k.to_owned(), v.to_owned()))
                    .collect();
                if env.contains_key(report::SECRET_ENV) {
                    break env;
                }
            }
            assert!(Instant::now() < deadline, "session {id} never started");
            sleep(Duration::from_millis(25)).await;
        };
        Agent {
            id: id.to_owned(),
            secret: env[report::SECRET_ENV].clone(),
            hub: self.url(),
            typed: self.root.join(format!("log/claude-{id}.in")),
            http: self.http.clone(),
        }
    }
}

struct Agent {
    id: String,
    secret: String,
    hub: String,
    typed: PathBuf,
    http: reqwest::Client,
}

impl Agent {
    async fn post(&self, path: &str, body: &Value) -> Value {
        self.http
            .post(format!("{}{path}", self.hub))
            .header(SESSION_HEADER, &self.id)
            .header(SECRET_HEADER, &self.secret)
            .json(body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap_or(Value::Null)
    }

    async fn hook(&self, event: &str, mut payload: Value) {
        payload["hook_event_name"] = json!(event);
        self.post("/api/telemetry/hook", &payload).await;
    }

    /// A finished turn ending with `said` as its last words.
    async fn turn(&self, said: &str) {
        self.hook("UserPromptSubmit", json!({"prompt": "go"})).await;
        sleep(Duration::from_millis(50)).await;
        self.hook("Stop", json!({"last_assistant_message": said}))
            .await;
    }

    async fn tool(&self, name: &str, arguments: Value) -> (bool, String) {
        let answer = self
            .post(
                "/api/telemetry/mcp",
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": name, "arguments": arguments}}),
            )
            .await;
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
        assert!(!error, "{name}: {said}");
        said
    }

    async fn typed_has(&self, needle: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let typed = String::from_utf8_lossy(&std::fs::read(&self.typed).unwrap_or_default())
                .into_owned();
            if typed.contains(needle) {
                return;
            }
            assert!(Instant::now() < deadline, "never typed {needle:?}: {typed}");
            sleep(Duration::from_millis(50)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lead_starts_hears_and_ends_a_child_on_another_machine() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let origin = root.join("origin.git");
    git(
        &root,
        &["init", "--quiet", "--bare", "-b", "main", "origin.git"],
    );
    let seed = root.join("seed");
    git(&root, &["clone", "--quiet", "origin.git", "seed"]);
    std::fs::write(seed.join("README.md"), "base\n").unwrap();
    git(&seed, &["add", "-A"]);
    git(&seed, &["commit", "--quiet", "-m", "base"]);
    git(&seed, &["push", "--quiet", "origin", "HEAD:main"]);

    let a = Machine::start(&root.join("a"), &origin, None).await;
    let b = Machine::start(&root.join("b"), &origin, Some("a")).await;
    a.add_machine("b", &b).await;
    b.add_machine("a", &a).await;

    let lead = a.agent("lead").await;
    lead.turn("ready").await;
    // An agent's own credential is a credential: its connection is kept
    // (a slow tool call is not cut at the unauthenticated deadline); a
    // wrong secret is not.
    let keep = |secret: &str| {
        lead.http
            .post(format!("{}/api/telemetry/mcp", lead.hub))
            .header(SESSION_HEADER, &lead.id)
            .header(SECRET_HEADER, secret)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
    };
    let kept = keep(&lead.secret).await.unwrap();
    assert!(kept.headers().get("connection").is_none(), "{kept:?}");
    let wrong = keep(&"0".repeat(lead.secret.len())).await.unwrap();
    assert_eq!(wrong.headers()["connection"], "close");
    // A start elsewhere cannot wait on the operator here: allowed only.
    let (refused, said) = lead
        .tool(
            "start_session",
            json!({"name": "kid", "prompt": "Do the thing.", "machine": "b"}),
        )
        .await;
    assert!(
        refused && said.contains("needs start-sessions allowed"),
        "{said}"
    );
    a.api(
        reqwest::Method::PUT,
        &format!("/api/sessions/{}/start-policy", lead.id),
        json!({"policy": "allowed"}),
    )
    .await;

    // An unpushed branch is refused: the other machine cuts from origin.
    let repo_a = root.join("a/repo");
    git(&repo_a, &["checkout", "--quiet", "-b", "feature"]);
    let (refused, said) = lead
        .tool(
            "start_session",
            json!({"name": "kid", "prompt": "Do the thing.", "machine": "b"}),
        )
        .await;
    assert!(refused && said.contains("push it first"), "{said}");
    git(&repo_a, &["push", "--quiet", "origin", "feature"]);

    let said = lead
        .ok(
            "start_session",
            json!({"name": "kid", "prompt": "Do the thing.", "machine": "b"}),
        )
        .await;
    assert!(said.contains("on machine b"), "{said}");
    let kid_id = said
        .split("(id ")
        .nth(1)
        .and_then(|r| r.split(')').next())
        .unwrap()
        .to_owned();
    // It runs on b, in a worktree cut from the pushed branch, linked to
    // its lead on a.
    let view = b
        .api(
            reqwest::Method::GET,
            &format!("/api/sessions/{kid_id}"),
            json!(null),
        )
        .await;
    assert_eq!(view["labels"]["fw.parent"], lead.id.as_str(), "{view}");
    assert_eq!(view["labels"]["fw.parent_hub"], a.hub.telemetry().host());
    let kid_dir = PathBuf::from(view["cwd"].as_str().unwrap());
    assert_eq!(
        git(&kid_dir, &["rev-parse", "HEAD"]),
        git(&repo_a, &["rev-parse", "feature"])
    );
    let kid = b.agent_by_id(&kid_id).await;
    kid.turn("starting").await;
    // A child of a lead elsewhere starts nothing, even allowed: no depth
    // limit would hold across machines.
    b.api(
        reqwest::Method::PUT,
        &format!("/api/sessions/{kid_id}/start-policy"),
        json!({"policy": "allowed"}),
    )
    .await;
    let (refused, said) = kid
        .tool(
            "start_session",
            json!({"name": "grandkid", "prompt": "More."}),
        )
        .await;
    assert!(
        refused && said.contains("started from another machine"),
        "{said}"
    );

    // The child messages its lead across the link.
    let said = kid
        .ok(
            "message_session",
            json!({"to": lead.id, "text": "Which schema version?"}),
        )
        .await;
    assert!(said.contains("Queued for your lead"), "{said}");
    lead.typed_has("Which schema version?").await;
    lead.turn("answered").await;

    // The lead sees it through the forwarded telemetry: status, message.
    let deadline = Instant::now() + WAIT;
    let status = loop {
        let (error, said) = lead.tool("session_status", json!({"to": kid_id})).await;
        if !error {
            break said;
        }
        assert!(Instant::now() < deadline, "no remote status: {said}");
        sleep(Duration::from_millis(200)).await;
    };
    assert!(status.contains("on machine b"), "{status}");
    // By name too, even when a session here has the same name: the lead
    // reaches the child it started.
    let _namesake = a.agent("kid").await;
    lead.ok(
        "message_session",
        json!({"to": "kid", "text": "Use version 3."}),
    )
    .await;
    kid.typed_has("Use version 3.").await;

    // Its report reaches the lead through its children watch.
    kid.turn("REPORT: done, branch kid pushed. Merge it?").await;
    lead.typed_has("REPORT: done, branch kid pushed").await;

    // The lead ends it at rest: closed on b.
    let said = lead
        .ok(
            "end_session",
            json!({"to": kid_id, "mode": "at_rest", "dry_run": true}),
        )
        .await;
    assert!(said.contains("Dry run"), "{said}");
    // Just after its turn it settles: B refuses until it is at rest.
    let deadline = Instant::now() + WAIT;
    let said = loop {
        let (error, said) = lead
            .tool("end_session", json!({"to": kid_id, "mode": "at_rest"}))
            .await;
        if !error {
            break said;
        }
        assert!(
            said.contains("try again") && Instant::now() < deadline,
            "{said}"
        );
        sleep(Duration::from_millis(200)).await;
    };
    assert!(said.contains("Ended"), "{said}");
    // Ended: no longer the lead's to reach.
    let (error, said) = lead.tool("session_status", json!({"to": kid_id})).await;
    assert!(error, "{said}");

    // auto: the least busy registered machine that answers.
    let said = lead
        .ok(
            "start_session",
            json!({"name": "kid2", "prompt": "Next.", "machine": "auto"}),
        )
        .await;
    assert!(said.contains("on machine b"), "{said}");
}
