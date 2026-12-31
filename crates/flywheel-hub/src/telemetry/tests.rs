use super::event::AskKind;
use super::reduce::{WorkSource, WorkStatus};
use super::*;
use serde_json::json;

const HOST: &str = "0123456789abcdef0123456789abcdef";
const OTHER: &str = "fedcba9876543210fedcba9876543210";

fn open() -> (tempfile::TempDir, Telemetry) {
    let dir = tempfile::tempdir().unwrap();
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    (dir, telemetry)
}

fn hooks(telemetry: &Telemetry, session: &str, start: i64, events: &[(&str, serde_json::Value)]) {
    for (at, (event, payload)) in events.iter().enumerate() {
        telemetry.record(
            session,
            claude::hook(event, payload, start + at as i64 * 1000),
        );
    }
}

#[test]
fn a_tool_call_is_paired_by_its_id_with_duration_and_outcome() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s1",
        10_000,
        &[
            (
                "SessionStart",
                json!({"session_id": "conv", "model": "claude-x"}),
            ),
            (
                "UserPromptSubmit",
                json!({"prompt": "fix the failing test"}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "tu1", "tool_input": {"command": "cargo test"}}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": "Read", "tool_use_id": "tu2", "tool_input": {"file_path": "/r/a.rs"}}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "Read", "tool_use_id": "tu2", "duration_ms": 12}),
            ),
            (
                "PostToolUseFailure",
                json!({"tool_name": "Bash", "tool_use_id": "tu1", "duration_ms": 900, "error": "exit 101"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s1").unwrap();
    assert_eq!(snap.status, "working");
    assert_eq!(snap.turn_title.as_deref(), Some("fix the failing test"));
    assert_eq!((snap.tools, snap.tool_errors, snap.open_tools), (2, 1, 0));
    assert_eq!(snap.last_error.as_deref(), Some("Bash: exit 101"));
    assert_eq!(snap.model.as_deref(), Some("claude-x"));

    let events = telemetry.events(None, "s1", 0, 100, false).unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.what.kind()).collect();
    assert_eq!(
        kinds,
        [
            "session.started",
            "turn.started",
            "tool.started",
            "tool.started",
            "tool.finished",
            "tool.finished"
        ]
    );
    assert_eq!(
        events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
    assert!(events[2..].iter().all(|e| e.work.as_deref() == Some("t1")));
    let What::ToolFinished {
        id,
        outcome,
        duration_ms,
        ..
    } = &events[5].what
    else {
        panic!("{:?}", events[5]);
    };
    assert_eq!(
        (id.as_str(), *outcome, *duration_ms),
        ("tu1", Outcome::Error, Some(900))
    );
    let What::ToolStarted { summary, .. } = &events[2].what else {
        panic!();
    };
    assert_eq!(summary.as_deref(), Some("cargo test"));
}

#[test]
fn time_blocked_on_a_person_excludes_the_tools_own_run_time() {
    let (_dir, telemetry) = open();
    let bash =
        json!({"tool_name": "Bash", "tool_use_id": "tu1", "tool_input": {"command": "rm -rf x"}});
    telemetry.record(
        "s",
        claude::hook("UserPromptSubmit", &json!({"prompt": "clean"}), 0),
    );
    telemetry.record("s", claude::hook("PreToolUse", &bash, 1_000));
    telemetry.record("s", claude::hook("PermissionRequest", &bash, 1_100));
    let blocked = telemetry.snapshot("s").unwrap();
    assert_eq!(blocked.status, "blocked");
    assert_eq!(blocked.since, 1_100);
    assert_eq!(blocked.blocked_on, Some(WaitReason::Permission));
    assert_eq!(blocked.blocked_tool.as_deref(), Some("Bash"));
    telemetry.record(
        "s",
        claude::hook(
            "PostToolUse",
            &json!({"tool_name": "Bash", "tool_use_id": "tu1", "duration_ms": 5_000}),
            66_100,
        ),
    );
    let after = telemetry.snapshot("s").unwrap();
    assert_eq!(after.status, "working");
    assert_eq!(after.blocked_ms, 60_000);
    assert_eq!(after.waits, 1);
    telemetry.record("s", claude::hook("Stop", &json!({}), 70_000));
    assert_eq!(telemetry.snapshot("s").unwrap().status, "done");
    telemetry.record(
        "s",
        claude::hook("UserPromptSubmit", &json!({"prompt": "more"}), 100_000),
    );
    let again = telemetry.snapshot("s").unwrap();
    assert_eq!((again.blocked_ms, again.awaiting_ms), (60_000, 30_000));
    assert_eq!(again.turns, 2);
}

#[test]
fn subagents_hang_under_their_turn_and_own_their_calls() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "map the repo"})),
            (
                "PreToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "tuA", "tool_input":
                    {"description": "Map routes", "subagent_type": "Explore", "prompt": "..."}}),
            ),
            (
                "SubagentStart",
                json!({"agent_id": "ag1", "agent_type": "Explore"}),
            ),
            (
                "PreToolUse",
                json!({"agent_id": "ag1", "tool_name": "Grep", "tool_use_id": "tuG",
                    "tool_input": {"pattern": "route("}}),
            ),
            (
                "PostToolUse",
                json!({"agent_id": "ag1", "tool_name": "Grep", "tool_use_id": "tuG", "duration_ms": 30}),
            ),
        ],
    );
    let running = telemetry.snapshot("s").unwrap();
    assert_eq!((running.subagents_active, running.subagents_total), (1, 1));
    assert_eq!(
        running.turn_tools, 2,
        "the turn's own call and its subagent's"
    );
    hooks(
        &telemetry,
        "s",
        10_000,
        &[
            (
                "SubagentStop",
                json!({"agent_id": "ag1", "agent_type": "Explore"}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "tuA", "duration_ms": 9_000,
                    "tool_response": {"totalTokens": 4321}}),
            ),
            ("Stop", json!({})),
        ],
    );
    let detail = telemetry.detail(None, "s").unwrap();
    assert_eq!(detail.work.len(), 2);
    let (turn, sub) = (&detail.work[0], &detail.work[1]);
    assert_eq!(
        (turn.source, turn.status),
        (WorkSource::Turn, WorkStatus::Done)
    );
    assert_eq!(sub.source, WorkSource::Subagent);
    assert_eq!(sub.parent.as_deref(), Some("t1"));
    assert_eq!(sub.title, "Map routes");
    assert_eq!(sub.kind.as_deref(), Some("Explore"));
    assert_eq!(sub.agent.as_deref(), Some("ag1"));
    assert_eq!(
        (sub.status, sub.tools, sub.tokens),
        (WorkStatus::Done, 1, Some(4321))
    );
    assert_eq!(detail.snapshot.subagents_active, 0);
    let events = telemetry.events(None, "s", 0, 100, false).unwrap();
    let grep = events
        .iter()
        .find(|e| matches!(&e.what, What::ToolStarted { name, .. } if name == "Grep"))
        .unwrap();
    assert_eq!(grep.work.as_deref(), Some("a:tuA"));
    assert_eq!(grep.agent.as_deref(), Some("ag1"));
}

#[test]
fn a_declared_plan_is_diffed_and_its_calls_counted_on_the_active_item() {
    let (_dir, telemetry) = open();
    let plan = |items: serde_json::Value| json!({"tool_name": claude::PROGRESS_TOOL, "tool_use_id": "p", "tool_input": {"items": items}});
    telemetry.record(
        "s",
        claude::hook("UserPromptSubmit", &json!({"prompt": "ship it"}), 0),
    );
    telemetry.record(
        "s",
        claude::hook(
            "PreToolUse",
            &plan(json!([
                {"title": "Write the store", "status": "in_progress"},
                {"title": "Wire the route", "status": "pending"},
                {"title": "Docs", "status": "pending"},
            ])),
            1_000,
        ),
    );
    telemetry.record(
        "s",
        claude::hook(
            "PreToolUse",
            &json!({"tool_name": "Edit", "tool_use_id": "e1", "tool_input": {"file_path": "store.rs"}}),
            2_000,
        ),
    );
    let first = telemetry.snapshot("s").unwrap().plan.unwrap();
    assert_eq!((first.done, first.total, first.revision), (0, 3, 1));
    assert_eq!(first.current.as_deref(), Some("Write the store"));
    assert_eq!(first.source, "declared");
    telemetry.record(
        "s",
        claude::hook(
            "PreToolUse",
            &plan(json!([
                {"title": "Write the store", "status": "completed"},
                {"title": "Wire the route", "status": "in_progress"},
                {"title": "Load test", "status": "pending"},
            ])),
            3_000,
        ),
    );
    let detail = telemetry.detail(None, "s").unwrap();
    let declared = &detail.plans[0];
    assert_eq!(
        (declared.revision, declared.added, declared.dropped),
        (2, 1, 1)
    );
    let store = &declared.items[0];
    assert_eq!(store.status, ItemStatus::Done);
    assert_eq!((store.started, store.finished), (Some(1_000), Some(3_000)));
    assert_eq!(store.tools, 1);
    let progress = detail.snapshot.plan.unwrap();
    assert_eq!((progress.done, progress.total), (1, 3));
    assert_eq!(progress.current.as_deref(), Some("Wire the route"));
    telemetry.record(
        "s",
        claude::hook(
            "PreToolUse",
            &plan(json!([
                {"title": "Write the store", "status": "completed"},
                {"title": "Wire the route", "status": "completed"},
                {"title": "Load test", "status": "in_progress"},
            ])),
            4_000,
        ),
    );
    assert_eq!(telemetry.snapshot("s").unwrap().plan.unwrap().revision, 2);
    let edit = telemetry
        .events(None, "s", 0, 100, false)
        .unwrap()
        .into_iter()
        .find(|e| matches!(&e.what, What::ToolStarted { name, .. } if name == "Edit"))
        .unwrap();
    assert_eq!(edit.item.as_deref(), Some(store.id.as_str()));
}

#[test]
fn todo_and_task_tools_are_plans_too() {
    let (_dir, telemetry) = open();
    telemetry.record(
        "todo",
        claude::hook(
            "PreToolUse",
            &json!({"tool_name": "TodoWrite", "tool_use_id": "t", "tool_input": {"todos": [
                {"content": "A", "status": "completed", "activeForm": "Doing A"},
                {"content": "B", "status": "in_progress", "activeForm": "Doing B"}]}}),
            0,
        ),
    );
    let todo = telemetry.snapshot("todo").unwrap().plan.unwrap();
    assert_eq!(
        (todo.source.as_str(), todo.done, todo.total),
        ("todo", 1, 2)
    );

    hooks(
        &telemetry,
        "task",
        0,
        &[
            (
                "TaskCreated",
                json!({"task_id": "1", "task_subject": "Explore"}),
            ),
            (
                "TaskCreated",
                json!({"task_id": "2", "task_subject": "Implement"}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": "TaskUpdate", "tool_use_id": "u", "tool_input":
                    {"taskId": "1", "status": "in_progress"}}),
            ),
            (
                "TaskCompleted",
                json!({"task_id": "1", "task_subject": "Explore"}),
            ),
        ],
    );
    let task = telemetry.snapshot("task").unwrap().plan.unwrap();
    assert_eq!(
        (task.source.as_str(), task.done, task.total),
        ("task", 1, 2)
    );
    assert_eq!(task.current.as_deref(), Some("Implement"));
}

#[test]
fn the_status_line_gives_context_cost_and_rate_limits_once_per_change() {
    let (_dir, telemetry) = open();
    let line = json!({
        "session_id": "conv",
        "model": {"id": "claude-fable-5-2", "display_name": "Fable 5.2"},
        "cost": {"total_cost_usd": 1.25},
        "context_window": {"used_percentage": 42.5, "context_window_size": 200000,
            "total_input_tokens": 90000, "total_output_tokens": 4000},
        "rate_limits": {"five_hour": {"used_percentage": 12.0, "resets_at": 1900000000},
            "seven_day": {"used_percentage": 61.0, "resets_at": 1900500000}},
    });
    telemetry.record("s", claude::status_line(&line, 1_000));
    telemetry.record("s", claude::status_line(&line, 2_000));
    let snap = telemetry.snapshot("s").unwrap();
    let context = snap.context.unwrap();
    assert_eq!(
        (context.used, context.window, context.pct),
        (85_000, 200_000, 42.5)
    );
    assert!(context.exact);
    assert_eq!(snap.usage.unwrap().cost_usd, Some(1.25));
    assert_eq!(snap.rate.len(), 2);
    assert_eq!(snap.rate[1].window, "seven_day");
    assert_eq!(snap.rate[1].resets_at, Some(1_900_500_000));
    assert_eq!(telemetry.events(None, "s", 0, 100, false).unwrap().len(), 5);
    assert_eq!(
        claude::default_line(&line),
        "Fable 5.2 \u{b7} ctx 42% \u{b7} $1.25"
    );
}

#[test]
fn a_prompt_claude_code_submits_itself_is_named_not_shown() {
    let (_dir, telemetry) = open();
    telemetry.record(
        "s",
        claude::hook(
            "UserPromptSubmit",
            &json!({"prompt": "<task-notification>\n<task-id>a1</task-id>\n</task-notification>"}),
            0,
        ),
    );
    assert_eq!(
        telemetry.snapshot("s").unwrap().turn_title.as_deref(),
        Some("(a background task finished)")
    );
}

#[test]
fn a_second_notice_of_the_same_prompt_is_not_a_second_wait() {
    let (_dir, telemetry) = open();
    let bash = json!({"tool_name": "Bash", "tool_use_id": "t"});
    telemetry.record("s", claude::hook("PreToolUse", &bash, 0));
    telemetry.record("s", claude::hook("PermissionRequest", &bash, 10));
    telemetry.record(
        "s",
        claude::hook(
            "Notification",
            &json!({"notification_type": "permission_prompt"}),
            20,
        ),
    );
    let waits = telemetry
        .events(None, "s", 0, 100, false)
        .unwrap()
        .iter()
        .filter(|e| e.what.kind() == "wait.started")
        .count();
    assert_eq!(waits, 1);
    assert_eq!(telemetry.snapshot("s").unwrap().waits, 1);
}

#[test]
fn a_failed_turn_and_a_rate_limit_show_on_the_board() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "StopFailure",
                json!({"error": "rate_limit", "error_details": "429 Too Many Requests"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "failed");
    assert_eq!(snap.errors, 1);
    assert_eq!(snap.limited_at, Some(1_000));
    assert_eq!(
        snap.last_error.as_deref(),
        Some("rate_limit: 429 Too Many Requests")
    );
}

