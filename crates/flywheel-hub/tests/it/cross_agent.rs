use super::*;

const CLAUDE: &str = "claude";
const CODEX: &str = "codex";
const GEMINI: &str = "gemini";

const START: &str = "start_session";

async fn trio() -> TestHub {
    let hub = TestHub::start().await;
    let repo = hub.root.join("repo");
    git(&repo, &["init", "-q", "-b", "main"]);
    for n in 0..2 {
        support::write(&repo.join("f"), &format!("{n}\n"));
        git(&repo, &["add", "f"]);
        git(&repo, &["commit", "-q", "-m", &format!("c{n}")]);
    }
    for name in ["no-codex", "no-agy"] {
        fake_agent(&hub.root.join("bin"), name, &hub.root.join("log"));
    }
    hub
}

async fn member(hub: &mut TestHub, kind: &str, name: &str, extra: Value) -> Agent {
    if hub.workspace.is_none() {
        let ws = hub
            .post(
                "/api/workspaces",
                json!({ "name": "ws", "folders": [hub.root.join("repo")] }),
            )
            .await;
        hub.workspace = Some(support::text(&ws, "id").to_owned());
    }
    let mut body = json!({ "workspace_id": hub.workspace, "kind": kind, "name": name,
                           "cols": 100, "rows": 30 });
    for (key, value) in extra.as_object().into_iter().flatten() {
        body[key] = value.clone();
    }
    let view = hub.post("/api/sessions", body).await;
    let agent = as_agent(hub, &view);
    hub.policy(&agent, "allowed").await;
    agent
}

fn as_agent(hub: &TestHub, view: &Value) -> Agent {
    Agent {
        name: support::text(view, "name").to_owned(),
        id: support::text(view, "id").to_owned(),
        log: hub.root.join("log"),
        transcript: PathBuf::new(),
        hub: format!("http://{}", hub.addr),
        http: hub.http.clone(),
    }
}

async fn argv(hub: &TestHub, view: &Value) -> Vec<String> {
    let agent = as_agent(hub, view);
    agent.env(None).await;
    std::fs::read_to_string(agent.path("argv"))
        .unwrap_or_default()
        .split('\0')
        .map(str::to_owned)
        .collect()
}

async fn first_prompt(hub: &TestHub, view: &Value) -> String {
    let argv = argv(hub, view).await.join("\n");
    let queue = hub.queue(support::text(view, "id")).await;
    let queued = queue["items"].as_array().into_iter().flatten();
    let queued: Vec<&str> = queued.filter_map(|i| i["text"].as_str()).collect();
    format!("{argv}\n{}", queued.join("\n"))
}

fn launch(kind: &str) -> Value {
    match kind {
        CODEX => json!({ "approval": "on-request", "sandbox": "workspace-write" }),
        CLAUDE => json!({ "permission_mode": "acceptEdits", "model": "opus" }),
        _ => json!({ "permission_mode": "accept-edits", "model": "gemini-4-carbon-high" }),
    }
}

