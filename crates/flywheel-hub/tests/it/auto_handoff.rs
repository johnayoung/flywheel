use super::*;

const WARNED: &str = "save_state now if your state changed; the hub hands you off at your next \
                      boundary.";

async fn context(agent: &Agent, pct: f64) {
    context_of(agent, pct, 200_000).await;
}

async fn context_of(agent: &Agent, pct: f64, window: u64) {
    let env = agent.env(None).await;
    let sent = report::send(
        Path::new(&env[report::SOCKET_ENV]),
        &report::Report {
            session: env[report::SESSION_ENV].clone(),
            secret: env[report::SECRET_ENV].clone(),
            source: "claude".into(),
            event: "statusline".into(),
            detail: None,
            payload: Some(json!({"context_window": {
                "used_percentage": pct, "context_window_size": window}})),
        },
    );
    assert!(sent.is_ok(), "the status line reaches the hub: {sent:?}");
}

async fn progress_turn(agent: &Agent, items: Value) {
    agent
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    let call = json!({"tool_name": "mcp__flywheel__report_progress", "tool_use_id": "p1",
                      "tool_input": { "items": items }});
    agent.hook("PreToolUse", call.clone()).await;
    agent.hook("PostToolUse", call).await;
    agent.hook("Stop", json!({})).await;
}

fn steps(first: &str, second: &str) -> Value {
    json!([{"title": "Build A", "status": first}, {"title": "Build B", "status": second}])
}

async fn warned(agent: &Agent, head: &str) {
    agent
        .typed_has(&format!("Context at {head}): {WARNED}"))
        .await;
    assert_eq!(
        agent.typed().matches(WARNED).count(),
        1,
        "{}",
        agent.typed()
    );
    agent.turn().await;
}

async fn kept(hub: &TestHub, agent: &Agent, successor: &str) {
    let gone = timeout(WOULD_HAVE, hub.gone(&agent.id)).await;
    assert!(gone.is_err(), "{} was handed off", agent.name);
    let view = hub.session(&agent.id).await;
    assert_eq!(view["state"], "running", "{view}");
    assert!(view["ending"].is_null(), "{view}");
    assert!(hub.named(successor).await.is_none(), "{successor} started");
}

async fn handed_off(hub: &TestHub, agent: &Agent, successor: &str) -> Value {
    hub.gone(&agent.id).await;
    let Some(next) = hub.named(successor).await else {
        panic!("{successor} did not start");
    };
    assert_eq!(next["continues"], agent.id.as_str(), "{next}");
    next
}