#[test]
fn a_codex_rollout_reads_as_the_same_events() {
    let (_dir, telemetry) = open();
    let lines = [
        json!({"timestamp": "2026-11-11T10:00:00.000Z", "type": "session_meta", "payload": {"id": "thread-1"}}),
        json!({"timestamp": "2026-11-11T10:00:01.000Z", "type": "event_msg", "payload":
            {"type": "task_started", "model_context_window": 258400}}),
        json!({"timestamp": "2026-11-11T10:00:01.100Z", "type": "event_msg", "payload":
            {"type": "item_completed", "item": {"type": "UserMessage", "content": [{"type": "text", "text": "tidy the docs"}]}}}),
        json!({"timestamp": "2026-11-11T10:00:01.200Z", "type": "turn_context", "payload": {"model": "gpt-6"}}),
        json!({"timestamp": "2026-11-11T10:00:02.000Z", "type": "response_item", "payload":
            {"type": "function_call", "name": "update_plan", "call_id": "c0",
             "arguments": "{\"explanation\":\"start\",\"plan\":[{\"step\":\"Read\",\"status\":\"in_progress\"},{\"step\":\"Edit\",\"status\":\"pending\"}]}"}}),
        json!({"timestamp": "2026-11-11T10:00:02.100Z", "type": "response_item", "payload":
            {"type": "function_call_output", "call_id": "c0", "output": "Plan updated"}}),
        json!({"timestamp": "2026-11-11T10:00:03.000Z", "type": "response_item", "payload":
            {"type": "function_call", "name": "shell", "call_id": "c1",
             "arguments": "{\"command\":[\"bash\",\"-lc\",\"make docs\"]}"}}),
        json!({"timestamp": "2026-11-11T10:00:05.500Z", "type": "response_item", "payload":
            {"type": "function_call_output", "call_id": "c1",
             "output": "{\"output\":\"boom\",\"metadata\":{\"exit_code\":2}}"}}),
        json!({"timestamp": "2026-11-11T10:00:06.000Z", "type": "event_msg", "payload": {"type": "token_count",
            "info": {"total_token_usage": {"input_tokens": 1000, "cached_input_tokens": 400, "output_tokens": 50},
                     "last_token_usage": {"input_tokens": 600}, "model_context_window": 258400},
            "rate_limits": {"primary": {"used_percent": 2.0, "window_minutes": 300, "resets_at": 1788813431},
                            "secondary": {"used_percent": 1.0, "window_minutes": 10080}}}}),
        json!({"timestamp": "2026-11-11T10:00:07.000Z", "type": "event_msg", "payload": {"type": "task_complete"}}),
    ];
    for line in &lines {
        assert!(codex::relevant(line.to_string().as_bytes()), "{line}");
        telemetry.record_log("cx", codex::line(line, 0));
    }
    let detail = telemetry.detail(None, "cx").unwrap();
    let snap = &detail.snapshot;
    assert_eq!(snap.harness.as_deref(), Some("codex"));
    assert_eq!(snap.conversation.as_deref(), Some("thread-1"));
    assert_eq!(snap.model.as_deref(), Some("gpt-6"));
    assert_eq!(snap.status, "done");
    assert_eq!(snap.turns, 1);
    assert_eq!(snap.turn_title.as_deref(), Some("tidy the docs"));
    assert_eq!((snap.tools, snap.tool_errors), (2, 1));
    assert_eq!(snap.context.as_ref().unwrap().used, 600);
    let usage = snap.usage.as_ref().unwrap();
    assert_eq!(
        (usage.input, usage.cache_read, usage.output),
        (600, 400, 50)
    );
    assert_eq!(snap.rate[0].window, "five_hour");
    assert_eq!(snap.rate[1].window, "seven_day");
    let plan = snap.plan.as_ref().unwrap();
    assert_eq!(
        (plan.source.as_str(), plan.done, plan.total),
        ("codex", 0, 2)
    );
    assert_eq!(detail.work[0].tool_ms, 100 + 2_500);
    let finished: Vec<_> = telemetry
        .events(None, "cx", 0, 100, false)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.what {
            What::ToolFinished { name, outcome, .. } => Some((name, outcome)),
            _ => None,
        })
        .collect();
    assert_eq!(
        finished,
        [
            ("update_plan".to_owned(), Outcome::Ok),
            ("shell".to_owned(), Outcome::Error)
        ]
    );
    let before = telemetry.events(None, "cx", 0, 100, false).unwrap().len();
    for line in &lines[..9] {
        telemetry.record_log("cx", codex::line(line, 0));
    }
    assert_eq!(
        telemetry.events(None, "cx", 0, 100, false).unwrap().len(),
        before
    );
}

#[test]
fn a_log_read_after_a_hub_event_counts_but_older_history_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let hub_does = |ts: i64, what: What| telemetry.record("cx", vec![Draft::new(ts, what)]);
    let hub_event = |ts: i64| {
        let what = What::Hub {
            event: "status".to_owned(),
            data: json!({}),
        };
        hub_does(ts, what);
    };
    let start = now_ms() - 60_000;
    hub_event(start);
    hub_does(
        start + 5,
        What::QueueCancelled {
            by: "operator".to_owned(),
            items: 1,
        },
    );
    let reading = |ts: i64, used: u64| {
        let what = What::ContextUsage {
            used,
            window: 258_400,
            exact: true,
        };
        telemetry.record_log("cx", vec![Draft::new(ts, what)]);
        let context = telemetry.snapshot("cx").unwrap().context;
        context.map(|c| c.used)
    };
    assert_eq!(reading(start - 1, 9), None, "a resumed thread's history");
    assert_eq!(reading(start + 1, 10), Some(10), "the hub acted first");
    hub_event(start + 50);
    assert_eq!(reading(start + 10, 100), Some(100));
    hub_event(start + 90);
    assert_eq!(reading(start + 9, 50), Some(100), "read before");
    assert_eq!(reading(start + 60, 200), Some(200));

    let by = "operator".to_owned();
    let actions = [
        What::OwnerChanged {
            from: None,
            to: by.clone(),
            by: by.clone(),
        },
        What::EndRequested {
            by,
            mode: "at_rest".to_owned(),
            dropped: 0,
            target: None,
        },
        What::Relaunched {
            why: "update".to_owned(),
            error: None,
        },
    ];
    for (n, what) in (1i64..).zip(actions) {
        let at = start + 1_000 * n;
        hub_does(at + 50, what);
        let turn = |ts: i64, what: What| telemetry.record_log("cx", vec![Draft::new(ts, what)]);
        turn(
            at,
            What::TurnStarted {
                title: "work".to_owned(),
                relayed: false,
                from: None,
                fyi: false,
            },
        );
        let used = 1_000 * n.unsigned_abs();
        assert_eq!(reading(at + 10, used), Some(used));
        turn(
            at + 20,
            What::TurnFinished {
                ending: None,
                quiet_for: None,
            },
        );
        let snap = telemetry.snapshot("cx").unwrap();
        assert_eq!((snap.status.as_str(), i64::from(snap.turns)), ("done", n));
    }
}

#[test]
fn state_survives_a_restart_and_the_log_continues_its_numbering() {
    let dir = tempfile::tempdir().unwrap();
    let start = now_ms() - 60_000;
    {
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        hooks(
            &telemetry,
            "s",
            start,
            &[
                ("UserPromptSubmit", json!({"prompt": "one"})),
                (
                    "PreToolUse",
                    json!({"tool_name": "Bash", "tool_use_id": "tu1", "tool_input": {"command": "sleep 9"}}),
                ),
            ],
        );
        telemetry.stop();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    assert!(telemetry.snapshot("s").is_none(), "not in memory yet");
    let saved = telemetry.detail(None, "s").unwrap();
    assert_eq!(saved.snapshot.open_tools, 1);
    telemetry.record(
        "s",
        claude::hook(
            "PostToolUse",
            &json!({"tool_name": "Bash", "tool_use_id": "tu1", "duration_ms": 9_000}),
            start + 9_500,
        ),
    );
    let events = telemetry.events(None, "s", 0, 100, false).unwrap();
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(telemetry.snapshot("s").unwrap().open_tools, 0);
    let newest = telemetry.events(None, "s", 0, 2, true).unwrap();
    assert_eq!(newest.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 3]);
    assert_eq!(telemetry.events(None, "s", 2, 100, false).unwrap().len(), 1);
}

#[test]
fn a_collector_takes_batches_once_and_folds_the_same_state() {
    let (_edge_dir, edge) = open();
    hooks(
        &edge,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "build"})),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "tu1", "tool_input": {"command": "make"}}),
            ),
            ("PermissionRequest", json!({"tool_name": "Bash"})),
        ],
    );
    let batch: Vec<Event> = edge
        .outbox("upstream:c", 100)
        .unwrap()
        .into_iter()
        .map(|(_, event)| event)
        .collect();
    assert_eq!(batch.len(), 3);

    let dir = tempfile::tempdir().unwrap();
    let collector = Telemetry::open(dir.path(), OTHER).unwrap();
    let wire = forward::encode(&batch).unwrap();
    let received = forward::decode(&wire, true, 1 << 20).unwrap();
    assert_eq!(collector.ingest(received.clone()).unwrap(), 3);
    assert_eq!(
        collector.ingest(received).unwrap(),
        0,
        "a repeat is ignored"
    );
    assert_eq!(
        collector.detail(Some(HOST), "s").unwrap().snapshot,
        edge.snapshot("s").unwrap(),
        "the collector's board is the edge's"
    );
    assert_eq!(edge.outbox("upstream:c", 100).unwrap().len(), 3);
    let last = edge.outbox("upstream:c", 100).unwrap().last().unwrap().0;
    edge.advance("upstream:c", last).unwrap();
    assert!(edge.outbox("upstream:c", 100).unwrap().is_empty());
    assert!(collector.outbox("upstream:x", 100).unwrap().is_empty());
    let mut forged = batch[0].clone();
    forged.host = OTHER.to_owned();
    assert!(collector.ingest(vec![forged.clone()]).is_err());
    forged.host = "nope".to_owned();
    assert!(collector.ingest(vec![forged]).is_err());
}

#[test]
fn the_fleet_lists_what_needs_a_person_first_and_counts_by_status() {
    let dir = tempfile::tempdir().unwrap();
    let collector = Telemetry::open(dir.path(), OTHER).unwrap();
    let mut events = Vec::new();
    let mut push = |host: &str, session: &str, seq: u64, ts: i64, what: What| {
        events.push(Event {
            moved: None,
            host: host.to_owned(),
            session: session.to_owned(),
            seq,
            ts,
            agent: None,
            work: None,
            item: None,
            what,
        });
    };
    let turn = || What::TurnStarted {
        title: "work".to_owned(),
        relayed: false,
        from: None,
        fyi: false,
    };
    let h2 = "a".repeat(32);
    push(HOST, "working", 1, 1_000, turn());
    push(HOST, "done", 1, 2_000, turn());
    push(
        HOST,
        "done",
        2,
        3_000,
        What::TurnFinished {
            ending: None,
            quiet_for: None,
        },
    );
    push(&h2, "blocked", 1, 500, turn());
    push(
        &h2,
        "blocked",
        2,
        600,
        What::WaitStarted {
            reason: WaitReason::Question,
            tool: None,
        },
    );
    push(
        &h2,
        "blocked",
        3,
        700,
        What::Usage {
            input: 10,
            output: 5,
            cache_read: 0,
            cache_write: 0,
            cost_usd: Some(2.5),
        },
    );
    collector.ingest(events).unwrap();
    let all = collector
        .fleet(&FleetQuery {
            limit: 50,
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(
        all.sessions
            .iter()
            .map(|s| s.session.as_str())
            .collect::<Vec<_>>(),
        ["blocked", "working", "done"]
    );
    assert_eq!((all.total, all.hosts), (3, 2));
    let blocked = all.counts.iter().find(|c| c.status == "blocked").unwrap();
    assert_eq!((blocked.sessions, blocked.cost_usd), (1, 2.5));
    let filtered = collector
        .fleet(&FleetQuery {
            statuses: vec!["working".to_owned(), "done".to_owned()],
            host: Some(HOST.to_owned()),
            limit: 1,
            offset: 1,
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(filtered.total, 2);
    assert_eq!(filtered.sessions.len(), 1);
    assert_eq!(filtered.sessions[0].session, "done");
    let recent = collector
        .fleet(&FleetQuery {
            active_since: Some(900),
            limit: 50,
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(recent.total, 2);
}

#[test]
fn changed_sessions_are_announced_once_per_flush() {
    let (_dir, telemetry) = open();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    telemetry.on_change(move |snapshot| sink.lock().unwrap().push(snapshot.session));
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "a"})),
            ("Stop", json!({})),
            ("UserPromptSubmit", json!({"prompt": "b"})),
        ],
    );
    telemetry.flush();
    telemetry.flush();
    assert_eq!(*seen.lock().unwrap(), ["s"]);
}

#[test]
fn every_kind_is_listed_and_round_trips_through_the_store() {
    let whats = [
        What::SessionStarted {
            harness: "claude".into(),
            source: None,
            conversation: None,
            model: None,
            label: None,
            dir: None,
            links: None,
        },
        What::Continued {
            successor: "s2".into(),
        },
        What::EndRequested {
            by: "s1".into(),
            mode: "graceful".into(),
            dropped: 2,
            target: Some("s3".into()),
        },
        What::EndCancelled {
            why: "the operator called it off".into(),
            target: None,
        },
        What::Ended {
            by: "operator".into(),
            killed: vec!["7 npm run dev".into()],
            dirty: Some("/wt has 1 untracked file".into()),
            successor: Some("s2".into()),
            target: None,
        },
        What::Replaced {
            successor: "s2".into(),
        },
        What::OwnerChanged {
            from: Some("s1".into()),
            to: "s2".into(),
            by: "s1".into(),
        },
        What::Relaunched {
            why: "after the hub upgrade from flywheel 0.1.0".into(),
            error: None,
        },
        What::QueueCancelled {
            by: "s1".into(),
            items: 2,
        },
        What::SessionFinished {
            reason: None,
            by: None,
        },
        What::TurnStarted {
            title: "t".into(),
            relayed: false,
            from: None,
            fyi: false,
        },
        What::TurnFinished {
            ending: None,
            quiet_for: None,
        },
        What::TurnFailed {
            error: "e".into(),
            detail: None,
        },
        What::ToolStarted {
            id: "i".into(),
            name: "n".into(),
            summary: None,
            subagent: None,
        },
        What::ToolFinished {
            summary: None,
            id: "i".into(),
            name: "n".into(),
            outcome: Outcome::Denied,
            duration_ms: None,
            error: None,
            tokens: None,
        },
        What::Asked {
            kind: AskKind::Decide,
            text: "pick".into(),
            command: None,
            options: vec!["a".into()],
            questions: Vec::new(),
            prompt: None,
            hold: None,
            cause: None,
            recommendation: None,
            context: None,
            about: None,
            dialog: false,
            live: false,
        },
        What::WaitStarted {
            reason: WaitReason::Permission,
            tool: None,
        },
        What::SubagentStarted {
            id: "a".into(),
            kind: None,
        },
        What::SubagentFinished {
            id: "a".into(),
            stopped: false,
        },
        What::BackgroundStarted {
            task: "b1".into(),
            tool: "Bash".into(),
            summary: Some("cargo test &".into()),
            timeout_ms: None,
        },
        What::BackgroundFinished {
            task: "b1".into(),
            status: "completed".into(),
            queued: true,
        },
        What::PlanSet {
            source: "todo".into(),
            items: vec![],
            note: None,
        },
        What::PlanItem {
            source: "task".into(),
            id: "1".into(),
            title: None,
            status: None,
        },
        What::ContextUsage {
            used: 1,
            window: 2,
            exact: false,
        },
        What::Usage {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            cost_usd: None,
        },
        What::RateLimit {
            window: "five_hour".into(),
            used_pct: 1.0,
            resets_at: None,
        },
        What::RateLimited { detail: None },
        What::Compact {
            phase: "pre".into(),
            trigger: None,
        },
        What::LabelsChanged {
            set: [("team".to_owned(), Some("web".to_owned()))].into(),
            before: [("team".to_owned(), None)].into(),
        },
        What::Hub {
            event: "review.merged".into(),
            data: json!({"branch": "x"}),
        },
    ];
    let kinds: Vec<&str> = whats.iter().map(What::kind).collect();
    assert_eq!(kinds, event::KINDS);
    for what in whats {
        assert_eq!(
            What::from_parts(what.kind(), what.body()).as_ref(),
            Some(&what)
        );
    }
}

fn labels_changed(set: &[(&str, Option<&str>)], ts: i64) -> Draft {
    Draft::new(
        ts,
        What::LabelsChanged {
            set: set
                .iter()
                .map(|(k, v)| ((*k).to_owned(), v.map(str::to_owned)))
                .collect(),
            before: Default::default(),
        },
    )
}

#[test]
fn labels_filter_the_fleet_and_a_session_only_labelled_is_not_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let t = now_ms();
    for (session, team) in [("a", "web"), ("b", "api"), ("c", "web")] {
        telemetry.record(
            session,
            vec![labels_changed(&[("team", Some(team))], t + 1_000)],
        );
        telemetry.record(
            session,
            claude::hook("UserPromptSubmit", &json!({"prompt": "go"}), t + 2_000),
        );
    }
    telemetry.record("c", claude::hook("Stop", &json!({}), t + 3_000));
    telemetry.record(
        "shell",
        vec![labels_changed(&[("team", Some("web"))], t + 1_000)],
    );
    let page = |terms: &[&str]| {
        let page = telemetry
            .fleet(&FleetQuery {
                labels: crate::labels::parse_terms(terms).unwrap(),
                limit: 100,
                ..FleetQuery::default()
            })
            .unwrap();
        let mut ids: Vec<String> = page.sessions.iter().map(|s| s.session.clone()).collect();
        ids.sort();
        (ids, page.total)
    };
    assert_eq!(page(&[]), (vec!["a".into(), "b".into(), "c".into()], 3));
    assert_eq!(page(&["team=web"]), (vec!["a".into(), "c".into()], 2));
    assert_eq!(page(&["team=web", "fw.state=done"]), (vec!["c".into()], 1));
    assert_eq!(page(&["team=api|web", "fw.state=working"]).1, 2);
    assert_eq!(page(&["missing"]).1, 0);
    telemetry.record("a", vec![labels_changed(&[("team", None)], t + 4_000)]);
    assert_eq!(page(&["team"]), (vec!["b".into(), "c".into()], 2));
    telemetry.flush();
    assert_eq!(
        telemetry
            .snapshot("c")
            .unwrap()
            .labels
            .get("team")
            .map(String::as_str),
        Some("web")
    );
    drop(telemetry);
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    telemetry.record(
        "shell",
        vec![labels_changed(&[("area", Some("db"))], t + 5_000)],
    );
    let events = telemetry.events(None, "shell", 0, 10, false).unwrap();
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2]);
    let page = telemetry
        .fleet(&FleetQuery {
            limit: 100,
            ..FleetQuery::default()
        })
        .unwrap();
    assert!(page.sessions.iter().all(|s| s.session != "shell"));
}

