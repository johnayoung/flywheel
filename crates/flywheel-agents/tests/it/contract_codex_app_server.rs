use crate::common;

use common::{ScenarioBuilder, fake_codex};
use flywheel_agents::codex::{CodexAdapter, build_app_server_plan, build_cli_plan};
use flywheel_agents::{
    ActiveRun, AgentAdapter, AgentRuntime, ApprovalDecision, CompletedRun, DiscoveryContext,
    EventType, MemorySink, PermissionPolicy, RunOptions, StdinPlan, StopReason,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(20);

fn scenario(dir: &Path, name: &str) -> ScenarioBuilder {
    ScenarioBuilder::codex(fake_codex(dir), name, dir.to_path_buf())
}

async fn run_with(builder: ScenarioBuilder, options: RunOptions) -> (CompletedRun, MemorySink) {
    let sink = MemorySink::new();
    let options = options.with_sink(Arc::new(sink.clone()));
    let run = tokio::time::timeout(BOUND, async {
        AgentRuntime::new()
            .run(builder.request(), options)
            .await
            .expect("run starts")
    })
    .await
    .expect("run finishes within the bound");
    (run, sink)
}

async fn run(builder: ScenarioBuilder) -> (CompletedRun, MemorySink) {
    run_with(builder, RunOptions::default()).await
}

async fn working(builder: ScenarioBuilder) -> ActiveRun {
    let mut active = AgentRuntime::new()
        .start(builder.request(), RunOptions::default())
        .await
        .unwrap();
    while let Some(event) = active.events.recv().await {
        if event.kind == EventType::AssistantMessage {
            return active;
        }
    }
    panic!("the agent never spoke");
}

fn sent(dir: &Path, method: &str) -> Value {
    let log = std::fs::read_to_string(dir.join("received.jsonl")).unwrap();
    log.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["method"] == method)
        .unwrap_or_else(|| panic!("{method} was not sent:\n{log}"))["params"]
        .clone()
}

fn warnings(sink: &MemorySink) -> Vec<String> {
    sink.events_of(EventType::Warning)
        .iter()
        .filter_map(|event| event.str_field("message").map(str::to_string))
        .collect()
}

async fn refused(builder: ScenarioBuilder) -> String {
    let err = AgentRuntime::new()
        .run(builder.request(), RunOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unsupported_capability");
    err.to_string()
}

#[tokio::test]
async fn handshake_sends_policy_with_the_turn_so_codex_persists_no_trust() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "happy")
        .option("effort", json!("low"))
        .option("append_system_prompt", json!("be brief"))
        .option("system_prompt", json!("you are a worker"));
    let (done, _) = run(builder).await;
    assert_eq!(done.stop.reason, StopReason::Completed);
    let thread = sent(dir.path(), "thread/start");
    assert!(thread.get("sandbox").is_none() && thread.get("approvalPolicy").is_none());
    assert_eq!(thread["developerInstructions"], "be brief");
    assert_eq!(thread["baseInstructions"], "you are a worker");
    assert_eq!(thread["config"]["features.step_model_switching"], true);
    let turn = sent(dir.path(), "turn/start");
    assert_eq!(turn["approvalPolicy"], "never");
    assert_eq!(turn["sandboxPolicy"]["type"], "dangerFullAccess");
    assert_eq!(turn["effort"], "low");
    assert_eq!(turn["input"][0]["text"], "exercise the fake agent");
}