fn expected(from: &str, to: &str) -> Value {
    match (from, to) {
        (_, CODEX) => json!({ "approval": "on-request", "sandbox": "read-only" }),
        (_, CLAUDE) => json!({ "permission_mode": "acceptEdits" }),
        _ => json!({ "permission_mode": "accept-edits" }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_agent_starts_each_other_one_with_its_own_defaults_and_no_wider_permissions() {
    let mut hub = trio().await;
    for from in [CLAUDE, CODEX, GEMINI] {
        let lead = member(&mut hub, from, &format!("lead-{from}"), launch(from)).await;
        for to in [CLAUDE, CODEX, GEMINI] {
            let name = format!("{from}-to-{to}");
            let mut args = json!({ "name": name, "prompt": "Goal: x" });
            if from != to {
                args["agent"] = json!(to);
            }
            let said = lead.ok(START, args).await;
            let view = hub.named(&name).await.expect("it started");
            assert_eq!(view["kind"], to, "{view}");
            assert_eq!(view["opened_by"], lead.id.as_str());
            let mut has = view["launch"].clone();
            if from == to {
                assert_eq!(has, launch(from), "its own kind keeps its options");
                assert!(!said.contains("It runs on"), "{said}");
            } else {
                assert!(has.as_object_mut().unwrap().remove("model").is_none());
                assert_eq!(has, expected(from, to), "{name}");
                assert!(said.contains("It runs on"), "{said}");
            }
            let prompt = first_prompt(&hub, &view).await;
            assert!(prompt.contains("Goal: x"), "{prompt}");
            let preamble = &prompt[prompt.find("started this agent session").unwrap()..];
            let preamble = &preamble[..preamble.find("Goal: x").unwrap()];
            assert!(preamble.contains("no message_session copy"), "{prompt}");
            assert!(!preamble.contains("mcp__"), "{prompt}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_or_an_account_of_another_agent_is_refused_and_the_worker_model_stays_claudes() {
    let mut hub = trio().await;
    let mut tunables = hub.hub.tunables();
    tunables.worker_model = Some("sonnet".into());
    hub.hub.set_tunables(tunables);
    let lead = member(&mut hub, CLAUDE, "lead", json!({})).await;
    let codex = member(&mut hub, CODEX, "codex-lead", json!({})).await;
    let start = |extra: Value| {
        let mut args = json!({ "name": "w", "prompt": "Goal: x" });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        args
    };
    for (args, names) in [
        (json!({"agent": "codex", "model": "haiku"}), "gpt-6-luna"),
        (
            json!({"agent": "gemini", "model": "gpt-6-luna"}),
            "gemini-4-hydrogen-low",
        ),
        (json!({"agent": "claude", "model": "gpt-6-luna"}), "haiku"),
        (json!({"agent": "gpt"}), "claude, codex or gemini"),
        (
            json!({"agent": "codex", "account": "work"}),
            "no codex account",
        ),
        (json!({"agent": "gemini", "account": "work"}), "account"),
    ] {
        let (error, said) = lead.tool(START, start(args)).await;
        assert!(error && said.contains(names), "{said}");
    }
    let (error, said) = codex.tool(START, start(json!({"model": "haiku"}))).await;
    assert!(error && said.contains("gpt-6-luna"), "{said}");
    assert!(hub.named("w").await.is_none());

    let model = async |lead: &Agent, name: &str, agent: Value| {
        lead.ok(
            START,
            json!({"name": name, "prompt": "Goal: x", "agent": agent}),
        )
        .await;
        hub.named(name).await.unwrap()["launch"]["model"].clone()
    };
    assert_eq!(model(&lead, "same", Value::Null).await, "sonnet");
    assert_eq!(model(&codex, "back", json!("claude")).await, "sonnet");
    assert_eq!(model(&lead, "over", json!("codex")).await, Value::Null);
    lead.ok(START, start(json!({"model": "my-own-model"})))
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_that_waits_for_approval_keeps_its_agent() {
    let mut hub = trio().await;
    let lead = member(&mut hub, CLAUDE, "lead", launch(CLAUDE)).await;
    hub.policy(&lead, "ask").await;
    let said = lead
        .ok(
            START,
            json!({"name": "w", "prompt": "Goal: x", "agent": "gemini"}),
        )
        .await;
    assert!(said.starts_with("Waiting for the operator"), "{said}");
    assert!(said.contains("It runs on Gemini"), "{said}");
    let view = hub.session(&lead.id).await;
    let id = view["start_requests"][0]["id"].as_str().unwrap().to_owned();
    let started = hub
        .post(&format!("/api/sessions/{}/starts/{id}", lead.id), json!({}))
        .await;
    assert_eq!(started["kind"], GEMINI, "{started}");
    assert_eq!(started["launch"], expected(CLAUDE, GEMINI));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handoff_to_another_agent_carries_the_work_and_no_tool_only_claude_has() {
    let mut hub = trio().await;
    for (from, to) in [(CLAUDE, CODEX), (CODEX, GEMINI), (GEMINI, CLAUDE)] {
        let old = member(&mut hub, from, &format!("old-{from}"), launch(from)).await;
        old.ok("save_state", json!({"text": "Decided: ship batch 17."}))
            .await;
        old.ok("record_ruling", json!({"text": "Never touch prod."}))
            .await;
        old.ok(
            "watch",
            json!({"every": "6h", "prompt": "Look at the queue."}),
        )
        .await;
        let (error, said) = old
            .tool("handoff", json!({"prompt": "Goal: go on", "agent": "vim"}))
            .await;
        assert!(error && said.contains("claude, codex or gemini"), "{said}");
        let said = old
            .ok("handoff", json!({"prompt": "Goal: go on", "agent": to}))
            .await;
        assert!(said.contains("It runs on"), "{said}");
        let next = hub
            .post(&format!("/api/sessions/{}/continue", old.id), json!({}))
            .await;
        assert_eq!(next["kind"], to, "{next}");
        assert_eq!(next["continues"], old.id.as_str());
        assert_eq!(next["launch"], expected(from, to));
        let all = first_prompt(&hub, &next).await;
        let prompt = &all[all.find("Goal: go on").unwrap()..];
        for part in ["Decided: ship batch 17.", "Never touch prod.", "every 6h"] {
            assert!(prompt.contains(part), "{prompt}");
        }
        for only_claude in ["mcp__", "ToolSearch", "TodoWrite"] {
            assert!(!prompt.contains(only_claude), "{prompt}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_can_send_a_handoff_to_another_agent_than_the_one_proposed() {
    let mut hub = trio().await;
    let old = member(&mut hub, CLAUDE, "old", launch(CLAUDE)).await;
    old.ok(
        "handoff",
        json!({"prompt": "Goal: go on", "agent": "codex", "model": "gpt-6-luna"}),
    )
    .await;
    let path = format!("/api/sessions/{}/continue", old.id);
    let (status, refused) = hub
        .call(
            reqwest::Method::POST,
            &path,
            Some(json!({"agent": "gemini", "model": "opus"})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    let next = hub.post(&path, json!({"agent": "gemini"})).await;
    assert_eq!(next["kind"], GEMINI);
    assert_eq!(next["launch"], expected(CLAUDE, GEMINI));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_replaced_by_one_of_another_agent() {
    let mut hub = trio().await;
    let old = member(&mut hub, CLAUDE, "old", launch(CLAUDE)).await;
    old.ok("save_state", json!({"text": "Decided: ship batch 17."}))
        .await;
    old.turn().await;
    let (error, said) = old
        .tool(
            "replace_session",
            json!({"to": "old", "name": "new", "prompt": "Goal: go on",
                   "agent": "codex", "model": "opus"}),
        )
        .await;
    assert!(error && said.contains("gpt-6-luna"), "{said}");
    let said = old
        .ok(
            "replace_session",
            json!({"to": "old", "name": "new", "prompt": "Goal: go on",
                   "agent": "codex", "model": "gpt-6-luna"}),
        )
        .await;
    assert!(said.contains("It runs on Codex"), "{said}");
    old.turn().await;
    let new = support::eventually_async("the successor to start", WAIT, || hub.named("new")).await;
    let mut has = expected(CLAUDE, CODEX);
    has["model"] = json!("gpt-6-luna");
    assert_eq!(new["kind"], CODEX);
    assert_eq!(new["launch"], has);
    let prompt = first_prompt(&hub, &new).await;
    assert!(prompt.contains("Decided: ship batch 17."), "{prompt}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reviewer_of_another_agent_or_on_gemini_is_read_only_and_others_are_as_before() {
    let mut hub = trio().await;
    let repo = hub.root.join("repo");
    let (base, head) = (
        git(&repo, &["rev-parse", "HEAD~1"]),
        git(&repo, &["rev-parse", "HEAD"]),
    );
    let lead = member(&mut hub, CLAUDE, "lead", launch(CLAUDE)).await;
    let codex = member(&mut hub, CODEX, "codex-lead", launch(CODEX)).await;
    let gemini = member(&mut hub, GEMINI, "gemini-lead", launch(GEMINI)).await;
    let said = gemini
        .ok(
            "request_review",
            json!({"base": base, "head": head, "name": "own"}),
        )
        .await;
    assert!(said.contains("the hub's hook"), "{said}");
    let own = hub.named("own").await.unwrap();
    assert_eq!(
        own["launch"],
        json!({"permission_mode": "read-only", "model": "gemini-4-carbon-high"})
    );
    let prompt = first_prompt(&hub, &own).await;
    assert!(prompt.contains("your session is read-only"), "{prompt}");
    let cases = [
        (
            &lead,
            CODEX,
            json!({"approval": "never", "sandbox": "read-only"}),
            "Codex's sandbox",
        ),
        (
            &lead,
            GEMINI,
            json!({"permission_mode": "read-only"}),
            "the hub's hook",
        ),
        (
            &codex,
            CLAUDE,
            json!({"permission_mode": "read-only"}),
            "no edit tools",
        ),
    ];
    for (asker, to, launch, held) in cases {
        let name = format!("r-{to}");
        let said = asker
            .ok(
                "request_review",
                json!({"base": base, "head": head, "agent": to, "name": name}),
            )
            .await;
        assert!(
            said.contains("Read-only: ") && said.contains(held),
            "{said}"
        );
        let view = hub.named(&name).await.unwrap();
        assert_eq!(view["kind"], to);
        assert_eq!(view["launch"], launch);
        let prompt = first_prompt(&hub, &view).await;
        assert!(prompt.contains("your session is read-only"), "{prompt}");
        if to == CLAUDE {
            let argv = argv(&hub, &view).await;
            assert!(argv.iter().any(|a| a == "dontAsk"), "{argv:?}");
            let settings = argv.iter().find(|a| a.contains("PreToolUse")).unwrap();
            assert!(settings.contains("--read-only"), "{settings}");
        }
        if to == GEMINI {
            let hooks = std::fs::read_to_string(
                hub.root
                    .join("state/gemini")
                    .join(view["id"].as_str().unwrap())
                    .join("hub/.agents/hooks.json"),
            )
            .unwrap();
            assert!(hooks.contains("--read-only "), "{hooks}");
        }
    }
    lead.ok(
        "request_review",
        json!({"base": base, "head": head, "name": "same"}),
    )
    .await;
    let same = hub.named("same").await.unwrap();
    assert_eq!(same["launch"], launch(CLAUDE));
}
