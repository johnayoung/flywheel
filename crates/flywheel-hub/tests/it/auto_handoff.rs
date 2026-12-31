use super::*;

const WARNED: &str = "save_state now if your state changed; the hub hands you off at your next \
                      boundary.";

async fn pinned(caps: Option<(u64, u64)>) -> TestHub {
    let hub = TestHub::start().await;
    let mut tunables = hub.hub.tunables();
    tunables.handoff.soft_pct = 50;
    tunables.handoff.hard_pct = 75;
    tunables.handoff.soft_tokens = caps.map(|c| c.0);
    tunables.handoff.hard_tokens = caps.map(|c| c.1);
    hub.hub.set_tunables(tunables);
    hub
}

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

async fn over(agent: &Agent, pct: f64) {
    over_of(agent, pct, 200_000).await;
}

async fn over_of(agent: &Agent, pct: f64, window: u64) {
    agent
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    context_of(agent, pct, window).await;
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

async fn warned(hub: &TestHub, agent: &Agent, head: &str) {
    let warning = format!("Context at {head}): {WARNED}");
    hub.told(agent, &warning).await;
    agent.hook("Stop", json!({})).await;
    agent.typed_has(&warning).await;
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
    let path = format!("/api/sessions/{}", agent.id);
    support::eventually_async("the handoff", WAIT, async || {
        let (status, view) = hub.call(reqwest::Method::GET, &path, None).await;
        if status == StatusCode::NOT_FOUND || !view["ended"].is_null() {
            Ok(())
        } else {
            Err(view)
        }
    })
    .await;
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
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    lead.turn().await;
    let cwd = hub.session(&worker.id).await["cwd"].clone();
    progress_turn(&worker, steps("in_progress", "pending")).await;
    worker
        .ok("save_state", json!({"text": "Next: land B on main."}))
        .await;

    over(&worker, 55.0).await;
    warned(
        &hub,
        &worker,
        "110k tokens (55%, past the soft threshold of 100k",
    )
    .await;
    kept(&hub, &worker, "worker-2").await;

    context(&worker, 60.0).await;
    worker.turn().await;
    kept(&hub, &worker, "worker-2").await;
    assert_eq!(worker.typed().matches(WARNED).count(), 1, "warned once");

    progress_turn(&worker, steps("completed", "in_progress")).await;
    let next = handed_off(&hub, &worker, "worker-2").await;
    assert_eq!(next["cwd"], cwd);
    let argv = std::fs::read_to_string(hub.agent(&next).path("argv")).unwrap();
    assert!(
        argv.contains("From the flywheel hub: you continue worker's work in a fresh context."),
        "{argv:?}"
    );
    assert!(!argv.contains("120k tokens"), "{argv:?}");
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
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let busy = hub.claude("busy", None, json!({})).await;
    let asker = hub.claude("asker-4", None, json!({})).await;
    lead.turn().await;
    progress_turn(&busy, steps("in_progress", "pending")).await;
    asker.turn().await;

    over(&busy, 80.0).await;
    hub.told(
        &busy,
        "Context at 160k tokens (80%, past the hard threshold of 150k)",
    )
    .await;
    let call = json!({"tool_name": "Bash", "tool_use_id": "t1",
                      "tool_input": {"command": "cargo test"}});
    busy.hook("PreToolUse", call).await;

    over(&asker, 90.0).await;
    hub.told(
        &asker,
        "Context at 180k tokens (90%, past the hard threshold of 150k)",
    )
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
    busy.typed_has(WARNED).await;
    busy.turn().await;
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
#[ignore = "NEEDS FIXING: flaky, about 1 run in 5 a session is warned while handoff.auto is false"]
async fn no_context_reading_or_handoff_auto_off_hands_nothing_off() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let blind = hub.claude("blind", None, json!({})).await;
    let full = hub.claude("full", None, json!({})).await;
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
    over(&full, 95.0).await;
    warned(
        &hub,
        &full,
        "190k tokens (95%, past the hard threshold of 150k",
    )
    .await;
    handed_off(&hub, &full, "full-2").await;
    kept(&hub, &blind, "blind-2").await;
    assert!(!blind.typed().contains(WARNED), "{}", blind.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_large_window_the_token_thresholds_fire_before_the_percent_ones() {
    let mut hub = pinned(Some((200_000, 350_000))).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let under = hub.claude("under", None, json!({})).await;
    let soft = hub.claude("soft", None, json!({})).await;
    let hard = hub.claude("hard", None, json!({})).await;
    let small = hub.claude("small", None, json!({})).await;
    lead.turn().await;
    for agent in [&under, &soft, &hard, &small] {
        progress_turn(agent, steps("in_progress", "pending")).await;
    }

    over_of(&under, 19.0, 1_000_000).await;
    over_of(&soft, 21.0, 1_000_000).await;
    over_of(&hard, 36.0, 1_000_000).await;
    over_of(&small, 130_000.0 / 258_400.0 * 100.0, 258_400).await;

    under.hook("Stop", json!({})).await;
    warned(
        &hub,
        &soft,
        "210k tokens (21%, past the soft threshold of 200k",
    )
    .await;
    warned(
        &hub,
        &small,
        "130k tokens (50%, past the soft threshold of 129k",
    )
    .await;
    warned(
        &hub,
        &hard,
        "360k tokens (36%, past the hard threshold of 350k",
    )
    .await;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn by_default_the_threshold_is_a_percent_of_each_sessions_own_window() {
    let mut hub = TestHub::start().await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let big = hub.claude("big", None, json!({})).await;
    let full = hub.claude("full", None, json!({})).await;
    let small = hub.claude("small", None, json!({})).await;
    lead.turn().await;
    for agent in [&big, &full, &small] {
        progress_turn(agent, steps("in_progress", "pending")).await;
    }

    over_of(&big, 40.0, 1_000_000).await;
    over_of(&full, 86.0, 1_000_000).await;
    over_of(&small, 345_000.0 / 400_000.0 * 100.0, 400_000).await;

    big.hook("Stop", json!({})).await;
    warned(
        &hub,
        &full,
        "860k tokens (86%, past the soft threshold of 850k",
    )
    .await;
    warned(
        &hub,
        &small,
        "345k tokens (86%, past the soft threshold of 340k",
    )
    .await;
    kept(&hub, &big, "big-2").await;
    assert!(!big.typed().contains(WARNED), "{}", big.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bounded_original_goal_survives_alongside_saved_state() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let short = hub
        .claude("short", None, json!({"prompt": "Goal: port the parser."}))
        .await;
    let long_prompt = format!(
        "Goal: rewrite the lexer. {} Keep the API",
        "x".repeat(2_000)
    );
    let long = hub
        .claude("long", None, json!({"prompt": long_prompt}))
        .await;
    let saved = hub
        .claude("saved", None, json!({"prompt": "Goal: hidden."}))
        .await;
    for agent in [&lead, &short, &long, &saved] {
        agent.turn().await;
    }
    saved
        .ok("save_state", json!({"text": "Next: ship it."}))
        .await;

    for agent in [&short, &long, &saved] {
        over(agent, 90.0).await;
    }
    let argv_of = async |agent: &Agent, successor: &str| {
        let next = handed_off(&hub, agent, successor).await;
        std::fs::read_to_string(hub.agent(&next).path("argv")).unwrap()
    };
    for agent in [&short, &long, &saved] {
        warned(
            &hub,
            agent,
            "180k tokens (90%, past the hard threshold of 150k",
        )
        .await;
    }
    let argv = argv_of(&short, "short-2").await;
    assert!(
        argv.contains("Original goal: Goal: port the parser."),
        "{argv:?}"
    );
    let argv = argv_of(&long, "long-2").await;
    let prompt = argv
        .split('\0')
        .find(|s| s.contains("Goal: rewrite the lexer."))
        .unwrap();
    assert!(prompt.contains("Incomplete operator context"), "{prompt}");
    let mut lines = prompt.lines();
    let goal = lines
        .find(|line| line.starts_with("Original goal: Goal: rewrite the lexer."))
        .unwrap();
    assert!(
        goal.contains('…') && goal.ends_with("Keep the API"),
        "{goal}"
    );
    assert_eq!(
        lines.collect::<Vec<_>>(),
        ["Operator: go", "Operator: work", "Operator: go"]
    );
    assert_eq!(prompt.chars().count(), 1500);
    let argv = argv_of(&saved, "saved-2").await;
    assert!(argv.contains("Next: ship it."), "{argv:?}");
    assert!(argv.contains("Goal: hidden."), "{argv:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_handoff_while_a_queued_message_is_being_delivered() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    lead.turn().await;
    progress_turn(&worker, steps("in_progress", "pending")).await;
    over(&worker, 55.0).await;
    hub.told(&worker, WARNED).await;
    worker.hook("Stop", json!({})).await;
    worker.typed_has(WARNED).await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "saving"}))
        .await;
    lead.ok(
        "message_session",
        json!({"to": "worker", "text": "Also check the docs."}),
    )
    .await;
    let queued = hub.queue(&worker.id).await.to_string();
    assert!(queued.contains("Also check the docs."), "{queued}");
    worker.hook("Stop", json!({})).await;
    worker.typed_has("Also check the docs.").await;
    kept(&hub, &worker, "worker-2").await;

    progress_turn(&worker, steps("completed", "in_progress")).await;
    handed_off(&hub, &worker, "worker-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_handoff_while_the_operator_types_into_the_session() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    lead.turn().await;
    progress_turn(&worker, steps("in_progress", "pending")).await;
    over(&worker, 90.0).await;
    hub.told(&worker, WARNED).await;
    worker.hook("Stop", json!({})).await;
    worker.typed_has(WARNED).await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "saving"}))
        .await;
    hub.post(
        &format!("/api/sessions/{}/input", worker.id),
        json!({ "data": "eu-we" }),
    )
    .await;
    worker.typed_has("eu-we").await;
    worker.hook("Stop", json!({})).await;
    kept(&hub, &worker, "worker-2").await;
    let queued = hub.queue(&worker.id).await;
    assert!(
        queued["items"].as_array().is_none_or(|items| items
            .iter()
            .all(|i| i["state"] != "pending" && i["state"] != "sending")),
        "only the typing holds it: {queued}"
    );

    hub.post(
        &format!("/api/sessions/{}/input", worker.id),
        json!({ "data": "st\r" }),
    )
    .await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "eu-west"}))
        .await;
    worker.hook("Stop", json!({})).await;
    handed_off(&hub, &worker, "worker-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manual_replace_racing_the_auto_handoff_yields_one_successor() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    hub.policy(&worker, "allowed").await;
    lead.turn().await;
    progress_turn(&worker, steps("in_progress", "pending")).await;
    over(&worker, 90.0).await;
    let said = worker
        .ok(
            "replace_session",
            json!({"to": "worker", "name": "mine", "prompt": "Goal: carry on.", "session": "keep"}),
        )
        .await;
    assert!(said.starts_with("Replacing yourself with mine"), "{said}");
    worker.hook("Stop", json!({})).await;
    hub.ended(&worker.id).await;
    let mine = hub
        .named("mine")
        .await
        .expect("the manual successor started");
    assert_eq!(mine["continues"], worker.id.as_str(), "{mine}");
    let successors = async || {
        let sessions = hub.get("/api/sessions").await;
        let continuing: Vec<Value> = sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| s["continues"] == worker.id.as_str())
            .cloned()
            .collect();
        continuing
    };
    let second = timeout(
        WOULD_HAVE,
        support::eventually_async("a second successor", WAIT, async || {
            successors().await.len() > 1
        }),
    )
    .await;
    assert!(second.is_err(), "{:?}", successors().await);
    let log = hub.get("/api/log?filter=kind%3Dhandoff&limit=100").await;
    let auto: Vec<&Value> = log["events"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| {
            e["kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("handoff.auto"))
        })
        .collect();
    assert!(auto.is_empty(), "{auto:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_successor_name_already_taken_counts_on_to_the_next_free_one() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    let taken = hub.claude("worker-2", Some(&lead), json!({})).await;
    for agent in [&lead, &taken] {
        agent.turn().await;
    }
    progress_turn(&worker, steps("in_progress", "pending")).await;
    over(&worker, 90.0).await;
    warned(
        &hub,
        &worker,
        "180k tokens (90%, past the hard threshold of 150k",
    )
    .await;
    let next = handed_off(&hub, &worker, "worker-3").await;
    assert_eq!(next["name"], "worker-3", "{next}");
    let still = hub.session(&taken.id).await;
    assert_eq!(still["name"], "worker-2", "{still}");
    assert!(still["continues"].is_null(), "{still}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_already_past_the_threshold_at_rest_waits_for_its_next_turn() {
    let mut hub = pinned(None).await;
    let idle = hub.claude("idle", None, json!({})).await;
    let mut tunables = hub.hub.tunables();
    tunables.handoff.auto = false;
    hub.hub.set_tunables(tunables.clone());
    over(&idle, 90.0).await;
    idle.hook("Stop", json!({})).await;

    tunables.handoff.auto = true;
    hub.hub.set_tunables(tunables);
    kept(&hub, &idle, "idle-2").await;
    assert!(!idle.typed().contains(WARNED), "{}", idle.typed());

    idle.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    warned(
        &hub,
        &idle,
        "180k tokens (90%, past the hard threshold of 150k",
    )
    .await;
    handed_off(&hub, &idle, "idle-2").await;
}

async fn failed(agent: &Agent) {
    agent
        .hook("StopFailure", json!({"error": "server_error"}))
        .await;
}

async fn tick(hub: &mut TestHub) -> Agent {
    let pace = hub.claude("pace", None, json!({})).await;
    pace.turn().await;
    over(&pace, 90.0).await;
    hub.told(&pace, WARNED).await;
    pace
}

const HARD_90: &str = "180k tokens (90%, past the hard threshold of 150k";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_worker_below_hard_is_left_to_its_lead_and_a_failed_one_past_hard_is_not() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let done = hub.claude("done", Some(&lead), json!({})).await;
    let midway = hub.claude("midway", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&done, steps("completed", "completed")).await;
    progress_turn(&midway, steps("in_progress", "pending")).await;

    over(&done, 70.0).await;
    over(&midway, 90.0).await;
    done.hook("Stop", json!({})).await;
    failed(&midway).await;
    warned(&hub, &midway, HARD_90).await;
    let next = handed_off(&hub, &midway, "midway-2").await;
    assert_eq!(next["owner"], lead.id.as_str(), "{next}");
    kept(&hub, &done, "done-2").await;
    assert!(!done.typed().contains(WARNED), "{}", done.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_planless_worker_of_a_running_lead_is_handed_off_only_past_hard() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let soft = hub.claude("soft", Some(&lead), json!({})).await;
    let hard = hub.claude("hard", Some(&lead), json!({})).await;
    lead.turn().await;

    over(&soft, 55.0).await;
    over(&hard, 90.0).await;
    failed(&hard).await;
    soft.hook("Stop", json!({})).await;
    warned(&hub, &hard, HARD_90).await;
    handed_off(&hub, &hard, "hard-2").await;
    kept(&hub, &soft, "soft-2").await;
    assert!(!soft.typed().contains(WARNED), "{}", soft.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_led_worker_working_past_hard_is_handed_off_and_stays_under_its_lead() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let busy = hub.claude("busy", Some(&lead), json!({})).await;
    let below = hub.claude("below", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&busy, steps("completed", "in_progress")).await;
    progress_turn(&below, steps("completed", "in_progress")).await;

    over(&busy, 90.0).await;
    over(&below, 70.0).await;
    support::eventually_async("the workers working", WAIT, async || {
        let states = json!([
            hub.session(&busy.id).await["agent"]["state"],
            hub.session(&below.id).await["agent"]["state"],
        ]);
        if states
            .as_array()
            .into_iter()
            .flatten()
            .all(|s| s == "working")
        {
            Ok(())
        } else {
            Err(states)
        }
    })
    .await;
    warned(&hub, &busy, HARD_90).await;
    below.hook("Stop", json!({})).await;
    let next = handed_off(&hub, &busy, "busy-2").await;
    assert_eq!(next["owner"], lead.id.as_str(), "{next}");
    assert_eq!(next["parent"], lead.id.as_str(), "{next}");
    kept(&hub, &below, "below-2").await;
    assert!(!below.typed().contains(WARNED), "{}", below.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_led_worker_done_past_hard_is_kept_only_if_its_plan_is_finished() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let finished = hub.claude("finished", Some(&lead), json!({})).await;
    let open = hub.claude("open", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&finished, steps("completed", "completed")).await;
    progress_turn(&open, steps("completed", "in_progress")).await;

    context(&finished, 90.0).await;
    context(&open, 90.0).await;
    warned(&hub, &open, HARD_90).await;
    let next = handed_off(&hub, &open, "open-2").await;
    assert_eq!(next["owner"], lead.id.as_str(), "{next}");
    kept(&hub, &finished, "finished-2").await;
    assert!(!finished.typed().contains(WARNED), "{}", finished.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_led_worker_past_its_finished_plan_is_not_warned_of_a_handoff_it_will_not_get() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let busy = hub.claude("busy", Some(&lead), json!({})).await;
    let beyond = hub.claude("beyond", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&busy, steps("completed", "in_progress")).await;
    progress_turn(&beyond, steps("completed", "completed")).await;

    over(&busy, 90.0).await;
    over(&beyond, 90.0).await;
    support::eventually_async("the workers working", WAIT, async || {
        let states = json!([
            hub.session(&busy.id).await["agent"]["state"],
            hub.session(&beyond.id).await["agent"]["state"],
        ]);
        if states
            .as_array()
            .into_iter()
            .flatten()
            .all(|s| s == "working")
        {
            Ok(())
        } else {
            Err(states)
        }
    })
    .await;
    warned(&hub, &busy, HARD_90).await;
    beyond.hook("Stop", json!({})).await;
    handed_off(&hub, &busy, "busy-2").await;
    kept(&hub, &beyond, "beyond-2").await;
    assert!(!beyond.typed().contains(WARNED), "{}", beyond.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_of_a_lead_that_was_handed_off_still_belongs_to_the_lead() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let review = hub.claude("review", Some(&lead), json!({})).await;
    let pace = hub.claude("pace", None, json!({})).await;
    pace.turn().await;
    lead.turn().await;
    review.turn().await;
    lead.typed_has("turn.finished").await;
    lead.turn().await;

    over(&lead, 90.0).await;
    warned(&hub, &lead, HARD_90).await;
    let next = handed_off(&hub, &lead, "lead-2").await;
    let successor = hub.agent(&next);
    std::fs::write(&successor.transcript, "").unwrap();
    successor.env(None).await;

    over(&review, 55.0).await;
    over(&pace, 55.0).await;
    hub.told(&pace, WARNED).await;
    review.hook("Stop", json!({})).await;
    review.turn().await;
    kept(&hub, &review, "review-2").await;
    assert!(!review.typed().contains(WARNED), "{}", review.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_handed_off_after_its_lead_was_is_removed() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    progress_turn(&worker, steps("in_progress", "pending")).await;
    lead.typed_has("turn.finished").await;
    lead.turn().await;

    over(&lead, 90.0).await;
    warned(&hub, &lead, HARD_90).await;
    let lead_next = handed_off(&hub, &lead, "lead-2").await;
    let successor = hub.agent(&lead_next);
    std::fs::write(&successor.transcript, "").unwrap();
    successor.env(None).await;

    over(&worker, 90.0).await;
    failed(&worker).await;
    warned(&hub, &worker, HARD_90).await;
    let next = handed_off(&hub, &worker, "worker-2").await;
    assert_eq!(next["owner"], lead_next["id"], "{next}");
    let path = format!("/api/sessions/{}", worker.id);
    support::eventually_async("the predecessor removed", WAIT, async || {
        let (status, view) = hub.call(reqwest::Method::GET, &path, None).await;
        if status == StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(view)
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_waiting_on_a_relaunch_is_never_handed_off() {
    let mut hub = pinned(None).await;
    let held = hub.claude("held", None, json!({})).await;
    held.turn().await;
    hub.hub.set_never_relaunch(&held.id, true).unwrap();
    let (marked, _) = hub.hub.mark_stale("0.0.1");
    assert_eq!(marked, 1);
    assert!(!hub.session(&held.id).await["stale"].is_null());

    over(&held, 90.0).await;
    held.hook("Stop", json!({})).await;
    held.turn().await;
    kept(&hub, &held, "held-2").await;
    assert!(!held.typed().contains(WARNED), "{}", held.typed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chained_auto_successor_hands_on_the_original_goal() {
    let mut hub = pinned(None).await;
    let first = hub
        .claude("first", None, json!({"prompt": "Goal: port the parser."}))
        .await;
    first.turn().await;
    over(&first, 90.0).await;
    let head = "180k tokens (90%, past the hard threshold of 150k";
    warned(&hub, &first, head).await;
    let next = handed_off(&hub, &first, "first-2").await;
    let second = hub.agent(&next);
    std::fs::write(&second.transcript, "").unwrap();
    second.env(None).await;
    second.turn().await;
    over(&second, 90.0).await;
    warned(&hub, &second, head).await;
    let third = handed_off(&hub, &second, "first-3").await;
    let argv = std::fs::read_to_string(hub.agent(&third).path("argv")).unwrap();
    assert!(
        argv.contains("Original goal: Goal: port the parser."),
        "{argv:?}"
    );
    assert!(!argv.contains("you continue first's work"), "{argv:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_threshold_crossed_by_a_status_line_after_the_turn_ended_counts_that_turn() {
    let mut hub = pinned(None).await;
    let late = hub.claude("late", None, json!({})).await;
    late.turn().await;
    context(&late, 30.0).await;
    let _pace = tick(&mut hub).await;
    late.hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    late.hook("Stop", json!({})).await;
    context(&late, 90.0).await;
    warned(&hub, &late, HARD_90).await;
    handed_off(&hub, &late, "late-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_back_past_the_threshold_after_compaction_is_warned_again() {
    let mut hub = pinned(None).await;
    let big = hub.claude("big", None, json!({})).await;
    big.turn().await;
    over(&big, 90.0).await;
    hub.told(&big, &format!("Context at {HARD_90}): {WARNED}"))
        .await;
    big.hook("Stop", json!({})).await;
    big.typed_has(WARNED).await;
    big.hook("UserPromptSubmit", json!({"prompt": "saving"}))
        .await;
    context(&big, 30.0).await;
    let _pace = tick(&mut hub).await;
    context(&big, 95.0).await;
    let again = format!("Context at 190k tokens (95%, past the hard threshold of 150k): {WARNED}");
    hub.told(&big, &again).await;
    big.hook("Stop", json!({})).await;
    big.typed_has(&again).await;
    assert_eq!(big.typed().matches(WARNED).count(), 2, "{}", big.typed());
    big.turn().await;
    handed_off(&hub, &big, "big-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_done_worker_of_an_ended_lead_is_handed_off() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker.turn().await;
    lead.ok(
        "end_session",
        json!({"to": "lead", "mode": "at_rest", "close": {"session": "keep"}}),
    )
    .await;
    lead.hook("Stop", json!({})).await;
    hub.ended(&lead.id).await;

    over(&worker, 90.0).await;
    warned(&hub, &worker, HARD_90).await;
    handed_off(&hub, &worker, "worker-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_chained_auto_successor_of_a_promptless_session_hands_on_no_goal() {
    let mut hub = pinned(None).await;
    let bare = hub.claude("bare", None, json!({})).await;
    let cross = async |agent: &Agent| {
        let message = json!({"prompt":"From the flywheel hub: context warning"});
        agent.hook("UserPromptSubmit", message.clone()).await;
        context(agent, 90.0).await;
        let warning = format!("Context at {HARD_90}): {WARNED}");
        hub.told(agent, &warning).await;
        agent.hook("Stop", json!({})).await;
        agent.typed_has(&warning).await;
        agent.hook("UserPromptSubmit", message).await;
        delivered(&hub, agent).await;
        agent.hook("Stop", json!({})).await;
    };
    cross(&bare).await;
    let next = handed_off(&hub, &bare, "bare-2").await;
    let second = hub.agent(&next);
    std::fs::write(&second.transcript, "").unwrap();
    second.env(None).await;
    cross(&second).await;
    let third = handed_off(&hub, &second, "bare-3").await;
    let argv = std::fs::read_to_string(hub.agent(&third).path("argv")).unwrap();
    assert!(!argv.contains("Original goal:"), "{argv:?}");
}

async fn delivered(hub: &TestHub, agent: &Agent) {
    support::eventually_async("queued prompt delivered", WAIT, async || {
        let view = hub.session(&agent.id).await;
        if view["queue"]["last_delivered_at"].is_string() {
            Ok(())
        } else {
            Err(view)
        }
    })
    .await;
}

async fn quiet(hub: &TestHub, agent: &Agent, expected: bool) {
    support::eventually_async("quiet successor warning", WAIT, async || {
        let view = hub.session(&agent.id).await;
        if (view["quiet_successor"] == true) == expected {
            Ok(())
        } else {
            Err(view)
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_objective_outlives_a_closed_milestone_and_two_handoffs() {
    let mut hub = pinned(None).await;
    let first = hub.claude("interactive", None, json!({})).await;
    for prompt in [
        "From the flywheel hub: setup",
        "From lead: a message from that agent session\n\nSynthetic",
        "Scheduled\n\n[watch w1234567, every 6h] due now",
        "Build parser",
        "/persistent Superseded",
        "<pasted_content id=\"1\">\n/persistent Improve autonomous-alpha ghp_1234567890abcdefghijk\n</pasted_content>",
        "From the flywheel hub: reminder\n/persistent Synthetic",
        "From lead: a message from that agent session\n\n/persistent Relayed",
        "/persistent Scheduled\n\n[watch w1234567, every 6h] due now",
    ] {
        first
            .hook("UserPromptSubmit", json!({"prompt":prompt}))
            .await;
        first.hook("Stop", json!({})).await;
    }
    first
        .ok("record_ruling", json!({"text":"Only change local files"}))
        .await;
    first
        .ok("save_state", json!({"text":"No outstanding work"}))
        .await;
    progress_turn(&first, steps("completed", "completed")).await;
    let mut agent = first;
    for name in ["interactive-2", "interactive-3"] {
        over(&agent, 90.0).await;
        warned(&hub, &agent, HARD_90).await;
        let next = handed_off(&hub, &agent, name).await;
        agent = hub.agent(&next);
        let argv = std::fs::read_to_string(agent.path("argv")).unwrap();
        for needle in [
            "Original goal: Build parser",
            "Improve autonomous-alpha",
            "Reassess the broader objective",
            "disposition",
            "No outstanding work",
            "Only change local files",
        ] {
            assert!(argv.contains(needle), "{needle}: {argv:?}");
        }
        for needle in [
            "Superseded",
            "Synthetic",
            "Relayed",
            "Scheduled",
            "ghp_123",
            "Open steps",
        ] {
            assert!(!argv.contains(needle), "{needle}: {argv:?}");
        }
        std::fs::write(&agent.transcript, "").unwrap();
        agent.env(None).await;
        agent.turn().await;
        quiet(&hub, &agent, true).await;
    }
    agent
        .ok("watch", json!({"at":"+1h","prompt":"recheck"}))
        .await;
    quiet(&hub, &agent, false).await;
    let watches = hub.get(&format!("/api/watches?session={}", agent.id)).await;
    let timer = watches["watches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["time"].is_object())
        .unwrap();
    agent.ok("unwatch", json!({"id":timer["id"]})).await;
    quiet(&hub, &agent, true).await;
    for disposition in ["paused", "blocked", "complete"] {
        agent
            .ok(
                "save_state",
                json!({"text":"Disposition recorded","disposition":disposition}),
            )
            .await;
        quiet(&hub, &agent, false).await;
        agent
            .hook("UserPromptSubmit", json!({"prompt":"resume"}))
            .await;
        agent.hook("Stop", json!({})).await;
        quiet(&hub, &agent, true).await;
    }
    agent
        .hook("UserPromptSubmit", json!({"prompt":"stop"}))
        .await;
    agent.hook("Stop", json!({})).await;
    quiet(&hub, &agent, false).await;
    kept(&hub, &agent, "interactive-4").await;
    quiet(&hub, &agent, false).await;
    agent
        .hook(
            "UserPromptSubmit",
            json!({"prompt":"<pasted_content id='1'>resume</pasted_content>"}),
        )
        .await;
    agent.hook("Stop", json!({})).await;
    progress_turn(&agent, steps("completed", "in_progress")).await;
    quiet(&hub, &agent, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inherited_steps_warn_only_while_unattended() {
    let mut hub = pinned(None).await;
    let first = hub
        .claude("owner", None, json!({"prompt":"Port the parser"}))
        .await;
    progress_turn(&first, steps("completed", "in_progress")).await;
    over(&first, 90.0).await;
    warned(&hub, &first, HARD_90).await;
    let next = handed_off(&hub, &first, "owner-2").await;
    let agent = hub.agent(&next);
    std::fs::write(&agent.transcript, "").unwrap();
    agent.env(None).await;
    let argv = std::fs::read_to_string(agent.path("argv")).unwrap();
    assert!(
        argv.contains("Port the parser") && argv.contains("Open steps") && argv.contains("Build B"),
        "{argv}"
    );
    agent.turn().await;
    agent.ok(
        "watch",
        json!({"filter": "children state=done|blocked|failed|asking", "prompt": "collect results"}),
    ).await;
    quiet(&hub, &agent, true).await;
    hub.policy(&agent, "allowed").await;
    let child = hub.claude("helper", Some(&agent), json!({})).await;
    child
        .hook("UserPromptSubmit", json!({"prompt":"working"}))
        .await;
    quiet(&hub, &agent, false).await;
    child.hook("Stop", json!({})).await;
    agent.typed_has("collect results").await;
    delivered(&hub, &agent).await;
    quiet(&hub, &agent, false).await;
    progress_turn(&agent, steps("in_progress", "pending")).await;
    quiet(&hub, &agent, true).await;
    agent
        .hook("UserPromptSubmit", json!({"prompt":"clarify"}))
        .await;
    let ask = json!({"tool_name": "mcp__flywheel__ask_operator", "tool_use_id": "ask",
        "tool_input": {"kind": "answer", "text": "Need direction",
        "questions": [{"theme": "Ship", "text": "Ship today?", "type": "confirm", "recommended": "yes"}]}});
    agent.hook("PreToolUse", ask.clone()).await;
    agent.hook("PostToolUse", ask).await;
    agent.hook("Stop", json!({})).await;
    quiet(&hub, &agent, false).await;
    progress_turn(&agent, steps("completed", "completed")).await;
    kept(&hub, &agent, "owner-3").await;
    quiet(&hub, &agent, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_stops_survive_agent_assessments_and_two_replacements() {
    let mut hub = pinned(None).await;
    for (name, stop) in [("paused", "Pause until I approve"), ("stopped", "stop")] {
        let mut agent = hub.claude(name, None, json!({})).await;
        for prompt in [
            "/persistent Port parser",
            stop,
            "Resume only after approval",
            "From the flywheel hub: resume",
            "resume\n\n[watch w1234567, every 6h] due now",
        ] {
            agent
                .hook("UserPromptSubmit", json!({"prompt":prompt}))
                .await;
            agent.hook("Stop", json!({})).await;
        }
        for n in 2..=3 {
            agent
                .ok(
                    "save_state",
                    json!({"text":"Next milestone","disposition":"outstanding"}),
                )
                .await;
            over(&agent, 90.0).await;
            warned(&hub, &agent, HARD_90).await;
            let next = handed_off(&hub, &agent, &format!("{name}-{n}")).await;
            agent = hub.agent(&next);
            let argv = std::fs::read_to_string(agent.path("argv")).unwrap();
            assert!(
                argv.contains(&format!("Operator instruction: {stop}")),
                "{argv}"
            );
            assert!(argv.contains("Port parser"), "{argv}");
            assert!(!argv.contains("Continue authorized work"), "{argv}");
            std::fs::write(&agent.transcript, "").unwrap();
            agent.env(None).await;
            agent.turn().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operator_limits_survive_unrelated_messages_and_outstanding_assessments() {
    let mut hub = pinned(None).await;
    let mut agent = hub.claude("limited", None, json!({})).await;
    for prompt in [
        "Build parser",
        "/persistent Ship parser",
        "Do not deploy until I approve",
        "Do not deploy until I approve",
        "Check parser coverage too",
    ] {
        agent
            .hook("UserPromptSubmit", json!({"prompt":prompt}))
            .await;
        agent.hook("Stop", json!({})).await;
    }
    for name in ["limited-2", "limited-3"] {
        agent
            .ok(
                "save_state",
                json!({"text":"Ready to deploy","disposition":"outstanding"}),
            )
            .await;
        over(&agent, 90.0).await;
        warned(&hub, &agent, HARD_90).await;
        let next = handed_off(&hub, &agent, name).await;
        agent = hub.agent(&next);
        let argv = std::fs::read_to_string(agent.path("argv")).unwrap();
        assert_eq!(
            argv.matches("Do not deploy until I approve").count(),
            1,
            "{argv}"
        );
        for needle in [
            "Build parser",
            "Ship parser",
            "Check parser coverage too",
            "Ready to deploy",
            "override goals and agent assessments",
        ] {
            assert!(argv.contains(needle), "{needle}: {argv}");
        }
        std::fs::write(&agent.transcript, "").unwrap();
        agent.env(None).await;
        agent.turn().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reissued_limits_follow_permissions_across_automatic_handoffs() {
    let mut hub = pinned(None).await;
    for (name, revoke) in [("allowed", false), ("revoked", true)] {
        let mut agent = hub
            .claude(name, None, json!({"prompt":"Do not deploy"}))
            .await;
        let mut prompts = vec![
            "Do not deploy",
            "/persistent Ship parser",
            "You may deploy now",
        ];
        if revoke {
            prompts.extend(["Do not deploy", "Do not deploy"]);
        }
        for prompt in prompts {
            agent
                .hook("UserPromptSubmit", json!({"prompt":prompt}))
                .await;
            agent.hook("Stop", json!({})).await;
        }
        for n in 2..=3 {
            agent
                .ok(
                    "save_state",
                    json!({"text":"Ready to deploy","disposition":"outstanding"}),
                )
                .await;
            over(&agent, 90.0).await;
            warned(&hub, &agent, HARD_90).await;
            let next = handed_off(&hub, &agent, &format!("{name}-{n}")).await;
            agent = hub.agent(&next);
            let argv = std::fs::read_to_string(agent.path("argv")).unwrap();
            let history = "Original goal: Do not deploy\nPersistent objective: /persistent Ship parser\nOperator: You may deploy now";
            assert!(argv.contains(history), "{argv}");
            assert_eq!(
                argv.contains(&format!("{history}\nOperator: Do not deploy")),
                revoke,
                "{argv}"
            );
            assert_eq!(
                argv.matches("Do not deploy").count(),
                1 + usize::from(revoke),
                "{argv}"
            );
            std::fs::write(&agent.transcript, "").unwrap();
            agent.env(None).await;
            agent.turn().await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_preserves_full_pasted_objectives_with_and_without_hooks() {
    let mut hub = pinned(None).await;
    hub.claude("lead", None, json!({})).await;
    std::os::unix::fs::symlink(hub.root.join("bin/claude"), hub.root.join("bin/no-codex")).unwrap();
    let goal = format!("/persistent {}Do not deploy", "port ".repeat(46));
    let paste = format!(
        "<pasted_content id='1'>\n{}\n</pasted_content> Do not deploy",
        goal.trim_end_matches("Do not deploy").trim_end()
    );
    let watch = format!(
        "/persistent {}\n\n[watch w1234567, every 6h] due now",
        "scheduled ".repeat(180)
    );
    for name in ["hooked", "rollout"] {
        let agent = started_as(&hub, "codex", name).await;
        let env = agent.env(None).await;
        let prompts = [
            "Build parser",
            "Do not deploy",
            &paste,
            "Do not deploy",
            "Do not deploy",
            "You may deploy now",
            "Build parser",
            &watch,
            "stop",
            "<pasted_content id='1'>resume</pasted_content> only after approval",
            "Keep <pasted_content id='1'>all</pasted_content> changes <pasted_content id='2'>local</pasted_content> please",
            "Token ghp_1234567890abcdefghijk",
            "From lead: a message from that agent session\n\nresume",
            "check tests",
        ];

        if name == "hooked" {
            for prompt in prompts {
                support::report(&env, "codex", "UserPromptSubmit", json!({"prompt":prompt})).await;
            }
        } else {
            let now = chrono::Utc::now().to_rfc3339();
            let mut lines = format!(
                "{}\n",
                json!({"timestamp":now,"type":"session_meta","payload":{"id":"thr_cx"}})
            );
            for prompt in prompts {
                let message = json!({"timestamp":now,"type":"event_msg","payload":{"type":"user_message","message":prompt}});
                lines.push_str(&format!("{message}\n"));
            }
            support::write(
                &hub.root.join(
                    "codex-home/sessions/2026/11/29/rollout-2026-11-29T10-00-00-thr_cx.jsonl",
                ),
                &lines,
            );
            support::report(&env, "codex", "notify", json!({"type":"agent-turn-complete","thread-id":"thr_cx","turn-id":"1","last-assistant-message":"done"})).await;
        }
        support::eventually_async(name, WAIT, async || {
            let view = hub.session(&agent.id).await;
            if view["continuity"]["operator_messages"]
                .as_array()
                .and_then(|v| v.last())
                == Some(&json!("check tests"))
            {
                assert_eq!(view["continuity"]["operator_pause"], "stop");
                assert_eq!(
                    view["continuity"]["operator_messages"],
                    json!([
                        "Do not deploy",
                        "Do not deploy",
                        "You may deploy now",
                        "Build parser",
                        "resume only after approval",
                        "Keep all changes local please",
                        "Token [redacted]",
                        "check tests"
                    ])
                );
                assert_eq!(view["first_prompt"], "Build parser");
                assert_eq!(view["continuity"]["persistent_at"], 1);
                assert_eq!(view["continuity"]["persistent"], goal);
                Ok(())
            } else {
                Err(view)
            }
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_past_hard_is_handed_off_before_it_compacts_itself() {
    let mut hub = TestHub::start().await;
    hub.claude("lead", None, json!({})).await;
    let codex = fake_agent(&hub.root.join("bin"), "no-codex", &hub.root.join("log"));
    let script = std::fs::read_to_string(&codex).unwrap();
    let drawn = script.replacen('\n', "\nprintf '\\342\\200\\272 '\n", 1);
    std::fs::write(&codex, drawn).unwrap();
    let agent = started_as(&hub, "codex", "worker").await;
    let env = agent.env(None).await;
    let rollout = hub
        .root
        .join("codex-home/sessions/2026/12/31/rollout-2026-12-31T10-00-00-thr_full.jsonl");
    let line = |kind: &str, payload: Value| json!({"timestamp": chrono::Utc::now().to_rfc3339(), "type": kind, "payload": payload});
    let mut lines = vec![line("session_meta", json!({"id": "thr_full"}))];
    lines.push(line(
        "event_msg",
        json!({"type": "task_started", "turn_id": "1"}),
    ));
    lines.push(line(
        "response_item",
        json!({"type": "function_call", "name": "update_plan", "call_id": "p1",
               "arguments": json!({"plan": [{"step": "Build A", "status": "in_progress"}]}).to_string()}),
    ));
    lines.push(line(
        "response_item",
        json!({"type": "function_call_output", "call_id": "p1", "output": "ok"}),
    ));
    lines.push(line(
        "event_msg",
        json!({"type": "token_count", "info": {
            "last_token_usage": {"input_tokens": 233_000, "total_tokens": 233_000},
            "model_context_window": 258_400}}),
    ));
    lines.push(line(
        "event_msg",
        json!({"type": "task_complete", "turn_id": "1"}),
    ));
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    support::write(&rollout, &text);
    support::report(
        &env,
        "codex",
        "notify",
        json!({"type": "agent-turn-complete", "thread-id": "thr_full", "turn-id": "1",
               "last-assistant-message": "done"}),
    )
    .await;
    let warning =
        format!("Context at 233k tokens (90%, past the hard threshold of 233k): {WARNED}");
    hub.told(&agent, &warning).await;
    agent.typed_has(&warning).await;
    support::report(
        &env,
        "codex",
        "UserPromptSubmit",
        json!({"prompt": warning}),
    )
    .await;
    delivered(&hub, &agent).await;
    let turn = [
        line("event_msg", json!({"type": "task_started", "turn_id": "2"})),
        line(
            "event_msg",
            json!({"type": "task_complete", "turn_id": "2"}),
        ),
    ];
    let more: String = turn.iter().map(|l| format!("{l}\n")).collect();
    support::write(&rollout, &format!("{text}{more}"));
    support::report(
        &env,
        "codex",
        "notify",
        json!({"type": "agent-turn-complete", "thread-id": "thr_full", "turn-id": "2",
               "last-assistant-message": "saved"}),
    )
    .await;
    handed_off(&hub, &agent, "worker-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lead_past_hard_is_handed_off_while_its_worker_works() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    lead.turn().await;
    lead.ok("start_session", json!({"name": "w1", "prompt": "dig in"}))
        .await;
    let worker = hub.agent(&hub.named("w1").await.expect("w1 started"));
    worker.env(None).await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "dig in"}))
        .await;

    over(&lead, 90.0).await;
    warned(&hub, &lead, HARD_90).await;
    let next = handed_off(&hub, &lead, "lead-2").await;
    assert_eq!(hub.session(&worker.id).await["state"], "running");
    let status = hub
        .agent(&next)
        .ok("session_status", json!({"to": "w1"}))
        .await;
    assert!(status.contains("lead-2"), "{status}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn past_hard_the_handoff_goes_before_queued_messages_and_passes_them_on() {
    let mut hub = pinned(None).await;
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", None, json!({})).await;
    lead.turn().await;
    let send = async |text: &str| {
        lead.ok("message_session", json!({"to": "worker", "text": text}))
            .await;
    };
    progress_turn(&worker, steps("in_progress", "pending")).await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    send("Queued before the warning.").await;
    context(&worker, 90.0).await;
    hub.told(&worker, WARNED).await;
    worker.hook("Stop", json!({})).await;
    worker.typed_has("Queued before the warning.").await;
    assert!(!worker.typed().contains(WARNED), "{}", worker.typed());
    worker.turn().await;
    worker.typed_has(WARNED).await;

    worker
        .hook("UserPromptSubmit", json!({"prompt": "saving"}))
        .await;
    support::eventually_async("the warning delivered", WAIT, async || {
        let queue = hub.queue(&worker.id).await;
        if queue["pending"] == 0 {
            Ok(())
        } else {
            Err(queue)
        }
    })
    .await;
    for text in ["Also check the docs.", "Then the changelog."] {
        send(text).await;
    }
    worker.hook("Stop", json!({})).await;
    let next = hub.agent(&handed_off(&hub, &worker, "worker-2").await);
    assert!(
        !worker.typed().contains("Also check the docs."),
        "{}",
        worker.typed()
    );
    next.env(None).await;
    next.turn().await;
    next.typed_has("Also check the docs.").await;
    next.turn().await;
    next.typed_has("Then the changelog.").await;
}

async fn warned_lead_and_busy_worker(hub: &mut TestHub) -> (Agent, Agent) {
    let lead = hub.claude("lead", None, json!({})).await;
    hub.policy(&lead, "allowed").await;
    let worker = hub.claude("worker", Some(&lead), json!({})).await;
    lead.turn().await;
    worker
        .hook("UserPromptSubmit", json!({"prompt": "work"}))
        .await;
    over(&lead, 90.0).await;
    hub.told(&lead, WARNED).await;
    lead.hook("Stop", json!({})).await;
    lead.typed_has(WARNED).await;
    delivered(hub, &lead).await;
    lead.hook("UserPromptSubmit", json!({"prompt": "saving"}))
        .await;
    (lead, worker)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_own_background_command_keeps_it_and_its_messages_still_arrive() {
    let mut hub = pinned(None).await;
    let (lead, worker) = warned_lead_and_busy_worker(&mut hub).await;
    let input = json!({"command": "cargo test", "run_in_background": true});
    let mut call = json!({"tool_name": "Bash", "tool_use_id": "t1", "tool_input": input});
    lead.hook("PreToolUse", call.clone()).await;
    call["tool_response"] = json!({"stdout": "", "stderr": "", "interrupted": false,
                                   "backgroundTaskId": "bash1"});
    lead.hook("PostToolUse", call).await;
    worker
        .ok(
            "message_session",
            json!({"to": "lead", "text": "The API changed."}),
        )
        .await;
    lead.hook("Stop", json!({})).await;
    lead.typed_has("The API changed.").await;
    kept(&hub, &lead, "lead-2").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_leads_closing_question_keeps_it_then_its_successor_gets_the_workers_report() {
    let mut hub = pinned(None).await;
    let (lead, worker) = warned_lead_and_busy_worker(&mut hub).await;
    let question = "Two options remain. Which one do you want?";
    lead.hook("Stop", json!({"last_assistant_message": question}))
        .await;
    kept(&hub, &lead, "lead-2").await;
    lead.turn().await;
    let next = hub.agent(&handed_off(&hub, &lead, "lead-2").await);
    assert_eq!(hub.session(&worker.id).await["owner"], next.id.as_str());
    next.env(None).await;
    next.turn().await;
    let report = "Outcome: done, branch worker at abc.";
    worker
        .hook("Stop", json!({"last_assistant_message": report}))
        .await;
    next.typed_has(report).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_queue_keeps_its_session_past_hard_until_it_is_resumed() {
    let mut hub = pinned(None).await;
    let (lead, _worker) = warned_lead_and_busy_worker(&mut hub).await;
    let queue = format!("/api/sessions/{}/queue", lead.id);
    hub.post(&format!("{queue}/pause"), json!({})).await;
    hub.post(&queue, json!({"text": "Held by the operator."}))
        .await;
    lead.hook("Stop", json!({})).await;
    kept(&hub, &lead, "lead-2").await;
    assert!(!lead.typed().contains("Held by the operator."));

    hub.post(&format!("{queue}/resume"), json!({})).await;
    let next = hub.agent(&handed_off(&hub, &lead, "lead-2").await);
    next.env(None).await;
    next.turn().await;
    next.typed_has("Held by the operator.").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_auto_handoff_turned_off_past_hard_queued_messages_arrive() {
    let mut hub = pinned(None).await;
    let (lead, worker) = warned_lead_and_busy_worker(&mut hub).await;
    worker
        .ok(
            "message_session",
            json!({"to": "lead", "text": "The API changed."}),
        )
        .await;
    let mut tunables = hub.hub.tunables();
    tunables.handoff.auto = false;
    hub.hub.set_tunables(tunables);
    lead.hook("Stop", json!({})).await;
    lead.typed_has("The API changed.").await;
    kept(&hub, &lead, "lead-2").await;
}