#[tokio::test]
async fn permission_policies_map_to_sandbox_and_approval() {
    for (policy, approval, sandbox) in [
        (PermissionPolicy::Auto, "never", "dangerFullAccess"),
        (PermissionPolicy::Supervised, "on-request", "workspaceWrite"),
        (PermissionPolicy::ReadOnly, "never", "readOnly"),
        (PermissionPolicy::Plan, "never", "readOnly"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let builder = scenario(dir.path(), "happy")
            .policy(policy)
            .option("add_dirs", json!(["/extra", "sibling"]));
        let (_, sink) = run(builder).await;
        let turn = sent(dir.path(), "turn/start");
        assert_eq!(turn["approvalPolicy"], approval);
        assert_eq!(turn["approvalsReviewer"], "user");
        assert_eq!(turn["sandboxPolicy"]["type"], sandbox);
        let dropped = warnings(&sink).iter().any(|w| w.contains("add_dirs"));
        assert_eq!(dropped, sandbox == "readOnly", "{policy}");
        if policy == PermissionPolicy::Supervised {
            assert_eq!(
                turn["sandboxPolicy"]["writableRoots"],
                json!(["/extra", dir.path().join("sibling")])
            );
        }
        let mode = turn.pointer("/collaborationMode/mode");
        assert_eq!(mode.is_some(), policy == PermissionPolicy::Plan);
    }
}

#[tokio::test]
async fn plan_mode_answer_is_the_final_text() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "plan").policy(PermissionPolicy::Plan)).await;
    assert_eq!(done.final_text, "1. do it");
}

#[tokio::test]
async fn interrupt_ends_the_turn_as_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "interrupt")).await;
    let control = active.control.clone().unwrap();
    control.interrupt().await.unwrap();
    let done = active.finish().await;
    assert_eq!(done.stop.reason, StopReason::Cancelled);
    assert_eq!(done.stop.native.as_deref(), Some("turn.interrupted"));
    assert_eq!(done.exit.returncode, Some(0));
    assert_eq!(
        sent(dir.path(), "turn/interrupt"),
        json!({"threadId": "codex-1", "turnId": "turn-1"})
    );
    assert_eq!(
        control.interrupt().await.unwrap_err().code(),
        "control_request_failed"
    );
}

#[tokio::test]
async fn message_injection_steers_the_running_turn() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "control")).await;
    let control = active.control.clone().unwrap();
    let context = control.context_usage().await.unwrap();
    assert_eq!(context["totalTokens"], 14);
    assert_eq!(context["maxTokens"], 1000);
    let err = control
        .set_permission_policy(PermissionPolicy::Auto)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unsupported_capability");
    control.inject_message("look here".into()).await.unwrap();
    let done = active.finish().await;
    assert_eq!(done.final_text, "working turn/steer:look here");
    assert_eq!(sent(dir.path(), "turn/steer")["expectedTurnId"], "turn-1");
}

#[tokio::test]
async fn model_change_applies_to_the_running_turn() {
    for (asked, applied) in [(Some("gpt-other"), "gpt-other"), (None, "gpt-fake")] {
        let dir = tempfile::tempdir().unwrap();
        let active = working(scenario(dir.path(), "control")).await;
        let control = active.control.clone().unwrap();
        control.set_model(asked.map(String::from)).await.unwrap();
        let done = active.finish().await;
        assert_eq!(
            done.final_text,
            format!("working turn/settings/update:{applied}")
        );
    }
}

#[tokio::test]
async fn a_refused_control_reaches_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "steer_refused")).await;
    let control = active.control.clone().unwrap();
    let err = control.inject_message("late".into()).await.unwrap_err();
    assert!(err.to_string().contains("no active turn to steer"), "{err}");
    assert_eq!(active.finish().await.stop.reason, StopReason::Completed);
}

