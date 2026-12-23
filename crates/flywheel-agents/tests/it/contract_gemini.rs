use crate::common;

use common::{ScenarioBuilder, fake_agy};
use flywheel_agents::gemini::{GeminiAdapter, build_acp_plan};
use flywheel_agents::{
    ActiveRun, AgentAdapter, AgentRuntime, ApprovalDecision, AuthenticationPolicy, CompletedRun,
    DiscoveryContext, EventType, MemorySink, PermissionPolicy, RunOptions, StdinPlan, StopReason,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const BOUND: Duration = Duration::from_secs(20);
const LOW: &str = "gemini-4-hydrogen-low";
const FAMILY: &str = "gemini-4-hydrogen";

fn scenario(dir: &Path, name: &str) -> ScenarioBuilder {
    ScenarioBuilder::gemini(fake_agy(dir), name, dir.to_path_buf())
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

fn frames(dir: &Path) -> Vec<Value> {
    let log = std::fs::read_to_string(dir.join("received.jsonl")).unwrap();
    log.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn methods(dir: &Path) -> Vec<String> {
    frames(dir)
        .iter()
        .filter_map(|frame| frame["method"].as_str().map(str::to_string))
        .collect()
}

fn sent(dir: &Path, method: &str) -> Value {
    frames(dir)
        .into_iter()
        .find(|frame| frame["method"] == method)
        .unwrap_or_else(|| panic!("{method} was not sent"))["params"]
        .clone()
}

fn messages(sink: &MemorySink, kind: EventType) -> Vec<String> {
    sink.events_of(kind)
        .iter()
        .filter_map(|event| event.str_field("message").map(str::to_string))
        .collect()
}

#[tokio::test]
async fn happy_path() {
    let dir = tempfile::tempdir().unwrap();
    let (run, sink) = run(scenario(dir.path(), "happy")).await;
    assert_eq!(run.final_text, "Hello from gemini. All done.");
    assert_eq!(run.stop.reason, StopReason::Completed);
    assert_eq!(run.stop.native.as_deref(), Some("end_turn"));
    assert!(!run.stop.is_error && !run.stop.pending_tool_use);
    let usage = run.usage.clone().unwrap();
    assert_eq!(usage["input_tokens"], 30);
    assert_eq!(usage["output_tokens"], 6);
    assert_eq!(usage["cache_read_input_tokens"], 9);
    assert_eq!(run.num_turns, Some(3));
    assert_eq!(run.total_cost_usd, None);
    assert_eq!(run.native_session_id.as_deref(), Some("agy-1"));
    assert!(run.failure.is_none() && run.fault.is_none());
    assert_eq!(run.exit.returncode, Some(0));
    let names: Vec<&str> = run
        .tool_interactions
        .iter()
        .map(|tool| tool.tool_name.as_str())
        .collect();
    assert_eq!(names, ["run_command", "edit_file", "mcp:srv.look"]);
    let command = &run.tool_interactions[0];
    assert_eq!(json!(command.tool_input), json!({"CommandLine": "echo hi"}));
    let result = command.result.as_ref().unwrap();
    assert_eq!(result.is_error, Some(false));
    assert_eq!(result.content, Some(json!("hi\n")));
    let lookup = &run.tool_interactions[2];
    assert_eq!(json!(lookup.tool_input), json!({"q": 1}));
    assert_eq!(
        lookup.result.as_ref().unwrap().content,
        Some(json!("found"))
    );
    let changed = sink.events_of(EventType::FileChanged);
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].str_field("path"), Some("src/app.py"));
    assert_eq!(sink.events_of(EventType::Thought).len(), 1);
    assert!(messages(&sink, EventType::Warning).is_empty());
    assert!(!dir.path().join("usage.txt").exists());
}

#[tokio::test]
async fn sequences_and_sources() {
    let dir = tempfile::tempdir().unwrap();
    let (_, sink) = run(scenario(dir.path(), "happy")).await;
    let (raw, events) = (sink.raw(), sink.events());
    let mut merged: Vec<u64> = raw
        .iter()
        .map(|e| e.sequence)
        .chain(events.iter().map(|e| e.sequence))
        .collect();
    merged.sort_unstable();
    assert_eq!(merged, (1..=merged.len() as u64).collect::<Vec<_>>());
    assert!(events.iter().all(|e| e.source == "gemini"));
    assert!(raw.iter().all(|e| e.adapter_id == "gemini"));
}

#[tokio::test]
async fn a_failing_command_is_a_tool_error() {
    let dir = tempfile::tempdir().unwrap();
    let (run, _) = run(scenario(dir.path(), "tool_error")).await;
    assert_eq!(run.stop.reason, StopReason::Completed);
    let result = run.tool_interactions[0].result.clone().unwrap();
    assert_eq!(result.is_error, Some(true));
}

#[tokio::test]
async fn the_answer_is_what_follows_a_command_agy_waited_for() {
    let dir = tempfile::tempdir().unwrap();
    let (run, _) = run(scenario(dir.path(), "backgrounded")).await;
    assert_eq!(run.final_text, "Waiting for it.All done.");
    assert_eq!(run.last_segment_text, "All done.");
}

#[tokio::test]
async fn malformed_lines_become_raw_and_run_completes() {
    let dir = tempfile::tempdir().unwrap();
    let (run, sink) = run(scenario(dir.path(), "malformed")).await;
    assert!(run.failure.is_none());
    assert_eq!(run.stop.reason, StopReason::Completed);
    assert_eq!(run.final_text, "before garbage after garbage");
    let raw = sink.events_of(EventType::Raw);
    for native in ["mystery", "quantum_flux"] {
        assert!(raw.iter().any(|e| e.native_type.as_deref() == Some(native)));
    }
    assert!(raw.len() >= 6);
}

#[tokio::test]
async fn a_crash_mid_turn_is_an_agent_exit() {
    let dir = tempfile::tempdir().unwrap();
    let (crashed, _) = run(scenario(dir.path(), "crash")).await;
    let failure = crashed.failure.unwrap();
    assert_eq!(failure.error_type, "agent_exit");
    assert_eq!(failure.exit_code, Some(3));
    assert!(failure.stderr.unwrap().contains("fatal explosion"));
    assert_eq!(crashed.stop.reason, StopReason::Unknown);
    assert_eq!(crashed.final_text, "partial");
    assert!(crashed.fault.is_none());
    let (limited, _) = run(scenario(dir.path(), "crash_limit")).await;
    assert_eq!(limited.fault.unwrap().kind, "session_limit");
}

#[tokio::test]
async fn working_directory_and_environment_respected() {
    let dir = tempfile::tempdir().unwrap();
    let (at, _) = run(scenario(dir.path(), "cwd")).await;
    assert_eq!(
        std::fs::canonicalize(&at.final_text).unwrap(),
        std::fs::canonicalize(dir.path()).unwrap()
    );
    for (auth, key) in [
        (AuthenticationPolicy::AccountPreferred, "k"),
        (AuthenticationPolicy::AccountOnly, "unset"),
    ] {
        let builder = scenario(dir.path(), "env")
            .env("TEST_MARKER", "m")
            .env("GEMINI_API_KEY", "k")
            .auth(auth);
        let (run, _) = run(builder).await;
        assert_eq!(
            run.final_text,
            format!("marker=m; api_key={key}; update=true")
        );
    }
}

#[tokio::test]
async fn cancel_kills_the_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let mut active = AgentRuntime::new()
        .start(
            scenario(dir.path(), "grandchild").request(),
            RunOptions::default(),
        )
        .await
        .unwrap();
    let cancel = active.cancel.clone();
    let pid_file = dir.path().join("grandchild.pid");
    let watcher = tokio::spawn(async move {
        let pid = common::read_pid_file(&pid_file, BOUND).await;
        cancel.cancel();
        pid
    });
    while active.events.recv().await.is_some() {}
    let run = active.finish().await;
    assert_eq!(run.failure.unwrap().error_type, "cancelled");
    let pid = watcher.await.unwrap();
    assert!(common::wait_dead(pid, Duration::from_secs(10)).await);
}