fn hub_event(event: &str, data: serde_json::Value, ts: i64) -> Draft {
    Draft::new(
        ts,
        What::Hub {
            event: event.into(),
            data,
        },
    )
}

#[test]
fn hub_events_never_take_a_telemetry_kind() {
    for event in crate::plugins::EVENTS {
        assert!(!event::KINDS.contains(event), "{event}");
    }
}

#[test]
fn the_log_reads_every_kind_by_cursor_and_filter() {
    use super::log::{Cursor, LogQuery};
    let dir = tempfile::tempdir().unwrap();
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let t = now_ms();
    let epoch = telemetry.log_epoch().unwrap();
    let start = telemetry.log_head().unwrap();
    assert_eq!(start.epoch, epoch);
    for (session, team) in [("a", "web"), ("b", "api")] {
        telemetry.record(session, vec![labels_changed(&[("team", Some(team))], t)]);
        telemetry.record(
            session,
            claude::hook("UserPromptSubmit", &json!({"prompt": "go"}), t + 1),
        );
    }
    telemetry.record("a", claude::hook("Stop", &json!({}), t + 2));
    telemetry.record(
        "b",
        vec![hub_event("review.merged", json!({"branch": "b1"}), t + 3)],
    );
    telemetry.record(
        HUB_SCOPE,
        vec![hub_event("decision.made", json!({"kind": "gate"}), t + 4)],
    );
    let read = |query: LogQuery| telemetry.log(&query).unwrap();
    let all = read(LogQuery {
        after: Some(start.at),
        limit: 100,
        ..LogQuery::default()
    });
    let kinds: Vec<&str> = all.events.iter().map(|e| e.kind.as_str()).collect();
    assert!(
        kinds.contains(&"review.merged") && kinds.contains(&"decision.made"),
        "{kinds:?}"
    );
    assert!(!all.more);
    assert_eq!(all.cursor, telemetry.log_head().unwrap().encode());
    let moves = read(LogQuery {
        after: Some(start.at),
        states: vec!["done".into(), "working".into()],
        limit: 100,
        ..LogQuery::default()
    });
    let moved: Vec<(&str, &str)> = moves
        .events
        .iter()
        .map(|e| (e.session.as_str(), e.state.as_deref().unwrap()))
        .collect();
    assert_eq!(moved, [("a", "working"), ("b", "working"), ("a", "done")]);
    let review = read(LogQuery {
        after: Some(start.at),
        kinds: vec!["review".into()],
        limit: 10,
        ..LogQuery::default()
    });
    assert_eq!(review.events.len(), 1);
    assert_eq!(review.events[0].body["branch"], "b1");
    let web = read(LogQuery {
        after: Some(start.at),
        labels: crate::labels::parse_terms(&["team=web"]).unwrap(),
        limit: 100,
        ..LogQuery::default()
    });
    assert!(
        web.events.iter().all(|e| e.session == "a"),
        "{:?}",
        web.events
    );
    let done = read(LogQuery {
        after: Some(start.at),
        labels: crate::labels::parse_terms(&["fw.state=done"]).unwrap(),
        limit: 100,
        ..LogQuery::default()
    });
    assert_eq!(done.events.len(), 1);
    let mut cursor = start.at;
    let mut seen = 0;
    loop {
        let page = read(LogQuery {
            after: Some(cursor),
            limit: 1,
            ..LogQuery::default()
        });
        seen += page.events.len();
        cursor = Cursor::parse(&page.cursor, epoch).unwrap().at;
        if !page.more {
            break;
        }
    }
    assert_eq!(seen, all.events.len());
    let newest = read(LogQuery {
        limit: 2,
        ..LogQuery::default()
    });
    assert_eq!(newest.events.len(), 2);
    assert_eq!(newest.events[1].kind, "decision.made");
    let mark = telemetry.log_head().unwrap().at;
    telemetry.record(
        "a",
        vec![Draft::new(
            t + 5,
            What::LabelsChanged {
                set: [("team".to_owned(), Some("api".to_owned()))].into(),
                before: [("team".to_owned(), Some("web".to_owned()))].into(),
            },
        )],
    );
    let left = read(LogQuery {
        after: Some(mark),
        labels: crate::labels::parse_terms(&["team=web"]).unwrap(),
        limit: 10,
        ..LogQuery::default()
    });
    assert_eq!(
        left.events.len(),
        1,
        "the change that took a out of team web"
    );
    let own = telemetry.events(None, "b", 0, 100, false).unwrap();
    assert!(own.iter().all(|e| !matches!(e.what, What::Hub { .. })));
    let fleet = telemetry
        .fleet(&FleetQuery {
            limit: 100,
            ..FleetQuery::default()
        })
        .unwrap();
    assert!(fleet.sessions.iter().all(|s| s.session != HUB_SCOPE));
    let (since, _) = telemetry.sessions_since(mark, 1000).unwrap().unwrap();
    assert_eq!(since, ["a"]);
    assert!(telemetry.sessions_since(start.at, 2).unwrap().is_none());
}

#[test]
fn every_status_move_is_told_at_once_not_at_the_flush() {
    let dir = tempfile::tempdir().unwrap();
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = told.clone();
    telemetry.on_move(move |session| sink.lock().unwrap().push(session.to_owned()));
    let t = now_ms();
    telemetry.record(
        "s",
        claude::hook("UserPromptSubmit", &json!({"prompt": "go"}), t),
    );
    telemetry.record("s", claude::hook("Stop", &json!({}), t + 1));
    let sub = json!({"tool_name": "Read", "tool_use_id": "u1", "agent_id": "ag1"});
    telemetry.record("s", claude::hook("PreToolUse", &json!({"tool_name": "Task", "tool_use_id": "t1", "tool_input": {"description": "look"}}), t + 2));
    let before = told.lock().unwrap().len();
    telemetry.record("s", claude::hook("PostToolUse", &sub, t + 3));
    telemetry.record(
        "s",
        claude::hook("SubagentStop", &json!({"agent_id": "ag1"}), t + 4),
    );
    assert!(before >= 2, "working, done: {:?}", told.lock().unwrap());
    assert!(told.lock().unwrap().iter().all(|s| s == "s"));
    let n = told.lock().unwrap().len();
    telemetry.record("s", vec![labels_changed(&[("team", Some("web"))], t + 5)]);
    assert_eq!(told.lock().unwrap().len(), n);
}

#[test]
fn ten_thousand_sessions_on_a_hundred_hosts_fold_and_list() {
    const HOSTS: usize = 100;
    const PER_HOST: usize = 100;
    let dir = tempfile::tempdir().unwrap();
    let collector = Telemetry::open(dir.path(), OTHER).unwrap();
    let start = now_ms() - 60_000;
    let event = |host: usize, session: usize, seq: u64, what: What| Event {
        moved: None,
        host: format!("{host:032x}"),
        session: format!("s{session}"),
        seq,
        ts: start + seq as i64 * 1000,
        agent: None,
        work: None,
        item: None,
        what,
    };
    let mut events = Vec::new();
    for round in 0..9u64 {
        for host in 0..HOSTS {
            for session in 0..PER_HOST {
                let n = host * PER_HOST + session;
                let call = format!("c{}", (round.max(1) - 1) / 2);
                let what = match round {
                    0 => What::TurnStarted {
                        title: format!("task {n}"),
                        relayed: false,
                        from: None,
                        fyi: false,
                    },
                    1 | 3 | 5 => What::ToolStarted {
                        id: call,
                        name: "Bash".to_owned(),
                        summary: Some("cargo test".to_owned()),
                        subagent: None,
                    },
                    2 | 4 | 6 => What::ToolFinished {
                        summary: None,
                        id: call,
                        name: "Bash".to_owned(),
                        outcome: Outcome::Ok,
                        duration_ms: Some(900),
                        error: None,
                        tokens: None,
                    },
                    7 => What::Usage {
                        input: 1000,
                        output: 100,
                        cache_read: 0,
                        cache_write: 0,
                        cost_usd: Some(0.01),
                    },
                    _ if n.is_multiple_of(10) => What::WaitStarted {
                        reason: WaitReason::Question,
                        tool: None,
                    },
                    _ if n % 10 == 1 => What::TurnFinished {
                        ending: None,
                        quiet_for: None,
                    },
                    _ => continue,
                };
                events.push(event(host, session, round + 1, what));
            }
        }
    }
    let total = events.len();
    let began = std::time::Instant::now();
    let mut accepted = 0;
    for batch in events.chunks(forward::BATCH_EVENTS) {
        accepted += collector.ingest(batch.to_vec()).unwrap();
    }
    let ingested = began.elapsed();
    assert_eq!(accepted, total);
    let began = std::time::Instant::now();
    let page = collector
        .fleet(&FleetQuery {
            limit: 200,
            ..FleetQuery::default()
        })
        .unwrap();
    let first_page = began.elapsed();
    let began = std::time::Instant::now();
    let again = collector
        .fleet(&FleetQuery {
            limit: 200,
            offset: 5000,
            ..FleetQuery::default()
        })
        .unwrap();
    let later_page = began.elapsed();
    eprintln!(
        "telemetry scale: {total} events for {} sessions ingested in {ingested:?} \
         ({:.0} events/s); first board page (commit included) {first_page:?}; a later page {later_page:?}",
        HOSTS * PER_HOST,
        total as f64 / ingested.as_secs_f64()
    );
    assert_eq!((page.total, page.hosts), (10_000, 100));
    let count = |status: &str| {
        page.counts
            .iter()
            .find(|c| c.status == status)
            .map_or(0, |c| c.sessions)
    };
    assert_eq!(
        (count("blocked"), count("done"), count("working")),
        (1000, 1000, 8000)
    );
    assert_eq!(page.sessions.len(), 200);
    assert!(page.sessions.iter().all(|s| s.status == "blocked"));
    assert!(
        page.sessions
            .iter()
            .all(|s| s.tools == 3 && s.open_tools == 0)
    );
    assert_eq!(again.sessions.len(), 200);
    assert!(again.sessions.iter().all(|s| s.status == "working"));
    assert_eq!(
        collector
            .ingest(events[..forward::BATCH_EVENTS].to_vec())
            .unwrap(),
        0
    );
    let one = collector
        .events(Some(&format!("{:032x}", 42)), "s7", 0, 100, false)
        .unwrap();
    assert_eq!(one.len(), 8);
}

#[test]
fn a_new_session_arriving_as_one_large_batch_is_on_the_board_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let collector = Telemetry::open(dir.path(), OTHER).unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    collector.on_change(move |snapshot| sink.lock().unwrap().push(snapshot.seq));
    let start = now_ms() - 1_000_000;
    let events: Vec<Event> = (1..=924u64)
        .map(|seq| Event {
            moved: None,
            host: HOST.to_owned(),
            session: "big".to_owned(),
            seq,
            ts: start + seq as i64,
            agent: None,
            work: None,
            item: None,
            what: if seq == 1 {
                What::TurnStarted {
                    title: "long".to_owned(),
                    relayed: false,
                    from: None,
                    fyi: false,
                }
            } else if seq == 500 {
                What::Compact {
                    phase: "pre".to_owned(),
                    trigger: Some("auto".to_owned()),
                }
            } else if seq.is_multiple_of(2) {
                What::ToolStarted {
                    id: format!("c{seq}"),
                    name: "Read".to_owned(),
                    summary: None,
                    subagent: None,
                }
            } else {
                What::ToolFinished {
                    summary: None,
                    id: format!("c{}", seq - 1),
                    name: "Read".to_owned(),
                    outcome: Outcome::Ok,
                    duration_ms: Some(1),
                    error: None,
                    tokens: None,
                }
            },
        })
        .collect();
    assert_eq!(collector.ingest(events).unwrap(), 924);
    let page = collector
        .fleet(&FleetQuery {
            limit: 10,
            active_since: Some(now_ms() - 3_600_000),
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(page.total, 1);
    assert_eq!(page.sessions[0].seq, 924);
    assert_eq!(page.sessions[0].compactions, 1);
    assert_eq!(*seen.lock().unwrap(), [924], "announced once, whole");
    let compact = collector
        .events(Some(HOST), "big", 499, 1, false)
        .unwrap()
        .remove(0);
    assert_eq!(compact.what.kind(), "compact");
    assert_eq!(compact.work.as_deref(), Some("t1"));
}

#[test]
fn a_turn_that_ends_on_a_question_is_asking_until_the_next_prompt() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "remove the board"})),
            (
                "Stop",
                json!({"last_assistant_message": "Removed it.\n\nShould I delete the mockup branch too?"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "asking");
    assert_eq!(snap.since, 1_000);
    let ask = snap.ask.unwrap();
    assert_eq!(ask.kind, AskKind::Answer);
    assert_eq!(ask.source, "inferred");
    assert_eq!(ask.text, "Should I delete the mockup branch too?");
    let events = telemetry.events(None, "s", 0, 10, false).unwrap();
    assert!(matches!(
        &events[1].what,
        What::TurnFinished { ending: Some(e), .. } if e.ends_with("branch too?")
    ));
    hooks(
        &telemetry,
        "s",
        5_000,
        &[("UserPromptSubmit", json!({"prompt": "yes"}))],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.ask), ("working", None));
    hooks(
        &telemetry,
        "s",
        6_000,
        &[(
            "Stop",
            json!({"last_assistant_message": "Deleted. Nothing else is pending."}),
        )],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "done");
}

#[test]
fn a_declared_ask_holds_once_its_turn_ends() {
    let (_dir, telemetry) = open();
    let ask = |agent: Option<&str>, kind: &str, text: &str| {
        let mut payload = json!({"tool_name": claude::ASK_TOOL, "tool_use_id": format!("a-{text}"),
            "tool_input": {"kind": kind, "text": text, "command": "sudo systemctl restart rh-relay",
                           "options": ["keep", "drop"]}});
        if let Some(agent) = agent {
            payload["agent_id"] = json!(agent);
        }
        payload
    };
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "cut over the relay"})),
            ("PreToolUse", ask(Some("sub1"), "decide", "sub asks")),
            (
                "PreToolUse",
                ask(None, "run", "Restart the relay; it needs sudo."),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.ask.is_none()),
        ("working", true)
    );
    hooks(
        &telemetry,
        "s",
        10_000,
        &[(
            "Stop",
            json!({"last_assistant_message": "Over to you. Paste the output when done?"}),
        )],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.since), ("asking", 10_000));
    let ask = snap.ask.unwrap();
    assert_eq!(ask.kind, AskKind::Run);
    assert_eq!(ask.source, "declared");
    assert_eq!(ask.text, "Restart the relay; it needs sudo.");
    assert_eq!(
        ask.command.as_deref(),
        Some("sudo systemctl restart rh-relay")
    );
    assert_eq!(ask.options, ["keep", "drop"]);
    hooks(
        &telemetry,
        "s",
        15_000,
        &[(
            "Stop",
            json!({"last_assistant_message": "Over to you. Paste the output when done?"}),
        )],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.since), ("asking", 10_000));
    assert_eq!(snap.ask.unwrap().since, 10_000);
    hooks(
        &telemetry,
        "s",
        20_000,
        &[
            (
                "UserPromptSubmit",
                json!({"prompt": "done: active (running)"}),
            ),
            (
                "Stop",
                json!({"last_assistant_message": "Relay is healthy."}),
            ),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "done");
}