#[tokio::test]
async fn approvals_go_through_the_resolver() {
    let deny = |interrupt| ApprovalDecision::Deny {
        message: "no".into(),
        interrupt,
    };
    let allow = |updated_input| ApprovalDecision::Allow { updated_input };
    for (decision, answer) in [
        (allow(None), "accept"),
        (allow(Some(json!({"command": "ls"}))), "decline"),
        (deny(false), "decline"),
        (deny(true), "cancel"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let options = RunOptions::default().with_approval_resolver(Arc::new(move |request| {
            assert_eq!(request.tool_name, "command_execution");
            assert_eq!(request.tool_input["command"], "git push");
            assert_eq!(request.tool_use_id.as_deref(), Some("cmd-1"));
            let decision = decision.clone();
            Box::pin(async move { decision })
        }));
        let (done, sink) = run_with(scenario(dir.path(), "approval"), options).await;
        assert_eq!(done.final_text, format!("approval:{answer}"));
        assert_eq!(sink.events_of(EventType::ApprovalRequested).len(), 1);
        assert_eq!(sink.events_of(EventType::ApprovalResolved).len(), 1);
        let denied = usize::from(answer != "accept");
        assert_eq!(done.permission_denials.len(), denied);
        for denial in &done.permission_denials {
            assert_eq!(denial.detail["denial"]["tool_name"], "command_execution");
        }
    }
}

#[tokio::test]
async fn a_silent_resolver_is_a_denial() {
    let dir = tempfile::tempdir().unwrap();
    let options = RunOptions::default().with_approval_resolver(Arc::new(|_| {
        Box::pin(async { std::future::pending().await })
    }));
    let builder = scenario(dir.path(), "approval").option("approval_timeout_seconds", json!(0.2));
    let (done, _) = run_with(builder, options).await;
    assert_eq!(done.final_text, "approval:decline");
}

#[tokio::test]
async fn an_unsupported_server_request_is_refused_not_left_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let (done, sink) = run(scenario(dir.path(), "unsupported")).await;
    assert_eq!(done.final_text, "refused");
    assert!(warnings(&sink)[0].contains("item/tool/call"));
}

#[tokio::test]
async fn resume_and_fork_count_only_this_turn() {
    for (fork, method, session) in [
        (false, "thread/resume", "codex-1"),
        (true, "thread/fork", "codex-fork"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let builder = scenario(dir.path(), "resumed")
            .option("resume", json!("codex-1"))
            .option("fork_session", json!(fork));
        let (done, _) = run(builder).await;
        assert_eq!(done.native_session_id.as_deref(), Some(session));
        assert_eq!(sent(dir.path(), method)["threadId"], "codex-1");
        let usage = done.usage.unwrap();
        assert_eq!(usage["input_tokens"], 7);
        assert_eq!(usage["cache_read_input_tokens"], 4);
        assert_eq!(usage["output_tokens"], 3);
        assert_eq!(done.num_turns, Some(1));
    }
}

#[tokio::test]
async fn a_handshake_refusal_is_a_startup_failure() {
    for (name, reason) in [
        ("bad_start", "no such client"),
        ("unknown_thread", "no rollout found"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let builder = scenario(dir.path(), name).option("resume", json!("gone"));
        let (done, _) = run(builder).await;
        let failure = done.failure.unwrap();
        assert_eq!(failure.error_type, "agent_startup_failed");
        assert!(failure.message.contains(reason), "{}", failure.message);
        let lost = done
            .fault
            .is_some_and(|fault| fault.kind == "conversation_lost");
        assert_eq!(lost, name == "unknown_thread", "{name}");
    }
}

#[tokio::test]
async fn an_unusable_frame_fails_the_run_instead_of_hanging_it() {
    for (name, error_type, reason) in [
        ("no_result", "agent_protocol_error", "without a result"),
        ("truncated_end", "agent_protocol_error", "turn/completed"),
        ("silent", "agent_startup_failed", "handshake"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let grace = if name == "silent" { 0.3 } else { 60.0 };
        let builder = scenario(dir.path(), name).option("handshake_timeout_seconds", json!(grace));
        let (done, sink) = run(builder).await;
        let failure = done.failure.unwrap();
        assert_eq!(failure.error_type, error_type, "{name}");
        assert!(failure.message.contains(reason), "{}", failure.message);
        assert!(warnings(&sink).is_empty(), "{:?}", warnings(&sink));
        if name == "truncated_end" {
            assert_eq!(done.final_text, "half an answer");
        }
    }
}

#[tokio::test]
async fn the_handshake_deadline_does_not_bound_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "control").option("handshake_timeout_seconds", json!(2.0));
    let mut active = working(builder).await;
    let past = tokio::time::timeout(Duration::from_millis(2500), active.events.recv()).await;
    assert!(past.is_err(), "{past:?}");
    let control = active.control.clone().unwrap();
    control.inject_message("on".into()).await.unwrap();
    let done = active.finish().await;
    assert!(done.failure.is_none(), "{:?}", done.failure);
}

#[tokio::test]
async fn an_error_reported_only_by_the_turn_end_keeps_its_message() {
    let dir = tempfile::tempdir().unwrap();
    let (done, sink) = run(scenario(dir.path(), "late_failure")).await;
    let fault = done.fault.unwrap();
    assert_eq!(fault.kind, "infra");
    assert_eq!(fault.message, "Codex: the model is overloaded");
    assert_eq!(sink.events_of(EventType::Error).len(), 1);
    let dir = tempfile::tempdir().unwrap();
    let (_, sink) = run(scenario(dir.path(), "turn_failed")).await;
    assert_eq!(sink.events_of(EventType::Error).len(), 1);
}

#[tokio::test]
async fn a_subagent_thread_neither_speaks_for_nor_ends_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "subagent")).await;
    assert_eq!(done.final_text, "parent text");
    assert_eq!(done.num_turns, Some(1));
    let usage = done.usage.unwrap();
    assert_eq!(usage["input_tokens"], 7 + 7);
    assert_eq!(usage["output_tokens"], 3 + 5);
}