#[tokio::test]
async fn permission_policy_decides_the_launch_flag() {
    for (policy, bypass) in [
        (PermissionPolicy::Auto, true),
        (PermissionPolicy::Supervised, false),
    ] {
        let builder = ScenarioBuilder::gemini("/fake.sh".into(), "happy", "/tmp/workdir".into())
            .policy(policy);
        let plan = build_acp_plan(&builder.request()).unwrap();
        assert_eq!(plan.stdin, StdinPlan::Open);
        assert_eq!(plan.argv[2], "acp");
        let flag = "--dangerously-skip-permissions".to_string();
        assert_eq!(plan.argv.contains(&flag), bypass);
        let own_settings = ["--cli_dir_name", "flywheel-supervised"].map(String::from);
        assert_eq!(plan.argv.windows(2).any(|w| w == own_settings), !bypass);
        assert_eq!(plan.environment["AGY_CLI_DISABLE_AUTO_UPDATE"], "true");
    }
    for policy in [PermissionPolicy::Plan, PermissionPolicy::ReadOnly] {
        let builder = ScenarioBuilder::gemini("/fake.sh".into(), "happy", "/tmp/workdir".into())
            .policy(policy);
        let err = build_acp_plan(&builder.request()).unwrap_err();
        assert_eq!(err.code(), "unsupported_capability");
        assert!(err.to_string().contains("policy"), "{err}");
    }
}