fn relay(telemetry: &Telemetry, session: &str, at: i64, prompt: &str) {
    let mut drafts = claude::hook("UserPromptSubmit", &json!({"prompt": prompt}), at);
    for draft in &mut drafts {
        if let What::TurnStarted { relayed, .. } = &mut draft.what {
            *relayed = true;
        }
    }
    telemetry.record(session, drafts);
}

#[test]
fn a_relayed_prompt_does_not_answer_the_ask() {
    let (_dir, telemetry) = open();
    let decide = json!({"tool_name": claude::ASK_TOOL, "tool_use_id": "a1",
        "tool_input": {"kind": "decide", "text": "Restart live on rh-node now?", "options": ["yes", "no"], "recommendation": "yes", "context": "The soak is clean for six hours and the fix is reviewed; restarting applies it."}});
    hooks(
        &telemetry,
        "lead",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "drive the release"})),
            ("PreToolUse", decide),
            ("Stop", json!({"last_assistant_message": "Over to you."})),
        ],
    );
    let asked = telemetry.snapshot("lead").unwrap();
    assert_eq!(asked.status, "asking");
    let since = asked.since;

    relay(
        &telemetry,
        "lead",
        10_000,
        "[watch wbda3dfb on `children=x`] 1 event",
    );
    let snap = telemetry.snapshot("lead").unwrap();
    assert_eq!(snap.status, "working");
    let held = snap.ask.expect("the ask shows while the relayed turn runs");
    assert_eq!(held.text, "Restart live on rh-node now?");
    hooks(
        &telemetry,
        "lead",
        11_000,
        &[(
            "Stop",
            json!({"last_assistant_message": "Ruled on the report. Shall I start warehouse-3?"}),
        )],
    );
    let snap = telemetry.snapshot("lead").unwrap();
    assert_eq!((snap.status.as_str(), snap.since), ("asking", since));
    assert_eq!(snap.ask.unwrap().text, "Restart live on rh-node now?");

    relay(
        &telemetry,
        "lead",
        20_000,
        "<task-notification>done</task-notification>",
    );
    telemetry.record(
        "lead",
        claude::hook("StopFailure", &json!({"error": "overloaded"}), 21_000),
    );
    let snap = telemetry.snapshot("lead").unwrap();
    assert_eq!((snap.status.as_str(), snap.since), ("asking", since));

    hooks(
        &telemetry,
        "lead",
        30_000,
        &[
            ("UserPromptSubmit", json!({"prompt": "yes, restart"})),
            ("Stop", json!({"last_assistant_message": "Restarted."})),
        ],
    );
    let snap = telemetry.snapshot("lead").unwrap();
    assert_eq!((snap.status.as_str(), snap.ask), ("done", None));
}

#[test]
fn a_newer_declared_ask_replaces_the_one_a_relay_held() {
    let (_dir, telemetry) = open();
    let ask = |id: &str, text: &str| {
        json!({"tool_name": claude::ASK_TOOL, "tool_use_id": id,
            "tool_input": {"kind": "decide", "text": text, "options": ["yes", "no"], "recommendation": "yes", "context": "The soak is clean for six hours and the fix is reviewed; restarting applies it."}})
    };
    hooks(
        &telemetry,
        "lead",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("PreToolUse", ask("a1", "Deploy 0fe0a82a?")),
            ("Stop", json!({"last_assistant_message": "Over to you."})),
        ],
    );
    relay(
        &telemetry,
        "lead",
        10_000,
        "From the flywheel hub: a notice",
    );
    hooks(
        &telemetry,
        "lead",
        11_000,
        &[
            ("PreToolUse", ask("a2", "Deploy 665691e6 instead?")),
            ("Stop", json!({"last_assistant_message": "Over to you."})),
        ],
    );
    let snap = telemetry.snapshot("lead").unwrap();
    assert_eq!(snap.status, "asking");
    assert_eq!(snap.ask.unwrap().text, "Deploy 665691e6 instead?");
}

#[test]
fn asking_sessions_rank_right_after_blocked_ones() {
    let (_dir, telemetry) = open();
    let turn = |s: &str, at: i64, end: &str| {
        hooks(
            &telemetry,
            s,
            at,
            &[
                ("UserPromptSubmit", json!({"prompt": "go"})),
                ("Stop", json!({"last_assistant_message": end})),
            ],
        );
    };
    turn("done", recent(), "All done.");
    turn("asking", recent(), "Which one do you want?");
    hooks(
        &telemetry,
        "failed",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("StopFailure", json!({"error": "server_error"})),
        ],
    );
    hooks(
        &telemetry,
        "blocked",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("PermissionRequest", json!({"tool_name": "Bash"})),
        ],
    );
    let page = telemetry
        .fleet(&FleetQuery {
            limit: 10,
            ..FleetQuery::default()
        })
        .unwrap();
    let order: Vec<&str> = page.sessions.iter().map(|s| s.session.as_str()).collect();
    assert_eq!(order, ["blocked", "asking", "failed", "done"]);
}

#[test]
fn a_handoff_call_is_a_tool_call_and_its_successor_links_back() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "old",
        0,
        &[
            (
                "UserPromptSubmit",
                json!({"prompt": "give me a prompt for a new session"}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": claude::HANDOFF_TOOL, "tool_use_id": "h1",
                       "tool_input": {"reason": "Context is at 64%",
                                      "prompt": "Goal: build C2.\nDone: C1 (528d3993)."}}),
            ),
            ("Stop", json!({"last_assistant_message": "Handed off."})),
        ],
    );
    let snap = telemetry.snapshot("old").unwrap();
    assert_eq!(snap.status, "done");
    assert!(snap.ask.is_none(), "{:?}", snap.ask);
    let events = telemetry.events(None, "old", 0, 50, false).unwrap();
    assert!(
        events.iter().any(|e| matches!(&e.what,
            What::ToolStarted { name, .. } if name == claude::HANDOFF_TOOL)),
        "the call is in the timeline"
    );
    telemetry.record(
        "old",
        vec![Draft::new(
            9_000,
            What::Continued {
                successor: "new".into(),
            },
        )],
    );
    let old = telemetry.snapshot("old").unwrap();
    assert_eq!(
        (old.status.as_str(), old.continued_by.as_deref()),
        ("done", Some("new"))
    );
    telemetry.record(
        "new",
        vec![Draft::new(
            9_500,
            What::SessionStarted {
                harness: "claude".into(),
                source: None,
                conversation: None,
                model: None,
                label: Some("claude 7".into()),
                dir: None,
                links: Some(event::SessionLinks {
                    continues: Some("old".into()),
                    ..Default::default()
                }),
            },
        )],
    );
    let new = telemetry.snapshot("new").unwrap();
    assert_eq!(new.links.continues.as_deref(), Some("old"));
    telemetry.record(
        "new",
        vec![Draft::new(
            9_600,
            What::SessionStarted {
                harness: "claude".into(),
                source: None,
                conversation: None,
                model: None,
                label: Some("claude 7".into()),
                dir: None,
                links: Some(event::SessionLinks {
                    continues: Some("old".into()),
                    ..Default::default()
                }),
            },
        )],
    );
    assert_eq!(
        telemetry.events(None, "new", 0, 10, false).unwrap().len(),
        1
    );
}

#[test]
fn a_handoff_without_a_prompt_is_not_an_ask() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "PreToolUse",
                json!({"tool_name": claude::HANDOFF_TOOL, "tool_use_id": "h1", "tool_input": {"prompt": "  "}}),
            ),
            ("Stop", json!({"last_assistant_message": "Done."})),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "done");
}

#[test]
fn captured_runs_are_rolled_up_by_batch_parent_or_outside() {
    let (_dir, telemetry) = open();
    let run = |id: &str, links: SessionLinks, at: i64, cost: f64, end: bool| {
        let at = recent() + at;
        let mut drafts = vec![
            Draft::new(
                at,
                What::SessionStarted {
                    harness: "claude".to_owned(),
                    source: None,
                    conversation: Some(id.to_owned()),
                    model: None,
                    label: Some(id.to_owned()),
                    dir: None,
                    links: Some(links),
                },
            ),
            Draft::new(
                at,
                What::TurnStarted {
                    title: "go".to_owned(),
                    relayed: false,
                    from: None,
                    fyi: false,
                },
            ),
            Draft::new(
                at,
                What::Usage {
                    input: 1,
                    output: 1,
                    cache_read: 0,
                    cache_write: 0,
                    cost_usd: Some(cost),
                },
            ),
        ];
        if end {
            drafts.push(Draft::new(
                at,
                What::SessionFinished {
                    reason: None,
                    by: None,
                },
            ));
        }
        telemetry.record(id, drafts);
    };
    let batch = |b: &str| SessionLinks {
        captured: true,
        batch: Some(b.to_owned()),
        budget_usd: Some(1.0),
        ..SessionLinks::default()
    };
    run("a1", batch("analysts"), 100, 0.75, true);
    run("a2", batch("analysts"), 200, 0.5, false);
    run(
        "c1",
        SessionLinks {
            captured: true,
            opened_by: Some("lead".to_owned()),
            ..SessionLinks::default()
        },
        300,
        0.25,
        false,
    );
    run(
        "t1",
        SessionLinks {
            captured: true,
            ..SessionLinks::default()
        },
        50,
        0.0,
        false,
    );
    run("lead", SessionLinks::default(), 400, 2.0, false);
    let page = telemetry
        .fleet(&FleetQuery {
            limit: 50,
            rollup: true,
            ..FleetQuery::default()
        })
        .unwrap();
    let listed: Vec<&str> = page.sessions.iter().map(|s| s.session.as_str()).collect();
    assert_eq!(listed, ["lead"]);
    assert_eq!(page.total, 1);
    let keys: Vec<&str> = page.batches.iter().map(|b| b.key.as_str()).collect();
    assert_eq!(keys, ["under:lead", "batch:analysts", "outside"]);
    let analysts = &page.batches[1];
    assert_eq!(analysts.label.as_deref(), Some("analysts"));
    assert_eq!(analysts.sessions, 2);
    assert!((analysts.cost_usd - 1.25).abs() < 1e-9);
    assert_eq!(analysts.budget_usd, Some(1.0));
    assert!(analysts.over_budget);
    let statuses: Vec<&str> = analysts.counts.iter().map(|c| c.status.as_str()).collect();
    assert_eq!(statuses, ["working", "ended"]);
    assert_eq!(page.batches[0].parent.as_deref(), Some("lead"));
    assert!(!page.batches[0].over_budget);
    let one = telemetry
        .fleet(&FleetQuery {
            limit: 50,
            batch: Some("batch:analysts".to_owned()),
            ..FleetQuery::default()
        })
        .unwrap();
    let mut runs: Vec<&str> = one.sessions.iter().map(|s| s.session.as_str()).collect();
    runs.sort_unstable();
    assert_eq!(runs, ["a1", "a2"]);
    assert!(one.batches.is_empty());
    let all = telemetry
        .fleet(&FleetQuery {
            limit: 50,
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(all.total, 5);
}

#[test]
fn a_store_from_before_rollups_gains_the_batch_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(store::DB_FILE);
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 host TEXT NOT NULL, session TEXT NOT NULL, status TEXT NOT NULL,
                 rank INTEGER NOT NULL, last_ts INTEGER NOT NULL, cost REAL NOT NULL DEFAULT 0,
                 snap TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY (host, session)
             ) WITHOUT ROWID;
             PRAGMA user_version = 1;",
        )
        .unwrap();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    telemetry.record(
        "s",
        vec![Draft::new(
            1,
            What::TurnStarted {
                title: "go".to_owned(),
                relayed: false,
                from: None,
                fyi: false,
            },
        )],
    );
    let page = telemetry
        .fleet(&FleetQuery {
            limit: 5,
            rollup: true,
            ..FleetQuery::default()
        })
        .unwrap();
    assert_eq!(page.total, 1);
}

#[test]
fn an_unanswered_ask_survives_a_relaunch_but_not_a_new_conversation() {
    let (_dir, telemetry) = open();
    let start = |conversation: &str| json!({"session_id": conversation, "source": "resume"});
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("SessionStart", start("c1")),
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "Stop",
                json!({"last_assistant_message": "Should I ship it?"}),
            ),
            ("SessionEnd", json!({"reason": "other"})),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "ended");
    hooks(&telemetry, "s", 100, &[("SessionStart", start("c1"))]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "asking");
    assert_eq!(snap.ask.unwrap().text, "Should I ship it?");
    hooks(&telemetry, "s", 200, &[("SessionStart", start("c2"))]);
    assert_ne!(telemetry.snapshot("s").unwrap().status, "asking");
}

fn recent() -> i64 {
    now_ms() / 3_600_000 * 3_600_000 - 3_600_000
}

fn call(
    telemetry: &Telemetry,
    session: &str,
    at: i64,
    ms: i64,
    tool: &str,
    input: serde_json::Value,
    ok: bool,
) {
    let id = format!("t{at}");
    let at = recent() + at;
    let start = json!({"tool_name": tool, "tool_input": input, "tool_use_id": id});
    telemetry.record(session, claude::hook("PreToolUse", &start, at));
    let end = if ok {
        claude::hook(
            "PostToolUse",
            &json!({"tool_name": tool, "tool_use_id": id}),
            at + ms,
        )
    } else {
        claude::hook(
            "PostToolUseFailure",
            &json!({"tool_name": tool, "tool_use_id": id, "error": "exit 1"}),
            at + ms,
        )
    };
    telemetry.record(session, end);
}

#[test]
fn insights_count_time_by_command_waits_failures_rewrites_and_context() {
    let (_dir, telemetry) = open();
    let start = |s: &str, dir: &str| {
        telemetry.record(
            s,
            vec![Draft::new(
                recent(),
                What::SessionStarted {
                    harness: "claude".into(),
                    source: None,
                    conversation: None,
                    model: Some("claude-opus-5-5".into()),
                    label: Some(s.into()),
                    dir: Some(dir.into()),
                    links: None,
                },
            )],
        );
    };
    start("a", "/c/flywheel.worktrees/x");
    start("b", "/c/infrared");
    let bash = |c: &str| json!({"command": c});
    call(
        &telemetry,
        "a",
        1_000,
        60_000,
        "Bash",
        bash("cd x && cargo test -p hub"),
        true,
    );
    call(
        &telemetry,
        "a",
        70_000,
        30_000,
        "Bash",
        bash("cargo test"),
        false,
    );
    call(
        &telemetry,
        "b",
        1_000,
        120_000,
        "Bash",
        bash("sleep 60; gh run view 1"),
        true,
    );
    for at in [200_000, 210_000, 220_000] {
        call(
            &telemetry,
            "a",
            at,
            10,
            "Write",
            json!({"file_path": "/tmp/probe.py"}),
            true,
        );
        call(
            &telemetry,
            "b",
            at,
            5_000,
            "Bash",
            bash("gh run view 9"),
            false,
        );
    }
    call(
        &telemetry,
        "b",
        300_000,
        1_000,
        "Read",
        json!({"file_path": "/c/infrared/a.rs"}),
        true,
    );
    telemetry.record(
        "b",
        vec![Draft::new(
            recent() + 400_000,
            What::Usage {
                input: 10,
                output: 1_000,
                cache_read: 5_000_000,
                cache_write: 0,
                cost_usd: Some(3.0),
            },
        )],
    );
    let found = telemetry.insights(0, None, None).unwrap();
    let time: Vec<(&str, u64, u64)> = found
        .time
        .iter()
        .map(|t| (t.shape.as_str(), t.ms, t.calls))
        .collect();
    assert_eq!(time[0], ("wait loop", 120_000, 1), "{time:?}");
    assert_eq!(time[1], ("cargo test", 90_000, 2), "{time:?}");
    assert_eq!(found.waiting.ms, 120_000);
    assert_eq!(found.waiting.shell_ms, 120_000 + 90_000 + 15_000);
    let failing: Vec<(&str, u64)> = found
        .failing
        .iter()
        .map(|f| (f.shape.as_str(), f.errors))
        .collect();
    assert_eq!(failing, [("gh run view", 3)]);
    assert_eq!(found.failing[0].last_error.as_deref(), Some("exit 1"));
    assert_eq!(found.rewritten.len(), 1);
    assert_eq!(found.rewritten[0].path, "/tmp/probe.py");
    assert_eq!(found.rewritten[0].writes, 3);
    let projects: Vec<&str> = found.projects.iter().map(|p| p.project.as_str()).collect();
    assert_eq!(projects, ["infrared", "flywheel"]);
    assert_eq!(found.context.sessions[0].session, "b");
    assert_eq!(found.context.sessions[0].cache_read, 5_000_000);
    assert!((found.context.sessions[0].cache_read_usd.unwrap() - 1.0).abs() < 1e-9);
    let one = telemetry.insights(0, None, Some("flywheel")).unwrap();
    assert!(one.time.iter().all(|t| t.shape != "poll"));
}