#[tokio::test]
async fn the_turn_limit_interrupts_the_next_response() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "max_turns").max_turns(2)).await;
    assert_eq!(done.stop.reason, StopReason::MaxTurns);
    assert_eq!(done.num_turns, Some(2));
    assert_eq!(done.final_text, "r1 r2 ");
}

#[tokio::test]
async fn rate_limits_are_reported_from_the_read_and_the_push() {
    let dir = tempfile::tempdir().unwrap();
    let (done, sink) = run(scenario(dir.path(), "rate_limits")).await;
    assert!(done.fault.is_none());
    let events = sink.events_of(EventType::RateLimited);
    assert!(!events.is_empty());
    assert!(
        events
            .iter()
            .any(|e| e.native_type.as_deref() == Some("account/rateLimits/read"))
    );
}

#[tokio::test]
async fn a_limit_without_a_reset_time_asks_codex_for_it() {
    let dir = tempfile::tempdir().unwrap();
    for (name, resets_at) in [
        ("limit_reread", Some(1_751_990_400.0)),
        ("limit_undated", None),
        ("other_limit", None),
        ("own_limit", Some(1_751_990_400.0)),
    ] {
        let (done, _) = run(scenario(dir.path(), name)).await;
        assert_eq!(done.fault.unwrap().kind, "session_limit", "{name}");
        let rejected: Vec<_> = done
            .rate_limit_events
            .iter()
            .filter(|event| event.status.as_deref() == Some("rejected"))
            .collect();
        assert!(!rejected.is_empty(), "{name}");
        assert_eq!(
            rejected.last().unwrap().resets_at_epoch,
            resets_at,
            "{name}"
        );
    }
}

#[tokio::test]
async fn an_unauthorized_turn_is_an_authentication_fault() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "unauthorized")).await;
    assert_eq!(done.fault.unwrap().kind, "auth");
}

#[tokio::test]
async fn partial_messages_stream_only_on_request() {
    for (wanted, deltas) in [(true, 1), (false, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let builder =
            scenario(dir.path(), "deltas").option("include_partial_messages", json!(wanted));
        let (done, sink) = run(builder).await;
        assert_eq!(done.final_text, "partial");
        assert_eq!(sink.events_of(EventType::AssistantDelta).len(), deltas);
        let muted = sent(dir.path(), "initialize");
        let muted = muted["capabilities"]["optOutNotificationMethods"].to_string();
        assert_eq!(muted.contains("item/agentMessage/delta"), !wanted);
    }
}

#[tokio::test]
async fn exit_grace_bounds_a_server_that_lingers() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let builder = scenario(dir.path(), "linger").option("exit_grace_seconds", json!(0.3));
    let (done, _) = run(builder).await;
    assert_eq!(done.final_text, "done");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn mcp_servers_are_translated_and_strict_disables_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".mcp.json"),
        json!({"mcpServers": {
            "wanted": {"type": "stdio", "command": "srv", "args": ["-x"],
                       "env": {"TOKEN": "${TOKEN}", "MODE": "fast"}},
            "unasked": {"command": "no"},
        }})
        .to_string(),
    )
    .unwrap();
    let builder = scenario(dir.path(), "happy")
        .option("mcp_servers", json!(["wanted"]))
        .option("mcp_strict", json!(true));
    run(builder).await;
    let config = sent(dir.path(), "thread/start")["config"].clone();
    assert_eq!(
        config["mcp_servers"],
        json!({
            "stray": {"enabled": false},
            "wanted": {"command": "srv", "args": ["-x"], "env_vars": ["TOKEN"], "env": {"MODE": "fast"}},
        })
    );
    assert_eq!(config["features.apps"], false);
}