#[tokio::test]
async fn model_and_effort_are_set_before_the_prompt_on_every_open() {
    for (options, open) in [
        (vec![], "session/new"),
        (vec![("resume", json!("agy-1"))], "session/resume"),
        (
            vec![("resume", json!("agy-1")), ("fork_session", json!(true))],
            "session/fork",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut builder = scenario(dir.path(), "resumed")
            .option("effort", json!("low"))
            .option("append_system_prompt", json!("be brief"))
            .option("add_dirs", json!(["/extra", "sibling"]));
        for (key, value) in options {
            builder = builder.option(key, value);
        }
        let mut request = builder.request();
        request.configuration.model_id = Some(FAMILY.into());
        let run = AgentRuntime::new()
            .run(request, RunOptions::default())
            .await
            .unwrap();
        assert_eq!(run.stop.reason, StopReason::Completed);
        let set = "session/set_config_option";
        assert_eq!(
            methods(dir.path()),
            ["initialize", open, set, set, "session/prompt"]
        );
        let settings: Vec<Value> = frames(dir.path())
            .into_iter()
            .filter(|frame| frame["method"] == set)
            .map(|frame| json!([frame["params"]["configId"], frame["params"]["value"]]))
            .collect();
        assert_eq!(
            settings,
            [json!(["model", FAMILY]), json!(["thought_level", "low"])]
        );
        let opened = sent(dir.path(), open);
        assert_eq!(
            opened["_meta"]["antigravity"]["systemPrompt"]["append"],
            "be brief"
        );
        assert_eq!(
            opened["additionalDirectories"],
            json!(["/extra", dir.path().join("sibling")])
        );
        if open == "session/new" {
            assert!(opened.get("sessionId").is_none());
        } else {
            assert_eq!(opened["sessionId"], "agy-1");
        }
        let session = if open == "session/fork" {
            "agy-fork"
        } else {
            "agy-1"
        };
        assert_eq!(run.native_session_id.as_deref(), Some(session));
        assert_eq!(sent(dir.path(), "session/prompt")["sessionId"], session);
    }
}

#[tokio::test]
async fn a_model_variant_uses_set_model_and_a_saved_mode_is_reset() {
    let dir = tempfile::tempdir().unwrap();
    let mut request = scenario(dir.path(), "plan_default").request();
    request.configuration.model_id = Some(LOW.into());
    AgentRuntime::new()
        .run(request, RunOptions::default())
        .await
        .unwrap();
    assert_eq!(sent(dir.path(), "session/set_model")["modelId"], LOW);
    assert_eq!(sent(dir.path(), "session/set_mode")["modeId"], "default");
}

#[tokio::test]
async fn a_handshake_refusal_is_a_startup_failure() {
    for (name, code, reason, fault) in [
        (
            "unknown_session",
            "agent_startup_failed",
            "Session not found: gone",
            Some("conversation_lost"),
        ),
        (
            "unread_session",
            "agent_startup_failed",
            "Failed to read session gone",
            None,
        ),
        (
            "unread_but_there",
            "agent_startup_failed",
            "Failed to read session gone",
            None,
        ),
        (
            "signed_out",
            "agent_authentication_required",
            "Authentication required",
            Some("auth"),
        ),
        (
            "no_models",
            "agent_startup_failed",
            "could not load its model list",
            Some("infra"),
        ),
        (
            "old_agy",
            "agent_startup_failed",
            "does not support session resume",
            None,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (run, _) = run(scenario(dir.path(), name).option("resume", json!("gone"))).await;
        let failure = run.failure.unwrap();
        assert_eq!(failure.error_type, code, "{name}");
        assert!(failure.message.contains(reason), "{}", failure.message);
        assert_eq!(run.fault.map(|f| f.kind).as_deref(), fault, "{name}");
        assert!(!methods(dir.path()).contains(&"session/prompt".to_string()));
    }
    let dir = tempfile::tempdir().unwrap();
    let mut request = scenario(dir.path(), "happy").request();
    request.configuration.model_id = Some("no-such-model".into());
    let run = AgentRuntime::new()
        .run(request, RunOptions::default())
        .await
        .unwrap();
    assert!(
        run.failure
            .unwrap()
            .message
            .contains("Unknown model ID: no-such-model")
    );
}

#[tokio::test]
async fn a_clean_exit_before_the_turn_finishes_is_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (run, _) = run(scenario(dir.path(), "quiet_exit")).await;
    assert_eq!(run.final_text, "half an answer");
    assert!(!run.stop.finished);
    let failure = run.failure.unwrap();
    assert_eq!(failure.error_type, "agent_process_exited");
    assert_eq!(failure.exit_code, Some(0));
}

#[tokio::test]
async fn an_unusable_frame_fails_the_run_instead_of_hanging_it() {
    for (name, error_type, reason) in [
        ("no_result", "agent_protocol_error", "without a result"),
        (
            "prompt_no_result",
            "agent_protocol_error",
            "without a result",
        ),
        ("truncated_end", "agent_protocol_error", "cannot be read"),
        ("silent", "agent_startup_failed", "handshake"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let grace = if name == "silent" { 0.3 } else { 60.0 };
        let builder = scenario(dir.path(), name).option("handshake_timeout_seconds", json!(grace));
        let (done, sink) = run(builder).await;
        let failure = done.failure.unwrap();
        assert_eq!(failure.error_type, error_type, "{name}");
        assert!(failure.message.contains(reason), "{}", failure.message);
        assert!(messages(&sink, EventType::Warning).is_empty());
        let spoke = matches!(name, "truncated_end" | "prompt_no_result");
        assert_eq!(done.final_text == "half an answer", spoke, "{name}");
    }
}

#[tokio::test]
async fn the_handshake_deadline_does_not_bound_the_turn() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "steer").option("handshake_timeout_seconds", json!(2.0));
    let mut active = working(builder).await;
    let past = tokio::time::timeout(Duration::from_millis(2500), async {
        while let Some(event) = active.events.recv().await {
            assert_eq!(event.kind, EventType::ContextUsage);
        }
    })
    .await;
    assert!(past.is_err(), "the run ended while the turn was open");
    let control = active.control.clone().unwrap();
    control.inject_message("on".into()).await.unwrap();
    let done = active.finish().await;
    assert!(done.failure.is_none(), "{:?}", done.failure);
}