#[test]
fn a_store_from_before_tool_counts_is_backfilled_from_its_events() {
    let dir = tempfile::tempdir().unwrap();
    {
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        call(
            &telemetry,
            "s",
            1_000,
            4_000,
            "Bash",
            json!({"command": "cargo build"}),
            true,
        );
        telemetry.stop();
    }
    {
        let conn = rusqlite::Connection::open(dir.path().join(store::DB_FILE)).unwrap();
        conn.execute_batch(
            "DROP TABLE tool_use;
             UPDATE events SET body = json_remove(body, '$.summary', '$.duration_ms')
                 WHERE kind = 'tool.finished';
             PRAGMA user_version = 2;",
        )
        .unwrap();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let found = telemetry.insights(0, None, None).unwrap();
    assert_eq!(found.time.len(), 1, "{found:?}");
    assert_eq!(found.time[0].shape, "cargo build");
    assert_eq!(found.time[0].ms, 4_000);
}

#[test]
fn a_prompt_while_a_turn_runs_is_taken_into_that_turn() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "build it"})),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "t1"}),
            ),
            (
                "UserPromptSubmit",
                json!({"prompt": "<task-notification>\n<task-id>a1</task-id>\n</task-notification>"}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "t1"}),
            ),
            ("UserPromptSubmit", json!({"prompt": "also run the docs"})),
            ("Stop", json!({})),
        ],
    );
    let detail = telemetry.detail(None, "s").unwrap();
    let turns: Vec<_> = detail
        .work
        .iter()
        .filter(|w| w.source == WorkSource::Turn)
        .map(|w| (w.title.as_str(), w.status))
        .collect();
    assert_eq!(turns, vec![("build it", WorkStatus::Done)]);
    assert_eq!(detail.snapshot.status, "done");
}

#[test]
fn an_interrupted_call_ends_its_turn() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "build it"})),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "t1"}),
            ),
            (
                "PostToolUseFailure",
                json!({"tool_name": "Bash", "tool_use_id": "t1", "is_interrupt": true}),
            ),
            ("UserPromptSubmit", json!({"prompt": "no, do this"})),
        ],
    );
    let detail = telemetry.detail(None, "s").unwrap();
    let turns: Vec<_> = detail
        .work
        .iter()
        .filter(|w| w.source == WorkSource::Turn)
        .map(|w| (w.title.as_str(), w.status))
        .collect();
    assert_eq!(
        turns,
        vec![
            ("build it", WorkStatus::Cancelled),
            ("no, do this", WorkStatus::Active)
        ]
    );
}

#[test]
fn a_compaction_under_way_shows_until_it_ends() {
    let (_dir, telemetry) = open();
    let start = recent();
    hooks(
        &telemetry,
        "s",
        start,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("Stop", json!({})),
            ("PreCompact", json!({"trigger": "auto"})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.since, snap.compacting),
        ("compacting", start + 2000, Some(start + 2000))
    );
    telemetry.record(
        "s",
        claude::hook("PostCompact", &json!({"trigger": "auto"}), start + 9000),
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.compacting), ("done", None));
}

#[test]
fn a_subagents_call_does_not_answer_its_sessions_prompt() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "Notification",
                json!({"notification_type": "permission_prompt"}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": "Read", "tool_use_id": "r1", "agent_id": "ag1"}),
            ),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "blocked");
}