async fn handoff_events(hub: &TestHub) -> Vec<Value> {
    log_has(hub, "handoff", &["handoff.auto"]).await;
    hub.get("/api/log?filter=kind%3Dhandoff&limit=100").await["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["kind"] == "handoff.auto")
        .cloned()
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_soft_a_session_is_warned_once_and_handed_off_after_a_finished_step() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    let cwd = hub.session(&worker.id).await["cwd"].clone();
    progress_turn(&worker, steps("in_progress", "pending")).await;
    worker
        .ok("save_state", json!({"text": "Next: land B on main."}))
        .await;

    context(&worker, 55.0).await;
    warned(&worker, "110k tokens (55%, past the soft threshold of 100k").await;
    kept(&hub, &worker, "worker-2").await;

    context(&worker, 60.0).await;
    worker.turn().await;
    kept(&hub, &worker, "worker-2").await;
    assert_eq!(worker.typed().matches(WARNED).count(), 1, "warned once");

    progress_turn(&worker, steps("completed", "in_progress")).await;
    let next = handed_off(&hub, &worker, "worker-2").await;
    assert_eq!(next["owner"], lead.id.as_str());
    assert_eq!(next["cwd"], cwd);
    let argv = std::fs::read_to_string(hub.agent(&next).path("argv")).unwrap();
    assert!(
        argv.contains(
            "automatic context handoff from worker (at 120k tokens, 60% of its context window)"
        ),
        "{argv:?}"
    );
    assert!(argv.contains("Next: land B on main."), "{argv:?}");

    let events = handoff_events(&hub).await;
    assert_eq!(events.len(), 1, "{events:?}");
    let body = &events[0]["body"];
    assert_eq!(body["predecessor"], worker.id.as_str(), "{body}");
    assert_eq!(body["successor"], next["id"], "{body}");
    assert_eq!(body["successor_name"], "worker-2", "{body}");
    assert_eq!(body["context_pct"], 60, "{body}");
    assert_eq!(body["threshold"], "soft", "{body}");
    assert_eq!(body["used_tokens"], 120_000, "{body}");
    assert_eq!(body["threshold_tokens"], 100_000, "{body}");
    assert!(body["prompt_chars"].as_u64().unwrap() > 60, "{body}");
    let (code, out, err) = hub_cli(&hub, &["tail", "--kind", "handoff"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("handoff.auto"), "{out}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_hard_any_rest_hands_off_but_never_an_open_tool_or_an_open_ask() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let busy = hub.claude("busy", Some(&lead), json!({})).await;
    let asker = hub.claude("asker-4", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&busy, steps("in_progress", "pending")).await;
    asker.turn().await;

    context(&busy, 80.0).await;
    busy.typed_has("Context at 160k tokens (80%, past the hard threshold of 150k)")
        .await;
    busy.hook("UserPromptSubmit", json!({"prompt": "test"}))
        .await;
    let call = json!({"tool_name": "Bash", "tool_use_id": "t1",
                      "tool_input": {"command": "cargo test"}});
    busy.hook("PreToolUse", call).await;

    context(&asker, 90.0).await;
    asker
        .typed_has("Context at 180k tokens (90%, past the hard threshold of 150k)")
        .await;
    asker
        .hook("UserPromptSubmit", json!({"prompt": "ask"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "a1",
        "tool_input": {"kind": "answer", "text": "One fact before I ship.",
            "questions": [{"theme": "Ship", "text": "Ship today?", "type": "confirm",
                           "recommended": "yes"}]}});
    asker.hook("PreToolUse", ask.clone()).await;
    asker.hook("PostToolUse", ask).await;
    asker
        .hook("Stop", json!({"last_assistant_message": "Asked."}))
        .await;
    support::eventually_async("the asker asking", WAIT, async || {
        let state = hub.session(&asker.id).await["agent"]["state"].clone();
        if state == "asking" {
            Ok(())
        } else {
            Err(state)
        }
    })
    .await;

    kept(&hub, &busy, "busy-2").await;
    kept(&hub, &asker, "asker-5").await;

    busy.hook(
        "PostToolUse",
        json!({"tool_name": "Bash", "tool_use_id": "t1", "tool_input": {"command": "cargo test"},
               "tool_response": {"stdout": "ok", "stderr": "", "interrupted": false}}),
    )
    .await;
    busy.hook("Stop", json!({})).await;
    let next = handed_off(&hub, &busy, "busy-2").await;
    let events = handoff_events(&hub).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["body"]["threshold"], "hard");
    assert_eq!(events[0]["body"]["context_pct"], 80);
    assert_eq!(events[0]["body"]["used_tokens"], 160_000);
    assert_eq!(events[0]["body"]["threshold_tokens"], 150_000);
    assert_eq!(events[0]["body"]["successor"], next["id"]);
    kept(&hub, &asker, "asker-5").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_context_reading_or_handoff_auto_off_hands_nothing_off() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let blind = hub.claude("blind", Some(&lead), json!({})).await;
    let full = hub.claude("full", Some(&lead), json!({})).await;
    for agent in [&lead, &blind, &full] {
        agent.turn().await;
    }
    let mut tunables = hub.hub.tunables();
    tunables.handoff.auto = false;
    hub.hub.set_tunables(tunables.clone());
    context(&full, 95.0).await;
    kept(&hub, &blind, "blind-2").await;
    kept(&hub, &full, "full-2").await;
    assert!(!full.typed().contains(WARNED), "{}", full.typed());
    assert!(!blind.typed().contains(WARNED), "{}", blind.typed());

    tunables.handoff.auto = true;
    hub.hub.set_tunables(tunables);
    warned(&full, "190k tokens (95%, past the hard threshold of 150k").await;
    handed_off(&hub, &full, "full-2").await;
    kept(&hub, &blind, "blind-2").await;
    assert!(!blind.typed().contains(WARNED), "{}", blind.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_large_window_the_token_thresholds_fire_before_the_percent_ones() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let under = hub.claude("under", Some(&lead), json!({})).await;
    let soft = hub.claude("soft", Some(&lead), json!({})).await;
    let hard = hub.claude("hard", Some(&lead), json!({})).await;
    let small = hub.claude("small", Some(&lead), json!({})).await;
    lead.turn().await;
    for agent in [&under, &soft, &hard, &small] {
        progress_turn(agent, steps("in_progress", "pending")).await;
    }

    context_of(&under, 19.0, 1_000_000).await;
    context_of(&soft, 21.0, 1_000_000).await;
    context_of(&hard, 36.0, 1_000_000).await;
    context_of(&small, 130_000.0 / 258_400.0 * 100.0, 258_400).await;

    warned(&soft, "210k tokens (21%, past the soft threshold of 200k").await;
    warned(&small, "130k tokens (50%, past the soft threshold of 129k").await;
    warned(&hard, "360k tokens (36%, past the hard threshold of 350k").await;
    let next = handed_off(&hub, &hard, "hard-2").await;
    kept(&hub, &soft, "soft-2").await;
    kept(&hub, &small, "small-2").await;
    kept(&hub, &under, "under-2").await;
    assert!(!under.typed().contains(WARNED), "{}", under.typed());

    progress_turn(&soft, steps("completed", "in_progress")).await;
    progress_turn(&small, steps("completed", "in_progress")).await;
    handed_off(&hub, &soft, "soft-2").await;
    handed_off(&hub, &small, "small-2").await;
    kept(&hub, &under, "under-2").await;

    let events = handoff_events(&hub).await;
    let body = |id: &str| {
        events
            .iter()
            .map(|e| &e["body"])
            .find(|b| b["predecessor"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no handoff.auto for {id}: {events:?}"))
    };
    let hard_body = body(&hard.id);
    assert_eq!(hard_body["threshold"], "hard", "{hard_body}");
    assert_eq!(hard_body["used_tokens"], 360_000, "{hard_body}");
    assert_eq!(hard_body["threshold_tokens"], 350_000, "{hard_body}");
    assert_eq!(hard_body["context_pct"], 36, "{hard_body}");
    assert_eq!(hard_body["successor"], next["id"], "{hard_body}");
    let soft_body = body(&soft.id);
    assert_eq!(soft_body["threshold"], "soft", "{soft_body}");
    assert_eq!(soft_body["used_tokens"], 210_000, "{soft_body}");
    assert_eq!(soft_body["threshold_tokens"], 200_000, "{soft_body}");
    let small_body = body(&small.id);
    assert_eq!(small_body["threshold"], "soft", "{small_body}");
    assert_eq!(small_body["used_tokens"], 130_000, "{small_body}");
    assert_eq!(small_body["threshold_tokens"], 129_200, "{small_body}");
}