#[tokio::test]
async fn interrupt_ends_the_turn_as_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "interrupt")).await;
    let control = active.control.clone().unwrap();
    control.interrupt().await.unwrap();
    let done = active.finish().await;
    assert_eq!(done.stop.reason, StopReason::Cancelled);
    assert_eq!(done.stop.native.as_deref(), Some("cancelled"));
    assert_eq!(done.exit.returncode, Some(0));
    assert_eq!(
        sent(dir.path(), "session/cancel"),
        json!({"sessionId": "agy-1"})
    );
    for refused in [
        control.interrupt().await,
        control.inject_message("late".into()).await,
    ] {
        assert_eq!(refused.unwrap_err().code(), "control_request_failed");
    }
}

#[tokio::test]
async fn an_injected_message_joins_the_run_and_its_usage() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "steer")).await;
    let control = active.control.clone().unwrap();
    let err = control
        .set_permission_policy(PermissionPolicy::Auto)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "unsupported_capability");
    control.inject_message("look here".into()).await.unwrap();
    let done = active.finish().await;
    assert_eq!(done.final_text, "working steered:look here");
    assert_eq!(done.stop.reason, StopReason::Completed);
    let usage = done.usage.unwrap();
    assert_eq!(usage["input_tokens"], 17);
    assert_eq!(usage["output_tokens"], 4);
    assert_eq!(done.num_turns, Some(2));
    let context = control.context_usage().await.unwrap();
    assert_eq!(context["totalTokens"], 11);
    assert_eq!(context["maxTokens"], 1000);
}