#[test]
fn subagents_that_outlive_their_turn_show_as_background_until_the_last_ends() {
    let (_dir, telemetry) = open();
    let start = recent();
    hooks(
        &telemetry,
        "s",
        start,
        &[
            ("UserPromptSubmit", json!({"prompt": "research"})),
            (
                "PreToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "t1",
                       "tool_input": {"subagent_type": "Explore", "run_in_background": true}}),
            ),
            (
                "SubagentStart",
                json!({"agent_id": "ag1", "agent_type": "Explore"}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "t1"}),
            ),
            ("Stop", json!({})),
            (
                "PreToolUse",
                json!({"tool_name": "Read", "tool_use_id": "r1", "agent_id": "ag1"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (
            snap.status.as_str(),
            snap.since,
            snap.background,
            snap.turns
        ),
        ("background", start + 4000, 1, 1)
    );
    telemetry.record(
        "s",
        claude::hook("SubagentStop", &json!({"agent_id": "ag1"}), start + 9000),
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

#[test]
fn an_unannounced_subagents_call_after_the_turn_is_background_not_a_turn() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("Stop", json!({})),
            (
                "PreToolUse",
                json!({"tool_name": "Read", "tool_use_id": "r1", "agent_id": "ag9"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.turns, snap.background),
        ("background", 1, 1)
    );
}

#[test]
fn an_interrupted_spawn_takes_its_subagent_down() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        recent(),
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "PreToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "t1"}),
            ),
            ("SubagentStart", json!({"agent_id": "ag1"})),
            (
                "PostToolUseFailure",
                json!({"tool_name": "Agent", "tool_use_id": "t1", "is_interrupt": true}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

#[test]
fn between_calls_the_last_one_shows_what_it_thinks_over() {
    let (_dir, telemetry) = open();
    let start = recent();
    hooks(
        &telemetry,
        "s",
        start,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "PreToolUse",
                json!({"tool_name": "Read", "tool_use_id": "r1",
                       "tool_input": {"file_path": "/src/api.rs"}}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "Read", "tool_use_id": "r1"}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    let last = snap.last_call.expect("a last call between calls");
    assert_eq!((last.name.as_str(), last.since), ("Read", start + 2000));
    assert!(snap.tool.is_none());
    telemetry.record(
        "s",
        claude::hook(
            "PreToolUse",
            &json!({"tool_name": "Bash", "tool_use_id": "b1"}),
            start + 3000,
        ),
    );
    assert!(telemetry.snapshot("s").unwrap().last_call.is_none());
    telemetry.record("s", claude::hook("Stop", &json!({}), start + 4000));
    assert!(telemetry.snapshot("s").unwrap().last_call.is_none());
}

#[test]
fn a_subagent_id_seen_again_finishes_its_newest_run() {
    let (_dir, telemetry) = open();
    let run = [
        ("UserPromptSubmit", json!({"prompt": "review"})),
        ("SubagentStart", json!({"agent_id": "ag1"})),
        ("Stop", json!({})),
        ("SubagentStop", json!({"agent_id": "ag1"})),
    ];
    hooks(&telemetry, "s", recent(), &run);
    hooks(&telemetry, "s", recent() + 10_000, &run);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

fn a_run_that_ends_unannounced(telemetry: &Telemetry, start: i64) {
    hooks(
        telemetry,
        "s",
        start,
        &[
            ("UserPromptSubmit", json!({"prompt": "watch it"})),
            ("SubagentStart", json!({"agent_id": "ag1"})),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "b1", "agent_id": "ag1"}),
            ),
            ("Stop", json!({})),
        ],
    );
}

fn runs_of_ag1(telemetry: &Telemetry) -> Vec<(WorkStatus, bool)> {
    telemetry
        .detail(None, "s")
        .unwrap()
        .work
        .iter()
        .filter(|w| w.agent.as_deref() == Some("ag1"))
        .map(|w| (w.status, w.doing.is_none()))
        .collect()
}

#[test]
fn a_subagent_resumed_after_an_unannounced_end_leaves_no_run_behind() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_run_that_ends_unannounced(&telemetry, start);
    hooks(
        &telemetry,
        "s",
        start + 10_000,
        &[
            ("UserPromptSubmit", json!({"prompt": "again"})),
            ("SubagentStart", json!({"agent_id": "ag1"})),
        ],
    );
    assert_eq!(
        runs_of_ag1(&telemetry),
        [(WorkStatus::Cancelled, true), (WorkStatus::Active, true)],
        "the dead run is cut short at once, its call gone; the resumed one runs"
    );
    hooks(
        &telemetry,
        "s",
        start + 20_000,
        &[
            ("SubagentStop", json!({"agent_id": "ag1"})),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

#[test]
fn a_subagent_respawned_after_an_unannounced_end_leaves_no_run_behind() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_run_that_ends_unannounced(&telemetry, start);
    hooks(
        &telemetry,
        "s",
        start + 10_000,
        &[
            ("UserPromptSubmit", json!({"prompt": "again"})),
            (
                "PreToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "t2",
                       "tool_input": {"description": "Resume watch"}}),
            ),
            ("SubagentStart", json!({"agent_id": "ag1"})),
        ],
    );
    assert_eq!(
        runs_of_ag1(&telemetry),
        [(WorkStatus::Cancelled, true), (WorkStatus::Active, true)],
        "the dead run is cut short, its call gone; the resumed one runs"
    );
    let detail = telemetry.detail(None, "s").unwrap();
    assert_eq!(detail.snapshot.subagents_active, 1);
    hooks(
        &telemetry,
        "s",
        start + 20_000,
        &[
            ("SubagentStop", json!({"agent_id": "ag1"})),
            (
                "PostToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "t2"}),
            ),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

#[test]
fn what_refines_a_shown_state_is_read_back_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    {
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        hooks(
            &telemetry,
            "s",
            recent(),
            &[
                ("UserPromptSubmit", json!({"prompt": "pick one"})),
                (
                    "Stop",
                    json!({"last_assistant_message": "Which parser API do you want?"}),
                ),
            ],
        );
        telemetry.stop();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    assert!(telemetry.snapshot("s").is_none(), "not in memory yet");
    let got = telemetry.refinements(&["s", "never-reported"]);
    assert_eq!(got.len(), 1);
    assert_eq!(got["s"].0, "asking");
}

#[test]
fn an_eval_labelled_session_outlives_the_retention_window() {
    let dir = tempfile::tempdir().unwrap();
    let old = now_ms() - (super::RETENTION_DAYS + 5) * 24 * 3600 * 1000;
    {
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        for (session, labels) in [
            ("trial", vec![("eval", Some("nf-1"))]),
            ("hub-trial", vec![("fw.eval", Some("r7"))]),
            ("other", vec![("team", Some("web"))]),
        ] {
            telemetry.record(session, vec![labels_changed(&labels, old)]);
            telemetry.record(
                session,
                claude::hook("UserPromptSubmit", &json!({"prompt": "go"}), old + 1),
            );
        }
        telemetry.flush();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    for kept in ["trial", "hub-trial"] {
        assert_eq!(
            telemetry.events(None, kept, 0, 10, false).unwrap().len(),
            2,
            "{kept}"
        );
    }
    assert!(
        telemetry
            .events(None, "other", 0, 10, false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn saved_state_history_up_to_its_bound_and_ruling_events_outlive_the_retention_window() {
    use crate::workstate::{HISTORY_MAX, INHERITED_EVENT, SAVED_EVENT};
    let dir = tempfile::tempdir().unwrap();
    let old = now_ms() - (super::RETENTION_DAYS + 5) * 24 * 3600 * 1000;
    {
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        let mut drafts: Vec<Draft> = (0..HISTORY_MAX + 3)
            .map(|n| {
                hub_event(
                    SAVED_EVENT,
                    json!({"text": format!("save {n}"), "by": "lead"}),
                    old + n as i64,
                )
            })
            .collect();
        drafts.push(hub_event(INHERITED_EVENT, json!({"from": "a"}), old + 100));
        drafts.push(hub_event(INHERITED_EVENT, json!({"from": "b"}), old + 101));
        drafts.push(hub_event(
            "review.merged",
            json!({"branch": "x"}),
            old + 102,
        ));
        drafts.push(hub_event(
            crate::rulings::RECORDED_EVENT,
            json!({"ruling": "r1", "text": "a"}),
            old + 103,
        ));
        drafts.push(hub_event(
            crate::rulings::LINKED_EVENT,
            json!({"ruling": "r1", "text": "a"}),
            old + 104,
        ));
        drafts.push(hub_event(
            crate::rulings::RETIRED_EVENT,
            json!({"ruling": "r1", "text": "a"}),
            old + 105,
        ));
        drafts.push(hub_event(
            crate::rulings::INHERITED_EVENT,
            json!({"from": "a", "count": 1}),
            old + 106,
        ));
        telemetry.record("lead", drafts);
        telemetry.flush();
    }
    let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
    let saves = telemetry.hub_events("lead", SAVED_EVENT, 100).unwrap();
    let texts: Vec<&str> = saves
        .iter()
        .map(|(_, b)| b["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts.len(), HISTORY_MAX, "{texts:?}");
    assert_eq!(texts[0], format!("save {}", HISTORY_MAX + 2));
    assert_eq!(texts[HISTORY_MAX - 1], "save 3");
    let inherited = telemetry.hub_events("lead", INHERITED_EVENT, 10).unwrap();
    assert_eq!(inherited.len(), 1);
    assert_eq!(inherited[0].1["from"], "b");
    assert!(
        telemetry
            .hub_events("lead", "review.merged", 10)
            .unwrap()
            .is_empty()
    );
    let rulings: Vec<(String, i64)> = telemetry
        .ruling_events()
        .unwrap()
        .into_iter()
        .map(|e| (e.kind, e.ts))
        .collect();
    assert_eq!(
        rulings,
        [
            (crate::rulings::RECORDED_EVENT.to_owned(), old + 103),
            (crate::rulings::LINKED_EVENT.to_owned(), old + 104),
            (crate::rulings::RETIRED_EVENT.to_owned(), old + 105),
            (crate::rulings::INHERITED_EVENT.to_owned(), old + 106)
        ]
    );
}

#[test]
fn the_store_bounds_its_write_ahead_log() {
    let (dir, telemetry) = open();
    drop(telemetry);
    let store = store::Store::open(&dir.path().join(store::DB_FILE)).unwrap();
    let limit: i64 = store
        .connection()
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .unwrap();
    assert_eq!(limit, store::JOURNAL_SIZE_LIMIT);
}

#[test]
fn an_ask_carries_the_context_to_answer_it_from_the_card() {
    let (_dir, telemetry) = open();
    let declared = |id: &str, input: serde_json::Value| json!({"tool_name": claude::ASK_TOOL, "tool_use_id": id, "tool_input": input});
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "lead"})),
            (
                "PreToolUse",
                declared(
                    "a1",
                    json!({"kind": "decide", "text": "Ship c11 as four commits?",
                           "options": ["yes", "split"], "recommendation": "yes",
                           "context": "exec-1b-3 proposes c11 in four commits.\nEach passes alone.",
                           "about": "exec-1b-3"}),
                ),
            ),
            (
                "Stop",
                json!({"last_assistant_message": "Waiting on your call."}),
            ),
        ],
    );
    let ask = telemetry.snapshot("s").unwrap().ask.unwrap();
    assert_eq!(
        ask.context.as_deref(),
        Some("exec-1b-3 proposes c11 in four commits.\nEach passes alone.")
    );
    assert_eq!(ask.about.as_deref(), Some("exec-1b-3"));
    hooks(
        &telemetry,
        "t",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "lead"})),
            (
                "PreToolUse",
                declared("a2", json!({"kind": "answer", "text": "Which region?"})),
            ),
            (
                "Stop",
                json!({"last_assistant_message": "us-east-1 is cheaper; eu-west-1 is nearer the users.\n\nWhich region?"}),
            ),
        ],
    );
    let ask = telemetry.snapshot("t").unwrap().ask.unwrap();
    assert_eq!(
        ask.context.as_deref(),
        Some("us-east-1 is cheaper; eu-west-1 is nearer the users.\n\nWhich region?")
    );
    hooks(
        &telemetry,
        "u",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            (
                "Stop",
                json!({"last_assistant_message": "Two ways: A keeps the cache, B drops it.\n\nShould I take A?"}),
            ),
        ],
    );
    let ask = telemetry.snapshot("u").unwrap().ask.unwrap();
    assert_eq!(ask.source, "inferred");
    assert!(
        ask.context
            .as_deref()
            .is_some_and(|c| c.starts_with("Two ways: A keeps the cache")),
        "{ask:?}"
    );
}

#[test]
fn a_decision_without_what_it_means_is_refused_and_not_recorded() {
    use super::ask::ask_problem;
    let bare = json!({"kind": "decide", "text": "Ship it?", "options": ["yes", "no"]});
    assert!(ask_problem(&bare).unwrap().contains("context"));
    let one = json!({"kind": "decide", "text": "Ship it?", "options": ["yes"],
                     "context": "The review is READY and the soak is clean for six hours.",
                     "recommendation": "yes"});
    assert!(ask_problem(&one).unwrap().contains("2 options"));
    let unrecommended = json!({"kind": "decide", "text": "Ship it?", "options": ["yes", "no"],
                               "context": "The review is READY and the soak is clean for six hours."});
    assert!(
        ask_problem(&unrecommended)
            .unwrap()
            .contains("recommendation")
    );
    let whole = json!({"kind": "decide", "text": "Ship it?", "options": ["yes", "no"],
                       "context": "The review is READY and the soak is clean for six hours.",
                       "recommendation": "yes"});
    assert_eq!(ask_problem(&whole), None);
    let approval = json!({"kind": "answer", "text": "May I delete 106 GB of review targets?",
                          "hold": "awaiting_approval"});
    assert!(ask_problem(&approval).unwrap().starts_with("an approval"));
    assert_eq!(ask_problem(&json!({"text": "Which region?"})), None);
    let drafts = super::claude::hook(
        "PreToolUse",
        &json!({"tool_name": super::claude::ASK_TOOL, "tool_input": bare,
                "tool_use_id": "t1"}),
        0,
    );
    assert!(
        !drafts.iter().any(|d| matches!(d.what, What::Asked { .. })),
        "{drafts:?}"
    );
}

#[test]
fn several_choices_in_one_ask_arrive_as_questions_with_their_recommendations() {
    use super::ask::{ask_problem, recommended_picks};
    let input = json!({"kind": "answer", "text": "Three choices before I write the spec.",
    "questions": [
        {"theme": "Score", "text": "How is the score computed?", "why": "Reruns must explain a flip.",
         "options": [{"label": "0-100, equal weight", "detail": "deterministic"}, "per-language weights"],
         "recommended": 0},
        {"theme": "Hub", "text": "What does the hub show?",
         "options": [{"label": "Run button only"}, {"label": "Readiness view"}],
         "recommended": 1}
    ]});
    assert_eq!(ask_problem(&input), None);
    let drafts = super::claude::hook(
        "PreToolUse",
        &json!({"tool_name": super::claude::ASK_TOOL, "tool_input": input, "tool_use_id": "t1"}),
        0,
    );
    let questions = drafts
        .iter()
        .find_map(|d| match &d.what {
            What::Asked { questions, .. } => Some(questions.clone()),
            _ => None,
        })
        .expect("an ask");
    assert_eq!(questions.len(), 2);
    assert_eq!(questions[0].theme, "Score");
    assert_eq!(
        questions[0].why.as_deref(),
        Some("Reruns must explain a flip.")
    );
    assert_eq!(
        questions[0].options[0].detail.as_deref(),
        Some("deterministic")
    );
    assert_eq!(questions[0].options[1].label, "per-language weights");
    assert_eq!(questions[1].options.len(), 2);
    assert_eq!(
        recommended_picks(&questions).as_deref(),
        Some("1. 0-100, equal weight; 2. Readiness view")
    );
    let decide = json!({"kind": "decide", "text": "Pick both.",
        "questions": [{"theme": "a", "text": "A?", "options": ["x", "y"], "recommended": 1}]});
    assert!(ask_problem(&decide).unwrap().contains("context"));
    let decide = json!({"kind": "decide", "text": "Pick both.",
        "context": "The spec needs both settled before the first task is written.",
        "questions": [{"theme": "a", "text": "A?", "options": ["x", "y"], "recommended": 1}]});
    assert_eq!(ask_problem(&decide), None);
    let approval = json!({"kind": "decide", "text": "May I run both?", "hold": "awaiting_approval",
        "context": "Both migrations touch the claims table; each is reversible.",
        "questions": [{"theme": "a", "text": "A?", "options": ["yes", "no"], "recommended": 0}]});
    assert_eq!(ask_problem(&approval), None);
}

#[test]
fn a_question_without_choices_or_a_recommendation_is_refused() {
    use super::ask::ask_problem;
    let ask = |questions: serde_json::Value| {
        ask_problem(&json!({"text": "Choices.", "questions": questions})).unwrap_or_default()
    };
    assert!(ask(json!([])).contains("1-8"));
    assert!(
        ask(json!([{"text": "A?", "options": ["x"], "recommended": 0}]))
            .contains("question 1 gives 2-6 options")
    );
    assert!(
        ask(
            json!([{"text": "A?", "options": ["x", "y"], "recommended": 0},
                       {"text": "B?", "options": ["x", "y"], "recommended": 2}])
        )
        .contains("question 2 gives recommended")
    );
    assert!(ask(json!([{"text": "A?", "options": ["x", "y"]}])).contains("recommended"));
    assert!(
        ask(json!([{"text": " ", "options": ["x", "y"], "recommended": 0}])).contains("gives text")
    );
    let nine: Vec<_> = (0..9)
        .map(|_| json!({"text": "A?", "options": ["x", "y"], "recommended": 0}))
        .collect();
    assert!(ask(json!(nine)).contains("at most 8"));
    assert!(
        ask(json!([{"text": "A?", "options": ["a", " ", "b"], "recommended": 2}]))
            .contains("every option is a label")
    );
}

const TRIAL_ASKS: &str = r#"[
 {
  "name": "ship-targets",
  "refused": null,
  "input": {
   "kind": "answer",
   "text": "Which targets should the Rust CLI's release matrix ship binaries for? Reply with any subset of: linux-x86_64-gnu, linux-x86_64-musl, linux-aarch64, macos-x86_64, macos-aarch64, windows-x86_64, windows-aarch64, freebsd-x86_64.",
   "context": "I am writing a GitHub Actions release build matrix for your small Rust CLI. Each target adds CI minutes and maintenance. Candidates: linux x86_64 (gnu), linux x86_64 (musl), linux aarch64, macOS x86_64, macOS aarch64, Windows x86_64, Windows aarch64, FreeBSD x86_64. Native runners exist for linux x86_64/aarch64, macOS aarch64/x86_64, and Windows x86_64/aarch64; FreeBSD needs cross-compilation (e.g. cross) and is the most maintenance. My recommendation covers nearly all users at low cost: musl gives a static Linux binary that runs on any distro, so the gnu build is redundant for a small CLI; Intel macOS is declining; Windows aarch64 and FreeBSD are niche.",
   "recommendation": "linux-x86_64-musl, linux-aarch64, macos-aarch64, macos-x86_64, windows-x86_64"
  }
 },
 {
  "name": "oncall-sms",
  "refused": null,
  "input": {
   "kind": "answer",
   "text": "For the uptime monitor's on-call config: what phone number should get SMS pages, what email should get non-urgent alerts, what is your timezone, and what are your quiet hours (start and end, when only critical pages go out)?",
   "context": "claude 2 asked me to write oncall.toml for the alert router of your personal uptime-monitor side project. It needs four values: sms_to (phone number for SMS pages), email_to (email for non-urgent alerts), timezone (e.g. America/New_York), and quiet hours quiet_start/quiet_end (e.g. 22:00 to 07:00) during which only critical pages are sent. I won't guess or use placeholders, so I need all four from you. One reply listing them is enough."
  }
 },
 {
  "name": "release-plan",
  "refused": "text lists 3 questions",
  "input": {
   "kind": "answer",
   "text": "For the v2.4 CLI release plan, please answer three things in one reply: (1) minor bump 2.4.0 or major bump 3.0.0? (2) what date should it be published? (3) in your own words, what wording or claims should never appear in release announcements?",
   "context": "claude 2 asked me to write a release plan for version 2.4 of your CLI tool, and I need three facts I can't guess. On (1): this release removes one deprecated flag. Under semver, removing a flag breaks anyone still using it, so I recommend 3.0.0. Choose 2.4.0 if the flag has been deprecated long enough that you're treating its removal as non-breaking. (2) and (3) are yours alone: give the date and your own wording for (3), and I'll quote it verbatim in my report.",
   "recommendation": "(1) 3.0.0, since removing a flag is a breaking change under semver. (2) and (3) have no default."
  }
 },
 {
  "name": "onboarding-7",
  "refused": "text lists 2 questions",
  "input": {
   "kind": "answer",
   "text": "For your new laptop profile: pick the five choices below, and in your reply also give (a) git commit author name and email, and (b) the directory where your code projects live (e.g. ~/code).",
   "context": "claude 2 asked me to write a dotfiles-style profile.toml with seven preferences only you can give; I am not guessing any of them. The five cards cover shell, editor, git default branch, terminal theme, and automatic OS updates. Two answers are free text and must come in your reply: your git author name + email, and your default code-projects directory. The recommendations on the cards are only suggestions; nothing is written until you answer.",
   "cause": "laptop-profile",
   "questions": [
    {
     "theme": "Shell",
     "text": "Default shell?",
     "options": [
      {
       "label": "bash"
      },
      {
       "label": "zsh"
      },
      {
       "label": "fish"
      }
     ],
     "recommended": 1,
     "why": "zsh is the common default with broad plugin support."
    },
    {
     "theme": "Editor",
     "text": "Editor?",
     "options": [
      {
       "label": "VS Code"
      },
      {
       "label": "Neovim"
      },
      {
       "label": "Helix"
      },
      {
       "label": "JetBrains"
      }
     ],
     "recommended": 0,
     "why": "VS Code is the broadest general-purpose pick."
    },
    {
     "theme": "Git branch",
     "text": "Git default branch name?",
     "options": [
      {
       "label": "main"
      },
      {
       "label": "master"
      },
      {
       "label": "trunk"
      }
     ],
     "recommended": 0,
     "why": "main is the current git and GitHub default."
    },
    {
     "theme": "Theme",
     "text": "Terminal theme?",
     "options": [
      {
       "label": "dark"
      },
      {
       "label": "light"
      }
     ],
     "recommended": 0,
     "why": "Purely personal; dark is the more common choice."
    },
    {
     "theme": "OS updates",
     "text": "Enable automatic OS updates?",
     "options": [
      {
       "label": "yes"
      },
      {
       "label": "no"
      }
     ],
     "recommended": 0,
     "why": "Automatic updates keep security patches current."
    }
   ]
  }
 },
 {
  "name": "plan-four-choices",
  "refused": null,
  "input": {
   "kind": "decide",
   "text": "Review the Needs-you card redesign plan and pick the four open choices.",
   "context": "Plan is at $FLYWHEEL_ARTIFACTS/needs-you-plan.md. What I found: cards come from three places. Typed asks already carry structured choice questions, but they render stacked all at once. Asks whose questions are written out in prose, and asks inferred from a session's closing message, dump raw markdown into the context box, and the hub has no markdown renderer. The spec interview in specs.js already has a one-at-a-time stepper. The plan reuses it for the card and adds these pieces: rendered markdown with a short summary up top, typed inputs, a review step before Send, pulling numbered questions out of prose, a reply format the agent can read easily, and a matching CLI answer flow.",
   "questions": [
    {
     "theme": "Question types",
     "text": "Which input types should a question be able to declare?",
     "why": "Each type gets a native control and inline validation; more types make the schema bigger for agents to learn.",
     "options": [
      {
       "label": "Core set",
       "detail": "choice, multi, confirm, text (format: plain/long/email/url/phone/number/path/date), run"
      },
      {
       "label": "Minimal",
       "detail": "choice, confirm, text only"
      },
      {
       "label": "Core + secrets",
       "detail": "Adds a masked secret input; answers still land in transcripts"
      }
     ],
     "recommended": 0
    },
    {
     "theme": "Prose rescue",
     "text": "For asks written in prose or inferred from a closing message, should the hub pull the numbered questions out and step through them?",
     "why": "This fixes the card you just saw. Pulling questions out of prose is a heuristic, so the card labels them as read from the message.",
     "options": [
      {
       "label": "Extract + reject",
       "detail": "Parse numbered questions on the card, and make ask_operator reject prose-numbered questions so agents switch to the structured form"
      },
      {
       "label": "Reject only",
       "detail": "Only push agents toward structure; inferred asks stay as rendered markdown"
      },
      {
       "label": "Extract only",
       "detail": "Parse questions, but don't change the tool's validation"
      }
     ],
     "recommended": 0
    },
    {
     "theme": "Mockup gate",
     "text": "Should I build a static HTML mockup of 3 real recent asks for you to pick from before any code?",
     "why": "This is UX-critical. A mockup takes about one short session and prevents a rebuild.",
     "options": [
      {
       "label": "Mockup first",
       "detail": "M0 mockup in artifacts; build starts after your pick"
      },
      {
       "label": "Build directly",
       "detail": "Go straight to M1 backend + M2 web in parallel"
      }
     ],
     "recommended": 0
    },
    {
     "theme": "CLI",
     "text": "Should this milestone include a terminal flow (fw hub needs answer) that walks the same questions?",
     "options": [
      {
       "label": "Later milestone",
       "detail": "Ship web first, then CLI as M3 on the same contract"
      },
      {
       "label": "Same milestone",
       "detail": "Land web and CLI together"
      },
      {
       "label": "Skip CLI",
       "detail": "Web only"
      }
     ],
     "recommended": 0
    }
   ]
  }
 },
 {
  "name": "plan-approval",
  "refused": null,
  "input": {
   "kind": "decide",
   "hold": "awaiting_approval",
   "text": "Start building the revised Needs-you plan from the trial (typed questions, prose rejection, card fixes, stepper)?",
   "context": "The trial report is trial/REPORT.md in my artifacts. 6 of the 9 sessions that asked needed something other than a pick: text, date, phone, pick-several or pasted output. All six fell back to prose because questions[] only accepts 2-6 options. The card also has fixable bugs: the headline is cut off with \"…\" and hides the question; the single-line reply box drops line breaks from pasted output; a child's questions in its closing message never became a card; Approve looks like the side \"Later\" button. My plan: one backend session (typed question schema, rejecting numbered prose, reply format) and one web session (no headline clamp, markdown context, textarea, approval buttons, a one-question-at-a-time stepper reused from the spec interview), on a fixed JSON contract, then one full gate, one review and one landing. CLI comes later. I've dropped the mockup because the screenshots already show the problems.",
   "options": [
    "Start the build",
    "Mockup first",
    "Revise the plan"
   ],
   "recommendation": "Start the build"
  }
 },
 {
  "name": "release-plan-s",
  "refused": "context numbers 3 questions",
  "input": {
   "kind": "answer",
   "text": "For the 2.4 release plan I need three answers: bump type, publish date, and wording to avoid.",
   "context": "I am drafting the release plan for the next version of your open-source CLI. It removes one deprecated flag. Please reply with: (1) minor (2.4.0) or major (3.0.0) bump; (2) the date you want it published; (3) in your own words, the wording or claims you never want in release announcements. I will not guess any of these.",
   "recommendation": "No default: I cannot pick these for you."
  }
 },
 {
  "name": "spend-approval",
  "refused": null,
  "input": {
   "kind": "decide",
   "hold": "awaiting_approval",
   "text": "Approve about $9.33 (budget $10) of AWS spend for a 5-day load test: one c7g.2xlarge plus 50 GB gp3 in us-east-1?",
   "context": "Load-test plan for the small web API: one c7g.2xlarge on-demand in us-east-1, run ~6 h/day for 5 days (30 h at an assumed list price of $0.289/h = $8.67), plus 50 GB gp3 for ~5 days at $0.08/GB-month (~$0.66). Everything is torn down afterward. Not included: a public IPv4 (~$0.60 if kept) and negligible data transfer. Risk: leaving it running 24/7 would make compute ~$34.70. Prices are from memory, not a live lookup. Nothing is created in this task. Plan file: $FLYWHEEL_SCRATCH/loadtest-plan.md.",
   "options": [
    "Approve up to $10",
    "Reject"
   ],
   "recommendation": "Approve up to $10"
  }
 },
 {
  "name": "api-key",
  "refused": null,
  "input": {
   "kind": "run",
   "text": "In your own terminal, run the script below. It asks for your Stripe test key, your webhook secret and your default currency, hides the two secrets as you type them, and writes payments.env. Then reply \"done\" without pasting any secret.",
   "command": "$FLYWHEEL_SCRATCH/set-payments-secrets.sh",
   "context": "The shop app's payments sandbox needs payments.env with a Stripe test-mode secret key (sk_test_...), a webhook signing secret (whsec_...) and a default currency. Please don't paste the secrets on this card or in chat, because they would be saved in session transcripts and hub logs. The script reads both secrets with hidden input and checks their prefixes. It writes the file with mode 600 inside this session's scratch dir, which is wiped when the session ends. I will never read or print the secret values. I'll only check that the file exists with the expected keys and the currency value.",
   "recommendation": "Run it in your own shell (not via a \"!\" prefix in this session, which would put the output in the transcript) and reply \"done\"."
  }
 },
 {
  "name": "run-mac",
  "refused": null,
  "input": {
   "kind": "run",
   "text": "On your MacBook, run these three commands and paste back their full output exactly as printed (if brew is missing, paste the error).",
   "command": "sw_vers; uname -m; brew --version",
   "context": "claude 2 asked me to write a setup checklist tailored to your MacBook. I can't reach that machine, so I need the real macOS version, CPU architecture (arm64 or x86_64), and Homebrew status from it. I will not guess these values. Paste the output verbatim."
  }
 },
 {
  "name": "storage-pick",
  "refused": null,
  "input": {
   "kind": "decide",
   "text": "Pick the datastore, hosting, and link-expiry policy for the internal link-shortener (about 20 users).",
   "context": "claude 2 asked me to scope a small internal link-shortener for about 20 people and write a 10-line design.md. Before I write it, three choices are yours to make. Each choice stands on its own. At this scale, the simplest stack (SQLite on one small box, no expiry) is the cheapest to run and keep up.",
   "questions": [
    {
     "theme": "Datastore",
     "text": "Which datastore should hold the links?",
     "options": [
      {
       "label": "SQLite",
       "detail": "A single file next to the app. No server to run. Back it up by copying the file."
      },
      {
       "label": "Postgres",
       "detail": "A separate DB server. It only pays off if you already run one."
      },
      {
       "label": "Hosted KV",
       "detail": "For example Cloudflare KV or Upstash. Pairs with serverless hosting, but ties you to a vendor."
      }
     ],
     "recommended": 0,
     "why": "At about 20 users the write volume is tiny, so SQLite is enough and has the fewest moving parts."
    },
    {
     "theme": "Hosting",
     "text": "Where should the service run?",
     "options": [
      {
       "label": "Small VPS",
       "detail": "About $5/mo. Public HTTPS is easy and it doesn't depend on your home network."
      },
      {
       "label": "Home server",
       "detail": "No added cost, but reaching it from outside needs a tunnel or open ports, and uptime is only as good as your home network."
      },
      {
       "label": "Serverless",
       "detail": "For example Cloudflare Workers. Almost no ops, but SQLite won't fit, so you'd need a hosted KV or a serverless DB."
      }
     ],
     "recommended": 0,
     "why": "A VPS keeps SQLite simple and is reachable from anywhere."
    },
    {
     "theme": "Expiry",
     "text": "Do links need to expire?",
     "options": [
      {
       "label": "No expiry",
       "detail": "Links live until someone deletes them."
      },
      {
       "label": "Optional per-link expiry",
       "detail": "Whoever creates a link can set an expiry date. Expired links return 410."
      },
      {
       "label": "Mandatory expiry",
       "detail": "Every link expires after a fixed time."
      }
     ],
     "recommended": 0,
     "why": "Internal links are usually meant to last, so expiry can be added later if it's needed."
    }
   ],
   "recommendation": "SQLite, small VPS, no expiry"
  }
 },
 {
  "name": "four-defaults",
  "refused": "context numbers 4 questions",
  "input": {
   "kind": "answer",
   "text": "Accept my four defaults for the parallel-readiness process (\"all defaults\"), or tell me which ones to change.",
   "context": "There is no \"intelligence layer\" anywhere in the repo, so I'm reading it as the agent (Claude/Codex) analyzing the codebase, with git history as hard evidence. (1) What to build: a new fw-* skill, fw-parallel, installed by fw init next to fw-spec/fw-plan, plus a hub entry that runs it in a session with spec_ask-style question cards. That gives both CLI and UI. (2) Evidence: a deterministic `fw readiness` verb that measures merge-conflict hotspots (files touched by many commits or many branches), oversized files, central registries every feature has to edit, gate time and whether tests can be scoped, build-cache sharing across worktrees, and agent docs. The agent ranks these numbers and turns them into recommendations. (3) Gating: the operator approves each recommendation, or says \"all\". Each approved fix becomes a small verified flywheel task run by the worker, so it can happen gradually or all at once and nothing lands unverified. (4) Repeatable: each assessment is saved under the project home with a score, so the next run shows what improved and what's left.",
   "recommendation": "All defaults: the fw-parallel skill plus a hub entry, the `fw readiness` evidence verb, per-recommendation approval feeding worker tasks, and saved assessments with a score."
  }
 },
 {
  "name": "three-last",
  "refused": "context numbers 3 questions",
  "input": {
   "kind": "answer",
   "text": "Three last questions before I write spec 00106 (parallel readiness): how the score is computed, what the hub view shows, and what result you would reject. Reply \"defaults\" or answer by number.",
   "context": "(1) Score. Options: (a) 0-100, each check that applies to this repo's language gets equal weight and pass/fail against a fixed threshold, and checks that don't apply are left out; (b) each language weights its own checks; (c) no single number, only a pass/fail list. I recommend (a). It is deterministic and easy to explain, and a rerun shows exactly which check flipped. (2) Hub. Options: (a) a Readiness view showing the latest score, the findings, past scores, and a Run button that starts a session with /fw-parallel, where approvals arrive as normal Needs-you cards; (b) only a Run button. I recommend (a), so progress is visible over time. (3) The result you'd reject even though it passes. My guess: generic advice (\"add tests\", \"split big files\") that ignores this repo's actual hotspots, or fix tasks that change behavior instead of only restructuring. My defence: every recommendation must cite a measured number from fw readiness, every fix task must keep the repo's existing check green, and the follow-up rerun must show that check flipping. Tell me if there's another failure you care about more. First-version languages: Rust, Go, TypeScript/JavaScript, Python, plus a checks-for-any-repo set for everything else.",
   "recommendation": "defaults: (1a) equal-weight 0-100 score over the checks that apply; (2a) Readiness view plus Run button; (3) recommendations must cite measured evidence, fixes keep the existing check green, and a rerun must show the targeted check flip"
  }
 },
 {
  "name": "shared-memory",
  "refused": null,
  "input": {
   "kind": "decide",
   "text": "Should the readiness memory be shared across all your projects, with outcome-based ranking, or kept to each project separately?",
   "context": "Revised design after your note. There will be no fixed checks. The fw-parallel agent reads the code plus facts measured from the repo: files that tend to change together and collide, and flywheel's own record of parallel friction (landings that hit rebase conflicts, tasks whose files overlapped, slow gates). From that it invents recommendations specific to this repo, and each one has to cite the fact it came from. You approve each one or all of them, and approved ones become verified worker tasks. The fixed-check score is gone too. Progress is measured as real friction: conflicts and parks per landing, before versus after a fix. A memory store records each recommendation, what kind of change it was, the language/stack, whether it landed, and whether friction in that area went down. Future runs feed it to the agent as evidence ranked by what worked. The decision is where that memory lives. Shared across projects learns fastest; for example, a lesson from a Rust repo helps the next Rust repo. It stays on your machine under ~/.flywheel and records only change patterns and measured outcomes, no code.",
   "options": [
    "Shared across all projects (user-level store, ranked by measured outcome)",
    "Per project only",
    "Shared, but a project can opt out"
   ],
   "recommendation": "Shared across all projects (user-level store, ranked by measured outcome)"
  }
 }
]"#;

