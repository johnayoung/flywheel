use flywheel_agents::codex::CodexAdapter;
use flywheel_agents::{
    ActiveRun, AgentAdapter, AgentConfiguration, AgentRuntime, CompletedRun, DiscoveryContext,
    EventType, MemorySink, PermissionPolicy, RunOptions, RunRequest, StopReason,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const MODEL: &str = "gpt-5.6-luna";

fn throwaway_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap();
    assert!(init.success());
    dir
}

fn request(repo: &Path, prompt: &str, options: &[(&str, Value)]) -> RunRequest {
    let mut configuration = AgentConfiguration::new("codex");
    configuration.permission_policy = PermissionPolicy::Auto;
    configuration.max_turns = Some(10);
    configuration.model_id = Some(MODEL.into());
    configuration
        .adapter_options
        .insert("effort".into(), json!("low"));
    for (key, value) in options {
        configuration
            .adapter_options
            .insert((*key).into(), value.clone());
    }
    RunRequest {
        prompt: prompt.into(),
        working_directory: repo.to_path_buf(),
        configuration,
        timeout_seconds: Some(120.0),
    }
}

async fn start(repo: &Path, prompt: &str, options: &[(&str, Value)]) -> (ActiveRun, MemorySink) {
    let sink = MemorySink::new();
    let active = AgentRuntime::new()
        .start(
            request(repo, prompt, options),
            RunOptions::default().with_sink(Arc::new(sink.clone())),
        )
        .await
        .unwrap();
    (active, sink)
}

async fn until_tool_starts(active: &mut ActiveRun) {
    while let Some(event) = active.events.recv().await {
        if event.kind == EventType::ToolCallStarted {
            return;
        }
    }
    panic!("no tool call started");
}

fn report(name: &str, run: &CompletedRun, sink: &MemorySink) {
    let warnings: Vec<Value> = sink
        .events_of(EventType::Warning)
        .iter()
        .map(|event| json!(event.payload.get("message")))
        .collect();
    eprintln!(
        "{name}: session={:?} stop={:?} native={:?} turns={:?} exit={:?} usage={:?} text={:?} failure={:?} warnings={warnings:?}",
        run.native_session_id,
        run.stop.reason,
        run.stop.native,
        run.num_turns,
        run.exit.returncode,
        run.usage,
        run.final_text,
        run.failure
    );
}

#[tokio::test]
#[ignore = "spends real Codex quota"]
async fn tool_call_rate_limits_then_resume_on_both_transports() {
    let repo = throwaway_repo();
    let (active, sink) = start(
        repo.path(),
        "Run `echo marker-$((40+2))` in the shell, then reply with only its output.",
        &[],
    )
    .await;
    let run = active.finish().await;
    report("tool", &run, &sink);
    assert_eq!(run.stop.reason, StopReason::Completed);
    assert!(run.final_text.contains("marker-42"));
    assert_eq!(run.tool_interactions.len(), 1);
    let limits = sink.events_of(EventType::RateLimited);
    eprintln!("limits: {:?}", limits.first().map(|e| &e.payload));
    assert!(!limits.is_empty());
    let session = run.native_session_id.unwrap();
    for transport in ["app-server", "exec"] {
        let options = [("resume", json!(session)), ("transport", json!(transport))];
        let prompt = "What did that command print? Reply with only the output, run nothing.";
        let (active, sink) = start(repo.path(), prompt, &options).await;
        let run = active.finish().await;
        report(transport, &run, &sink);
        assert!(run.final_text.contains("marker-42"));
        assert_eq!(run.native_session_id.as_deref(), Some(session.as_str()));
    }
}

#[tokio::test]
#[ignore = "spends real Codex quota"]
async fn steer_and_model_change_reach_a_running_turn() {
    let repo = throwaway_repo();
    let (mut active, sink) = start(
        repo.path(),
        "Run `sleep 8` in the shell, then reply with only the word alpha.",
        &[],
    )
    .await;
    until_tool_starts(&mut active).await;
    let control = active.control.clone().unwrap();
    control
        .inject_message("Change: reply with only the word bravo instead.".into())
        .await
        .unwrap();
    control.set_model(Some("gpt-6-luna".into())).await.unwrap();
    eprintln!("context: {:?}", control.context_usage().await);
    let run = active.finish().await;
    report("steer", &run, &sink);
    assert!(run.final_text.to_lowercase().contains("bravo"));
}

#[tokio::test]
#[ignore = "spends real Codex quota"]
async fn interrupt_ends_a_running_turn() {
    let repo = throwaway_repo();
    let (mut active, sink) = start(repo.path(), "Run `sleep 611` in the shell.", &[]).await;
    until_tool_starts(&mut active).await;
    active.control.clone().unwrap().interrupt().await.unwrap();
    let run = active.finish().await;
    report("interrupt", &run, &sink);
    assert_eq!(run.stop.reason, StopReason::Cancelled);
}

#[tokio::test]
#[ignore = "spends real Codex quota"]
async fn cancel_ends_a_running_process() {
    let repo = throwaway_repo();
    let (mut active, sink) = start(repo.path(), "Run `sleep 612` in the shell.", &[]).await;
    until_tool_starts(&mut active).await;
    active.cancel.cancel();
    let run = active.finish().await;
    report("cancel", &run, &sink);
    assert_eq!(run.failure.unwrap().error_type, "cancelled");
}

#[tokio::test]
#[ignore = "needs the installed Codex CLI"]
async fn models_are_discovered() {
    let options = CodexAdapter::new()
        .discover_options(DiscoveryContext {
            working_directory: None,
        })
        .await;
    eprintln!("models: {options:?}");
    assert!(options.warnings.is_empty() && !options.models.is_empty());
}