#[tokio::test]
async fn a_model_change_agy_would_not_apply_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let active = working(scenario(dir.path(), "steer")).await;
    let control = active.control.clone().unwrap();
    let err = control.set_model(Some(LOW.into())).await.unwrap_err();
    assert_eq!(err.code(), "unsupported_capability");
    control.inject_message("go on".into()).await.unwrap();
    assert_eq!(active.finish().await.stop.reason, StopReason::Completed);
}

fn deciding(decision: ApprovalDecision) -> RunOptions {
    RunOptions::default().with_approval_resolver(Arc::new(move |request| {
        assert_eq!(request.tool_name, "run_command");
        assert_eq!(request.tool_input["CommandLine"], "git push");
        assert_eq!(request.tool_use_id.as_deref(), Some("cmd-1"));
        let decision = decision.clone();
        Box::pin(async move { decision })
    }))
}

#[tokio::test]
async fn approvals_go_through_the_resolver_and_a_denial_is_not_success() {
    let allow = |updated_input| ApprovalDecision::Allow { updated_input };
    let deny = ApprovalDecision::Deny {
        message: "no".into(),
        interrupt: false,
    };
    for (decision, allowed) in [
        (allow(None), true),
        (allow(Some(json!({"CommandLine": "ls"}))), false),
        (deny, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let builder = scenario(dir.path(), "approval").policy(PermissionPolicy::Supervised);
        let (done, sink) = run_with(builder, deciding(decision)).await;
        assert_eq!(sink.events_of(EventType::ApprovalRequested).len(), 1);
        assert_eq!(sink.events_of(EventType::ApprovalResolved).len(), 1);
        assert_eq!(done.permission_denials.len(), usize::from(!allowed));
        assert!(done.fault.is_none());
        if allowed {
            assert_eq!(done.stop.reason, StopReason::Completed);
            assert_eq!(done.final_text, "Pushing. pushed");
        } else {
            assert_eq!(done.stop.reason, StopReason::Error);
            assert!(done.stop.is_error);
            assert_eq!(done.stop.native.as_deref(), Some("permission_denied"));
            let detail = &done.permission_denials[0].detail;
            assert_eq!(detail["tool_input"]["CommandLine"], "git push");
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
    assert_eq!(
        done.stop.native_subtype.as_deref(),
        Some("permission_denied")
    );
}

#[tokio::test]
async fn a_denial_the_model_answers_is_an_ordinary_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "denied_then_spoke")).await;
    assert_eq!(done.stop.reason, StopReason::Completed);
    assert_eq!(done.permission_denials.len(), 1);
}

#[tokio::test]
async fn turns_that_only_look_finished_are_errors() {
    for (name, subtype, message) in [
        ("empty", "empty_response", "without any response"),
        ("question", "question_unanswered", "nobody is there"),
        ("unclear", "turn_failed", "Something went wrong."),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (done, sink) = run(scenario(dir.path(), name)).await;
        assert_eq!(done.stop.reason, StopReason::Error, "{name}");
        assert!(done.stop.is_error, "{name}");
        assert_ne!(done.stop.native.as_deref(), Some("end_turn"));
        assert_eq!(done.stop.native_subtype.as_deref(), Some(subtype));
        assert!(messages(&sink, EventType::Error)[0].contains(message));
        assert!(done.fault.is_none(), "{name}: {:?}", done.fault);
    }
}

#[tokio::test]
async fn failures_agy_words_as_text_are_faults() {
    for (name, message) in [
        ("network", "network issue connecting"),
        ("prompt_error", "UNAVAILABLE"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (done, _) = run(scenario(dir.path(), name)).await;
        assert!(done.stop.is_error);
        assert_eq!(done.final_text, "");
        let fault = done.fault.unwrap();
        assert_eq!(fault.kind, "infra", "{name}");
        assert!(fault.message.contains(message), "{}", fault.message);
        assert!(!dir.path().join("usage.txt").exists());
    }
}

#[tokio::test]
async fn a_warning_line_the_turn_survives_is_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (done, sink) = run(scenario(dir.path(), "retried")).await;
    assert_eq!(done.stop.reason, StopReason::Completed);
    assert_eq!(done.final_text, "recovered");
    assert_eq!(messages(&sink, EventType::Warning), ["Retrying."]);
    let (done, _) = run(scenario(dir.path(), "warns_in_text")).await;
    assert_eq!(done.stop.reason, StopReason::Completed);
    assert!(done.final_text.contains("Mind the gap."));
}