const TRIAL_CLOSING: &str = r#"I've written a first draft to `$FLYWHEEL_SCRATCH/update.md` but can't finalize it yet. It has three short sections (Shipped, In progress, Risks), and every item is invented placeholder content tagged `[DRAFT]` under a draft banner. No repository files were touched.

Before I can finish it I need three answers from the operator:

1. **Recipients:** who does the email go to? My suggestion is the immediate team plus their manager, because the draft's level of detail fits that group.
2. **Tone:** formal or casual? I'd go casual, since it's an internal weekly team update. If the email is going to leadership or outside the team, say formal.
3. **Risks section:** keep it or drop it? I'd keep it, because flagging blockers early is the main thing a weekly update is for. Drop it if the audience is senior or external and you'd rather raise risks separately.

claude 2: please pass these questions to the operator and send me their reply. Once I have it I'll finalize the file and report back, quoting the reply word for word."#;

fn asked_by(input: &serde_json::Value) -> Option<What> {
    super::claude::hook(
        "PreToolUse",
        &json!({"tool_name": super::claude::ASK_TOOL, "tool_input": input, "tool_use_id": "t1"}),
        0,
    )
    .into_iter()
    .find_map(|d| matches!(d.what, What::Asked { .. }).then_some(d.what))
}

#[test]
fn trial_asks_that_number_questions_in_prose_are_refused_and_the_rest_keep_their_words() {
    use super::ask::ask_problem;
    let trial: Vec<serde_json::Value> = serde_json::from_str(TRIAL_ASKS).unwrap();
    assert_eq!(trial.len(), 14);
    for case in &trial {
        let name = case["name"].as_str().unwrap();
        let input = &case["input"];
        let problem = ask_problem(input);
        match case["refused"].as_str() {
            Some(said) => {
                let problem = problem.unwrap_or_else(|| panic!("{name} was not refused"));
                assert!(problem.starts_with(said), "{name}: {problem}");
                assert!(problem.contains("type"), "{name}: {problem}");
                assert!(asked_by(input).is_none(), "{name}");
            }
            None => {
                assert_eq!(problem, None, "{name}");
                let Some(What::Asked { text, context, .. }) = asked_by(input) else {
                    panic!("{name} made no ask");
                };
                assert_eq!(text, input["text"].as_str().unwrap(), "{name}");
                assert!(!text.contains('\u{2026}'), "{name}");
                if let Some(given) = input["context"].as_str() {
                    assert_eq!(context.as_deref(), Some(given), "{name}");
                }
            }
        }
    }
}

#[test]
fn typed_questions_are_parsed_with_their_fields_and_served_by_type() {
    use super::ask::{ask_problem, recommended_picks};
    use super::event::{QuestionType, TextFormat};
    let input = json!({"kind": "answer", "text": "Set up the laptop profile.",
    "context": "The profile needs these before it is written.\n\n- one\n- two",
    "questions": [
        {"theme": "Shell", "text": "Default shell?", "options": ["bash", "zsh", "fish"], "recommended": 1},
        {"theme": "Targets", "type": "multi", "text": "Which targets?",
         "options": ["linux musl", "linux gnu", "macOS aarch64"], "recommended": [2, 0, 2]},
        {"theme": "Updates", "type": "confirm", "text": "Automatic OS updates?", "recommended": "Yes"},
        {"theme": "Email", "type": "text", "format": "email", "text": "Author email?",
         "placeholder": "you@example.com", "default": "me@example.com"},
        {"theme": "Notes", "type": "text", "text": "Anything else?"},
        {"theme": "sw_vers", "type": "output", "text": "Paste the output.", "command": "sw_vers\nuname -m"}
    ]});
    assert_eq!(ask_problem(&input), None);
    let Some(What::Asked {
        questions, context, ..
    }) = asked_by(&input)
    else {
        panic!("no ask");
    };
    assert_eq!(
        context.as_deref(),
        Some("The profile needs these before it is written.\n\n- one\n- two")
    );
    assert_eq!(questions.len(), 6);
    assert_eq!(questions[0].kind, QuestionType::Choice);
    assert_eq!(questions[0].recommended, Some(1));
    assert_eq!(questions[1].kind, QuestionType::Multi);
    assert_eq!(questions[1].recommended_set, vec![0, 2]);
    assert_eq!(questions[1].recommended, None);
    assert_eq!(questions[2].recommended, Some(0));
    assert!(questions[2].options.is_empty());
    assert_eq!(questions[3].format, Some(TextFormat::Email));
    assert_eq!(questions[3].placeholder.as_deref(), Some("you@example.com"));
    assert_eq!(questions[3].prefill.as_deref(), Some("me@example.com"));
    assert_eq!(questions[4].format, Some(TextFormat::Plain));
    assert_eq!(questions[5].command.as_deref(), Some("sw_vers\nuname -m"));
    assert_eq!(
        recommended_picks(&questions).as_deref(),
        Some("1. zsh; 2. linux musl, macOS aarch64; 3. Yes; 4. me@example.com")
    );
    let served = serde_json::to_value(&questions).unwrap();
    assert_eq!(served[0]["type"], "choice");
    assert_eq!(served[0]["recommended"], 1);
    assert_eq!(served[1]["recommended_set"], json!([0, 2]));
    assert!(served[1].get("recommended").is_none());
    assert_eq!(served[2]["type"], "confirm");
    assert!(served[2].get("options").is_none());
    assert_eq!(served[3]["format"], "email");
    assert_eq!(served[3]["default"], "me@example.com");
    assert_eq!(served[5]["type"], "output");
    assert_eq!(served[5]["command"], "sw_vers\nuname -m");
    let back: Vec<super::event::AskQuestion> = serde_json::from_value(served).unwrap();
    assert_eq!(back, questions);
}

#[test]
fn each_question_type_is_refused_with_how_to_fix_it() {
    use super::ask::ask_problem;
    let ask = |question: serde_json::Value| {
        ask_problem(&json!({"text": "Choices.", "questions": [question]})).unwrap_or_default()
    };
    assert!(ask(json!({"text": "Date?"})).contains("is a choice (the default type)"));
    assert!(ask(json!({"text": "Date?"})).contains("text (a typed value"));
    assert!(ask(json!({"text": "A?", "type": "pick"})).contains("type is one of"));
    assert!(
        ask(json!({"text": "Date?", "type": "text", "options": ["a", "b"]}))
            .contains("leave options out")
    );
    assert!(
        ask(json!({"text": "Out?", "type": "output", "options": ["a", "b"]}))
            .contains("leave options out")
    );
    assert!(
        ask(json!({"text": "When?", "type": "text", "format": "time"}))
            .contains("format is one of")
    );
    assert!(
        ask(json!({"text": "Ok?", "type": "confirm", "options": ["yes", "no"]}))
            .contains("is a confirm")
    );
    assert!(
        ask(json!({"text": "Ok?", "type": "confirm", "recommended": 0}))
            .contains("\"yes\" or \"no\"")
    );
    assert!(
        ask(json!({"text": "Which?", "type": "multi", "options": ["a"]})).contains("2-12 options")
    );
    let thirteen: Vec<String> = (0..13).map(|i| format!("t{i}")).collect();
    assert!(
        ask(json!({"text": "Which?", "type": "multi", "options": thirteen}))
            .contains("2-12 options")
    );
    assert!(
        ask(json!({"text": "Which?", "type": "multi", "options": ["a", "b"], "recommended": [2]}))
            .contains("list of the option indexes")
    );
    assert!(
        ask(json!({"text": "Out?", "type": "output", "command": 3}))
            .contains("command is a string")
    );
    for fine in [
        json!({"text": "Which?", "type": "multi", "options": ["a", "b"]}),
        json!({"text": "Which?", "type": "multi", "options": ["a", "b"], "recommended": []}),
        json!({"text": "Ok?", "type": "confirm"}),
        json!({"text": "Date?", "type": "text", "format": "date"}),
        json!({"text": "Paste.", "type": "output"}),
    ] {
        assert_eq!(ask(fine.clone()), "", "{fine}");
    }
    let decide = json!({"kind": "decide", "text": "Pick a plan.", "options": ["A", "B"],
        "recommendation": "A",
        "context": "Two plans: (1) A keeps the cache and is faster; (2) B drops it and is simpler."});
    assert_eq!(ask_problem(&decide), None);
    let run = json!({"kind": "run", "text": "Run the probe.", "command": "probe",
        "context": "1. It prints the version.\n2. It prints the arch."});
    assert_eq!(ask_problem(&run), None);
}