#[tokio::test]
async fn options_codex_cannot_honour_are_refused() {
    for (key, value) in [
        ("agents", json!({"a": {"prompt": "x"}})),
        ("disallowed_tools", json!(["Bash"])),
        ("tools", json!(["Read"])),
        ("sandbox_exec", json!({"enabled": true})),
        ("hooks", json!({"Stop": []})),
        ("settings", json!("{}")),
        ("session_id", json!("x")),
        ("continue_conversation", json!(true)),
        ("max_budget_usd", json!(1.0)),
        ("fork_session", json!(true)),
        ("mcp_servers", json!({"s": {"type": "sse", "url": "u"}})),
        ("mcp_servers", json!({"s": {"command": "${HOME}/x"}})),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let message = refused(scenario(dir.path(), "happy").option(key, value)).await;
        assert!(
            message.contains(key) || message.contains("MCP server"),
            "{message}"
        );
    }
    for (key, value) in [("mcp_strict", json!(true)), ("system_prompt", json!("x"))] {
        let dir = tempfile::tempdir().unwrap();
        let builder = scenario(dir.path(), "happy")
            .option("transport", json!("exec"))
            .option(key, value);
        assert!(refused(builder).await.contains(key));
    }
}

#[tokio::test]
async fn options_without_an_effect_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "happy")
        .option("allowed_tools", json!(["Read"]))
        .option("skills", json!(["one"]))
        .option("no_such_option", json!(1));
    let (_, sink) = run(builder).await;
    let reported = warnings(&sink).join("\n");
    for key in ["allowed_tools", "skills", "no_such_option"] {
        assert!(reported.contains(key), "{key} missing from {reported}");
    }
    let dir = tempfile::tempdir().unwrap();
    let quiet = scenario(dir.path(), "happy").option("skills", json!("all"));
    assert!(warnings(&run(quiet).await.1).is_empty());
    let dir = tempfile::tempdir().unwrap();
    let exec = scenario(dir.path(), "happy")
        .option("transport", json!("cli"))
        .max_turns(5);
    assert!(warnings(&run(exec).await.1)[0].contains("max_turns 5 is not enforced"));
}