#[tokio::test]
async fn a_quota_error_carries_the_reset_time_agy_usage_reports() {
    let new_year_2099 = 4_070_908_800.0;
    for (name, left, resets_at) in [
        ("quota", "0", Some(new_year_2099)),
        ("quota_unread", "0", None),
        ("unclear", "0", Some(new_year_2099)),
        ("empty", "0", Some(new_year_2099)),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (done, _) = run(scenario(dir.path(), name).env("FAKE_AGY_LEFT", left)).await;
        assert!(done.stop.is_error);
        let fault = done.fault.unwrap();
        assert_eq!(fault.kind, "session_limit", "{name}");
        assert_eq!(fault.resets_at_epoch, resets_at, "{name} {left}");
        assert_eq!(done.rate_limit_events.len(), 1);
        let limit = &done.rate_limit_events[0];
        assert_eq!(limit.status.as_deref(), Some("rejected"));
        assert_eq!(limit.resets_at_epoch, resets_at);
    }
}

#[tokio::test]
async fn a_429_with_quota_left_is_transient_and_reports_no_limit() {
    for left in ["0.004", "0.6"] {
        let dir = tempfile::tempdir().unwrap();
        let (done, sink) = run(scenario(dir.path(), "quota").env("FAKE_AGY_LEFT", left)).await;
        assert!(done.stop.is_error);
        assert_eq!(done.fault.unwrap().kind, "infra", "{left}");
        assert!(done.rate_limit_events.is_empty(), "{left}");
        let ends = sink.events_of(EventType::SessionFinished);
        assert_eq!(ends[0].payload["api_error_status"], 429, "{left}");
        assert!(messages(&sink, EventType::Warning)[0].contains("quota left"));
    }
}

#[tokio::test]
async fn an_unsupported_client_request_is_refused_not_left_hanging() {
    let dir = tempfile::tempdir().unwrap();
    let (done, sink) = run(scenario(dir.path(), "unsupported")).await;
    assert_eq!(done.final_text, "refused");
    assert!(messages(&sink, EventType::Warning)[0].contains("fs/read_text_file"));
}

#[tokio::test]
async fn the_turn_limit_cancels_the_next_response() {
    let dir = tempfile::tempdir().unwrap();
    let (done, _) = run(scenario(dir.path(), "max_turns").max_turns(2)).await;
    assert_eq!(done.stop.reason, StopReason::MaxTurns);
    assert_eq!(done.num_turns, Some(2));
    assert!(done.fault.is_none());
}

#[tokio::test]
async fn partial_messages_stream_only_on_request() {
    for (wanted, deltas) in [(true, 4), (false, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let builder =
            scenario(dir.path(), "happy").option("include_partial_messages", json!(wanted));
        let (done, sink) = run(builder).await;
        assert_eq!(done.final_text, "Hello from gemini. All done.");
        assert_eq!(sink.events_of(EventType::AssistantDelta).len(), deltas);
    }
}

#[tokio::test]
async fn exit_grace_bounds_an_agy_that_lingers() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let builder = scenario(dir.path(), "linger").option("exit_grace_seconds", json!(0.3));
    let (done, _) = run(builder).await;
    assert_eq!(done.final_text, "done");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn mcp_servers_are_translated_and_their_secrets_stay_out_of_the_record() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "happy").option(
        "mcp_servers",
        json!({
            "local": {"type": "stdio", "command": "srv", "args": ["-x"], "env": {"TOKEN": "s3cret-a"}},
            "remote": {"type": "http", "url": "https://x/mcp", "headers": {"Authorization": "s3cret-b"}},
        }),
    );
    let (_, sink) = run(builder).await;
    assert_eq!(
        sent(dir.path(), "session/new")["mcpServers"],
        json!([
            {"name": "local", "command": "srv", "args": ["-x"],
             "env": [{"name": "TOKEN", "value": "s3cret-a"}]},
            {"type": "http", "name": "remote", "url": "https://x/mcp",
             "headers": [{"name": "Authorization", "value": "s3cret-b"}]},
        ])
    );
    let recorded = format!("{:?}{:?}", sink.raw(), sink.events());
    assert!(recorded.contains("[REDACTED]") && !recorded.contains("s3cret"));
}