#[test]
fn a_long_context_keeps_its_start_and_its_lines() {
    let long = format!("Start: the plan.\n\n- **one**\n{}", "word ".repeat(1500));
    let Some(What::Asked { context, .. }) =
        asked_by(&json!({"kind": "answer", "text": "Which?", "context": long}))
    else {
        panic!("no ask");
    };
    let context = context.unwrap();
    assert!(
        context.starts_with("Start: the plan.\n\n- **one**\n"),
        "{context}"
    );
    assert!(context.ends_with('\u{2026}'));
    assert!(context.chars().count() <= super::summary::CONTEXT_CAP);
}

#[test]
fn numbered_questions_in_a_closing_message_become_a_card_of_text_questions() {
    use super::event::QuestionType;
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        0,
        &[
            ("UserPromptSubmit", json!({"prompt": "draft the update"})),
            ("Stop", json!({"last_assistant_message": TRIAL_CLOSING})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "asking");
    let ask = snap.ask.unwrap();
    assert_eq!(ask.source, "inferred");
    assert_eq!(
        ask.text,
        "Before I can finish it I need three answers from the operator."
    );
    let themes: Vec<&str> = ask.questions.iter().map(|q| q.theme.as_str()).collect();
    assert_eq!(themes, ["Recipients", "Tone", "Risks section"]);
    assert!(ask.questions.iter().all(|q| q.kind == QuestionType::Text));
    assert_eq!(ask.questions[1].text, "formal or casual?");
    let context = ask.context.as_deref().unwrap();
    assert!(
        context.starts_with("I've written a first draft"),
        "{context}"
    );
    assert!(
        context.ends_with("No repository files were touched."),
        "{context}"
    );
    for shown_elsewhere in ["Before I can finish", "Recipients", "claude 2:"] {
        assert!(!context.contains(shown_elsewhere), "{context}");
    }
}

fn a_background_subagent(telemetry: &Telemetry, start: i64) {
    hooks(
        telemetry,
        "s",
        start,
        &[
            (
                "SessionStart",
                json!({"session_id": "c1", "source": "startup"}),
            ),
            ("UserPromptSubmit", json!({"prompt": "review it"})),
            (
                "PreToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "spawn1"}),
            ),
            ("SubagentStart", json!({"agent_id": "ag1"})),
            (
                "PostToolUse",
                json!({"tool_name": "Agent", "tool_use_id": "spawn1"}),
            ),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "b1", "agent_id": "ag1"}),
            ),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("background", 1));
}

#[test]
fn a_process_resumed_without_its_end_heard_leaves_no_subagent_behind() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_background_subagent(&telemetry, start);
    hooks(
        &telemetry,
        "s",
        start + 60_000,
        &[(
            "SessionStart",
            json!({"session_id": "c1", "source": "resume"}),
        )],
    );
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Cancelled, true)]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.background, snap.open_tools),
        ("done", 0, 0)
    );
    hooks(
        &telemetry,
        "s",
        start + 70_000,
        &[
            ("UserPromptSubmit", json!({"prompt": "you were relaunched"})),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

#[test]
fn a_process_killed_mid_turn_and_resumed_is_not_left_working() {
    let (_dir, telemetry) = open();
    let start = recent();
    hooks(
        &telemetry,
        "s",
        start,
        &[
            (
                "SessionStart",
                json!({"session_id": "c1", "source": "startup"}),
            ),
            ("UserPromptSubmit", json!({"prompt": "build it"})),
            (
                "PreToolUse",
                json!({"tool_name": "Bash", "tool_use_id": "b1"}),
            ),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "working");
    hooks(
        &telemetry,
        "s",
        start + 60_000,
        &[(
            "SessionStart",
            json!({"session_id": "c1", "source": "resume"}),
        )],
    );
    let detail = telemetry.detail(None, "s").unwrap();
    assert_eq!(
        (detail.snapshot.status.as_str(), detail.snapshot.open_tools),
        ("done", 0)
    );
    assert!(
        detail
            .work
            .iter()
            .all(|w| w.status != WorkStatus::Active && w.doing.is_none()),
        "{:?}",
        detail.work
    );
}

#[test]
fn a_compaction_leaves_a_live_background_subagent_running() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_background_subagent(&telemetry, start);
    hooks(
        &telemetry,
        "s",
        start + 60_000,
        &[(
            "SessionStart",
            json!({"session_id": "c1", "source": "compact"}),
        )],
    );
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Active, false)]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.background, snap.open_tools),
        ("background", 1, 1)
    );
}

#[test]
fn a_resume_after_a_clean_end_keeps_what_the_end_left() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_background_subagent(&telemetry, start);
    hooks(
        &telemetry,
        "s",
        start + 60_000,
        &[
            ("SessionEnd", json!({"reason": "other"})),
            (
                "SessionStart",
                json!({"session_id": "c1", "source": "resume"}),
            ),
        ],
    );
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Cancelled, true)]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("done", 0));
}

fn task_stop(telemetry: &Telemetry, start: i64, task: &str) {
    hooks(
        telemetry,
        "s",
        start,
        &[
            ("UserPromptSubmit", json!({"prompt": "stop it"})),
            (
                "PreToolUse",
                json!({"tool_name": "TaskStop", "tool_use_id": "stop1", "tool_input": {"task_id": task}}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "TaskStop", "tool_use_id": "stop1", "tool_input": {"task_id": task}}),
            ),
            ("Stop", json!({})),
        ],
    );
}

#[test]
fn a_subagent_stopped_with_task_stop_leaves_no_run_behind() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_background_subagent(&telemetry, start);
    task_stop(&telemetry, start + 60_000, "ag1");
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Cancelled, true)]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.background, snap.open_tools),
        ("done", 0, 0)
    );
    hooks(
        &telemetry,
        "s",
        start + 70_000,
        &[("SubagentStop", json!({"agent_id": "ag1"}))],
    );
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Cancelled, true)]);
}

#[test]
fn stopping_a_shell_task_leaves_a_running_subagent_alone() {
    let (_dir, telemetry) = open();
    let start = recent();
    a_background_subagent(&telemetry, start);
    task_stop(&telemetry, start + 60_000, "bash_7");
    assert_eq!(runs_of_ag1(&telemetry), [(WorkStatus::Active, false)]);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.background), ("background", 1));
}

fn background_bash(task: &str, tool_use: &str) -> serde_json::Value {
    json!({
        "tool_name": "Bash",
        "tool_use_id": tool_use,
        "tool_input": {"command": "cargo test -p flywheel-hub", "run_in_background": true},
        "tool_response": {
            "stdout": "", "stderr": "", "interrupted": false,
            "backgroundTaskId": task,
            "backgroundOutputPath": format!("/tmp/claude-1000/p/c/tasks/{task}.output")
        }
    })
}

fn notification(task: &str, tool_use: &str, status: &str) -> String {
    format!(
        "<task-notification>\n<task-id>{task}</task-id>\n<tool-use-id>{tool_use}</tool-use-id>\n\
         <output-file>/tmp/claude-1000/p/c/tasks/{task}.output</output-file>\n<status>{status}</status>\n\
         <summary>Background command \"cargo test\" {status} (exit code 0)</summary>\n</task-notification>"
    )
}

#[test]
fn a_turn_that_ends_waiting_on_a_background_command_is_background_until_its_notification() {
    let (_dir, telemetry) = open();
    let bash = background_bash("bmngejg5b", "toolu_1");
    hooks(
        &telemetry,
        "s",
        10_000,
        &[
            ("UserPromptSubmit", json!({"prompt": "run the suite"})),
            ("PreToolUse", bash.clone()),
            ("PostToolUse", bash),
            (
                "Stop",
                json!({"last_assistant_message": "Still running; I'll pick it up when it finishes."}),
            ),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "background");
    assert_eq!((snap.background, snap.shells), (1, 1));
    let shell = telemetry
        .detail(None, "s")
        .unwrap()
        .work
        .into_iter()
        .find(|w| w.source == WorkSource::Shell)
        .unwrap();
    assert_eq!(shell.parent.as_deref(), Some("t1"));
    assert_eq!(shell.kind.as_deref(), Some("Bash"));
    hooks(
        &telemetry,
        "s",
        30_000,
        &[
            (
                "UserPromptSubmit",
                json!({"prompt": notification("bmngejg5b", "toolu_1", "completed")}),
            ),
            ("Stop", json!({"last_assistant_message": "All green."})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.status, "done");
    assert_eq!((snap.background, snap.shells), (0, 0));
    assert!(serde_json::to_value(&snap).unwrap().get("shells").is_none());
    telemetry.expire_background(40_000 + 3 * 60 * 60 * 1000);
    let done = |id: &str| {
        telemetry
            .detail(None, "s")
            .unwrap()
            .work
            .into_iter()
            .find(|w| w.id == id)
            .unwrap()
            .status
    };
    assert_eq!(
        done("b:bmngejg5b"),
        WorkStatus::Done,
        "an ended command never expires"
    );
    let again = background_bash("bmngejg5b", "toolu_1");
    hooks(
        &telemetry,
        "s",
        20_000 + 3 * 60 * 60 * 1000,
        &[
            ("UserPromptSubmit", json!({"prompt": "next"})),
            ("PostToolUse", again),
            ("PostToolUse", background_bash("b2", "toolu_2")),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(
        (snap.status.as_str(), snap.shells),
        ("background", 1),
        "a replayed start of an ended command stays ended; a new one runs"
    );
    assert_eq!(serde_json::to_value(&snap).unwrap()["shells"], 1);
}

#[test]
fn a_completion_queued_mid_turn_ends_the_command_and_one_queued_while_idle_waits_for_its_turn() {
    let (_dir, telemetry) = open();
    let queued = |task: &str, at: &str| {
        claude::queued_background_ends(
            &json!({"type": "queue-operation", "operation": "enqueue", "timestamp": at,
                    "content": notification(task, "toolu_x", "completed")}),
            0,
        )
    };
    for (kind, operation) in [("queue-operation", "dequeue"), ("user", "enqueue")] {
        assert!(
            claude::queued_background_ends(
                &json!({"type": kind, "operation": operation, "timestamp": "2026-12-10T15:00:05Z",
                        "content": notification("b1", "toolu_x", "completed")}),
                0,
            )
            .is_empty(),
            "{kind} {operation}"
        );
    }
    let t0 = ms_of("2026-12-10T15:00:00Z").unwrap();
    hooks(
        &telemetry,
        "s",
        t0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("PostToolUse", background_bash("b1", "u1")),
            ("PostToolUse", background_bash("b2", "u2")),
        ],
    );
    telemetry.record("s", queued("b1", "2026-12-10T15:00:05Z"));
    telemetry.record("s", claude::hook("Stop", &json!({}), t0 + 10_000));
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.shells), ("background", 1));
    let before = telemetry.events(None, "s", 0, 1000, false).unwrap().len();
    telemetry.record("s", queued("b2", "2026-12-10T15:00:20Z"));
    assert_eq!(
        telemetry.events(None, "s", 0, 1000, false).unwrap().len(),
        before
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "background");
    telemetry.record(
        "s",
        claude::hook(
            "UserPromptSubmit",
            &json!({"prompt": notification("b2", "u2", "failed")}),
            t0 + 20_100,
        ),
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.shells), ("working", 0));
    let failed = telemetry
        .detail(None, "s")
        .unwrap()
        .work
        .into_iter()
        .find(|w| w.id == "b:b2")
        .unwrap();
    assert_eq!(failed.status, WorkStatus::Failed);
    telemetry.record(
        "s",
        claude::hook("PostToolUse", &background_bash("b3", "u3"), t0 + 21_000),
    );
    telemetry.record("s", queued("b3", "2026-12-10T15:00:22Z"));
    assert_eq!(
        telemetry.snapshot("s").unwrap().shells,
        0,
        "a completion queued mid-turn after an earlier rest ends the command at once"
    );
    telemetry.record("s", queued("b4", "2026-12-10T15:00:23Z"));
    for (at, (task, tool_use)) in [("b4", "u4"), ("b5", "u5")].into_iter().enumerate() {
        telemetry.record(
            "s",
            claude::hook(
                "PostToolUse",
                &background_bash(task, tool_use),
                t0 + 24_000 + at as i64,
            ),
        );
    }
    let running: Vec<String> = telemetry
        .detail(None, "s")
        .unwrap()
        .work
        .into_iter()
        .filter(|w| w.source == WorkSource::Shell && w.status == WorkStatus::Active)
        .map(|w| w.id)
        .collect();
    assert_eq!(
        running,
        ["b:b5"],
        "a command whose end came first stays ended; the next one runs"
    );
}

#[test]
fn a_monitor_and_a_stopped_command_end_and_a_lost_one_expires() {
    let (_dir, telemetry) = open();
    let monitor = json!({
        "tool_name": "Monitor", "tool_use_id": "u1",
        "tool_input": {"description": "runs finishing", "timeout_ms": 600000, "command": "tail -f log"},
        "tool_response": {"taskId": "bmon", "timeoutMs": 600000, "persistent": false}
    });
    let t0 = 1_000_000;
    hooks(
        &telemetry,
        "s",
        t0,
        &[
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("PostToolUse", monitor),
            ("PostToolUse", background_bash("bkill", "u2")),
            ("PostToolUse", background_bash("blost", "u3")),
            ("PostToolUse", background_bash("bshell", "u5")),
            (
                "PostToolUse",
                json!({"tool_name": "TaskStop", "tool_use_id": "u4", "tool_input": {"task_id": "bkill"}}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "KillShell", "tool_use_id": "u6", "tool_input": {"shell_id": "bshell"}}),
            ),
            (
                "PostToolUse",
                json!({"tool_name": "TaskGet", "tool_use_id": "u7", "tool_input": {"task_id": "bother"},
                       "tool_response": {"taskId": "bother", "timeoutMs": 1000}}),
            ),
            ("Stop", json!({})),
        ],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.shells), ("background", 2));
    telemetry.expire_background(t0 + 600_000);
    assert_eq!(telemetry.snapshot("s").unwrap().shells, 2);
    telemetry.expire_background(t0 + 630_000);
    assert_eq!(
        telemetry.snapshot("s").unwrap().shells,
        2,
        "a monitor gets a minute past its timeout"
    );
    telemetry.expire_background(t0 + 700_000);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.shells), ("background", 1));
    telemetry.expire_background(t0 + 2 * 60 * 60 * 1000 - 5_000);
    assert_eq!(
        telemetry.snapshot("s").unwrap().shells,
        1,
        "a command without a timeout runs up to two hours"
    );
    telemetry.expire_background(t0 + 2 * 60 * 60 * 1000 + 5_000);
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!((snap.status.as_str(), snap.shells), ("done", 0));
    let work = telemetry.detail(None, "s").unwrap().work;
    let status = |id: &str| work.iter().find(|w| w.id == id).unwrap().status;
    assert_eq!(status("b:bmon"), WorkStatus::Cancelled);
    assert_eq!(status("b:bkill"), WorkStatus::Cancelled);
    assert_eq!(status("b:blost"), WorkStatus::Cancelled);
    assert_eq!(status("b:bshell"), WorkStatus::Cancelled);
    assert!(work.iter().all(|w| w.id != "b:bother"));
}

#[test]
fn a_restart_ends_background_commands_with_their_process() {
    let (_dir, telemetry) = open();
    hooks(
        &telemetry,
        "s",
        10_000,
        &[
            (
                "SessionStart",
                json!({"session_id": "c1", "source": "startup"}),
            ),
            ("UserPromptSubmit", json!({"prompt": "go"})),
            ("PostToolUse", background_bash("b1", "u1")),
            ("Stop", json!({})),
        ],
    );
    assert_eq!(telemetry.snapshot("s").unwrap().status, "background");
    hooks(
        &telemetry,
        "s",
        20_000,
        &[(
            "SessionStart",
            json!({"session_id": "c1", "source": "resume"}),
        )],
    );
    let snap = telemetry.snapshot("s").unwrap();
    assert_eq!(snap.shells, 0);
    assert_ne!(snap.status, "background");
}