#[tokio::test]
async fn exec_resumes_with_flags_before_the_verb_and_omits_thread_totals() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "argv")
        .option("transport", json!("exec"))
        .option("effort", json!("low"))
        .option("append_system_prompt", json!("say \"hi\"\nthen stop"))
        .option("resume", json!("codex-1"));
    let (done, sink) = run(builder).await;
    assert!(done.usage.is_none());
    assert!(warnings(&sink)[0].contains("usage is omitted"));
    let argv = std::fs::read_to_string(dir.path().join("argv.txt")).unwrap();
    assert!(argv.contains("model_reasoning_effort=\"low\""), "{argv}");
    assert!(argv.contains(r#"developer_instructions="say \"hi\"\nthen stop""#));
    assert!(argv.ends_with("resume\ncodex-1\n-\n"), "{argv}");
}

#[test]
fn plans_differ_only_in_verb_and_stdin() {
    let builder = || {
        ScenarioBuilder::codex("/fake.sh".into(), "happy", "/tmp/workdir".into())
            .option("extra_cli_args", json!(["--profile", "ci"]))
            .request()
    };
    let server = build_app_server_plan(&builder()).unwrap();
    assert_eq!(
        server.argv,
        ["/bin/sh", "/fake.sh", "app-server", "--profile", "ci"].map(String::from)
    );
    assert_eq!(server.stdin, StdinPlan::Open);
    let exec = build_cli_plan(&builder()).unwrap();
    assert_eq!(exec.cwd, server.cwd);
    assert_eq!(exec.environment, server.environment);
}

#[tokio::test]
async fn model_discovery_pages_and_hides() {
    let dir = tempfile::tempdir().unwrap();
    let script = fake_codex(dir.path());
    let discover = |scenario: &str| {
        let command = [
            "/usr/bin/env",
            scenario,
            "/bin/sh",
            script.to_str().unwrap(),
        ];
        let adapter = CodexAdapter::new().with_command(command.map(String::from).to_vec());
        let working_directory = Some(dir.path().to_path_buf());
        async move {
            adapter
                .discover_options(DiscoveryContext { working_directory })
                .await
        }
    };
    let found = discover("FAKE_CODEX_SCENARIO=models").await;
    assert!(found.warnings.is_empty(), "{:?}", found.warnings);
    let ids: Vec<&str> = found.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["m-a", "m-b"]);
    let efforts: Vec<&str> = found.models[0]
        .reasoning_options
        .iter()
        .map(|r| r.id.as_str())
        .collect();
    assert_eq!(efforts, ["low", "high"]);
    let failed = discover("FAKE_CODEX_SCENARIO=bad_start").await;
    assert!(failed.models.is_empty());
    assert!(failed.warnings[0].contains("no such client"));
}

async fn priced(builder: ScenarioBuilder) -> (CompletedRun, MemorySink) {
    let sink = MemorySink::new();
    let runtime = AgentRuntime::new().with_prices(Arc::new(|model, tokens| {
        (model == "gpt-fake").then_some(tokens.input as f64)
    }));
    let run = runtime
        .run(
            builder.request(),
            RunOptions::default().with_sink(Arc::new(sink.clone())),
        )
        .await
        .unwrap();
    (run, sink)
}

#[tokio::test]
async fn a_priced_run_estimates_its_own_responses_and_its_subagents() {
    for (name, resume, usd) in [
        ("happy", false, 11.0),
        ("subagent", false, 18.0),
        ("resumed", true, 11.0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = scenario(dir.path(), name);
        if resume {
            builder = builder.option("resume", json!("codex-1"));
        }
        let (run, sink) = priced(builder).await;
        assert_eq!(run.total_cost_usd, Some(usd), "{name}");
        assert!(run.cost_estimated, "{name}");
        let finished = &sink.events_of(EventType::SessionFinished)[0].payload;
        assert_eq!(finished["total_cost_usd"], json!(usd), "{name}");
        assert_eq!(finished["cost_estimated"], json!(true), "{name}");
    }
}

#[tokio::test]
async fn a_run_cut_short_still_estimates_what_it_used() {
    let dir = tempfile::tempdir().unwrap();
    let (run, _) = priced(scenario(dir.path(), "interrupt").timeout(1.0)).await;
    assert_eq!(run.failure.unwrap().error_type, "timeout");
    assert_eq!(run.total_cost_usd, Some(11.0));
    assert!(run.cost_estimated);
}

#[tokio::test]
async fn a_model_changed_mid_turn_is_priced_as_the_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = AgentRuntime::new().with_prices(Arc::new(|model, _| {
        Some(if model == "gpt-new" { 100.0 } else { 1.0 })
    }));
    let mut active = runtime
        .start(
            scenario(dir.path(), "model_change").request(),
            RunOptions::default(),
        )
        .await
        .unwrap();
    while let Some(event) = active.events.recv().await {
        if event.kind == EventType::AssistantMessage {
            break;
        }
    }
    let control = active.control.clone().unwrap();
    control.set_model(Some("gpt-new".into())).await.unwrap();
    assert_eq!(active.finish().await.total_cost_usd, Some(101.0));
}