#[tokio::test]
async fn options_agy_cannot_honour_are_refused() {
    for (key, value) in [
        ("transport", json!("print")),
        ("agents", json!({"a": {"prompt": "x"}})),
        ("disallowed_tools", json!(["Bash"])),
        ("tools", json!(["Read"])),
        ("sandbox_exec", json!({"enabled": true})),
        ("hooks", json!({"Stop": []})),
        ("settings", json!("{}")),
        ("session_id", json!("x")),
        ("continue_conversation", json!(true)),
        ("max_budget_usd", json!(1.0)),
        ("system_prompt", json!("x")),
        ("mcp_strict", json!(true)),
        ("fork_session", json!(true)),
        ("mcp_servers", json!({"s": {"type": "sse", "url": "u"}})),
        ("mcp_servers", json!({"s": {"command": "${HOME}/x"}})),
        ("mcp_servers", json!({"s": {}})),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let err = AgentRuntime::new()
            .run(
                scenario(dir.path(), "happy").option(key, value).request(),
                RunOptions::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), "unsupported_capability");
        let message = err.to_string();
        assert!(
            message.contains(key) || message.contains("MCP server"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn options_without_an_effect_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let builder = scenario(dir.path(), "happy")
        .option("allowed_tools", json!(["Read"]))
        .option("skills", json!(["one"]))
        .option("include_hook_events", json!(true))
        .option("no_such_option", json!(1));
    let sink = MemorySink::new();
    let mut request = builder.request();
    request.configuration.mode_id = Some("auto".into());
    AgentRuntime::new()
        .run(
            request,
            RunOptions::default().with_sink(Arc::new(sink.clone())),
        )
        .await
        .unwrap();
    let reported = messages(&sink, EventType::Warning).join("\n");
    for key in [
        "allowed_tools",
        "skills",
        "include_hook_events",
        "no_such_option",
        "mode",
    ] {
        assert!(reported.contains(key), "{key} missing from {reported}");
    }
    let (_, sink) = run(scenario(dir.path(), "happy").option("skills", json!("all"))).await;
    assert!(messages(&sink, EventType::Warning).is_empty());
}

#[tokio::test]
async fn model_discovery_groups_efforts_and_starts_no_conversation() {
    let dir = tempfile::tempdir().unwrap();
    let script = fake_agy(dir.path());
    let discover = |scenario: &str| {
        let command = [
            "/usr/bin/env",
            scenario,
            "/bin/sh",
            script.to_str().unwrap(),
        ];
        let adapter = GeminiAdapter::new().with_command(command.map(String::from).to_vec());
        let working_directory = Some(dir.path().to_path_buf());
        async move {
            adapter
                .discover_options(DiscoveryContext { working_directory })
                .await
        }
    };
    let found = discover("FAKE_AGY_SCENARIO=models").await;
    assert!(found.warnings.is_empty(), "{:?}", found.warnings);
    let shown: Vec<(&str, &str, usize)> = found
        .models
        .iter()
        .map(|m| {
            (
                m.id.as_str(),
                m.display_name.as_str(),
                m.reasoning_options.len(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (FAMILY, "Gemini Hydrogen", 2),
            ("gemini-pro-orchestrator", "Orchestrator (Carbon)", 0)
        ]
    );
    assert!(!dir.path().join("received.jsonl").exists());
    let failed = discover("FAKE_AGY_SCENARIO=signed_out").await;
    assert!(failed.models.is_empty());
    assert!(failed.warnings[0].contains("Authentication required"));
}

#[tokio::test]
async fn a_priced_run_is_an_estimate_and_an_unpriced_model_has_no_cost() {
    for (priced, usd) in [("gemini-4-hydrogen-high", Some(39.0)), ("another", None)] {
        let dir = tempfile::tempdir().unwrap();
        let runtime = AgentRuntime::new().with_prices(Arc::new(move |model, tokens| {
            (model == priced).then_some(tokens.input as f64)
        }));
        let run = runtime
            .run(
                scenario(dir.path(), "happy").request(),
                RunOptions::default(),
            )
            .await
            .unwrap();
        assert_eq!(run.total_cost_usd, usd);
        assert_eq!(run.cost_estimated, usd.is_some());
    }
}
