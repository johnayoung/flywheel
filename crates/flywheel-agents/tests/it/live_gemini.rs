use flywheel_agents::gemini::GeminiAdapter;
use flywheel_agents::{
    ActiveRun, AgentAdapter, AgentConfiguration, AgentRuntime, ApprovalDecision, CompletedRun,
    DiscoveryContext, EventType, MemorySink, PermissionPolicy, RunOptions, RunRequest, StopReason,
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

const MODEL: &str = "gemini-4-hydrogen";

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
    let mut configuration = AgentConfiguration::new("gemini");
    configuration.permission_policy = PermissionPolicy::Auto;
    configuration.model_id = Some(MODEL.into());
    configuration.max_turns = Some(10);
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

async fn start(request: RunRequest, options: RunOptions) -> (ActiveRun, MemorySink) {
    let sink = MemorySink::new();
    let active = AgentRuntime::new()
        .start(request, options.with_sink(Arc::new(sink.clone())))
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
    let raw: Vec<_> = sink
        .events_of(EventType::Raw)
        .iter()
        .map(|event| event.native_type.clone())
        .collect();
    eprintln!(
        "{name}: stop={:?} native={:?} subtype={:?} turns={:?} exit={:?} usage={:?} text={:?} failure={:?} fault={:?} warnings={warnings:?} raw={raw:?}",
        run.stop.reason,
        run.stop.native,
        run.stop.native_subtype,
        run.num_turns,
        run.exit.returncode,
        run.usage,
        run.final_text,
        run.failure,
        run.fault
    );
}

#[tokio::test]
#[ignore = "spends real Gemini quota"]
async fn tool_call_then_resume_with_new_instructions() {
    let repo = throwaway_repo();
    let prompt = "Run `echo marker-$((40+2))` in the shell, then reply with only its output.";
    let (active, sink) = start(request(repo.path(), prompt, &[]), RunOptions::default()).await;
    let run = active.finish().await;
    report("tool", &run, &sink);
    assert_eq!(run.stop.reason, StopReason::Completed);
    assert!(run.final_text.contains("marker-42"));
    assert_eq!(run.tool_interactions.len(), 1);
    let session = run.native_session_id.unwrap();
    let options = [
        ("resume", json!(session)),
        (
            "append_system_prompt",
            json!("End every reply with the word zebra."),
        ),
    ];
    let prompt = "What did that command print? Run nothing.";
    let (active, sink) = start(
        request(repo.path(), prompt, &options),
        RunOptions::default(),
    )
    .await;
    let run = active.finish().await;
    report("resume", &run, &sink);
    assert!(run.final_text.contains("marker-42"));
    assert_eq!(run.native_session_id, Some(session));
    eprintln!(
        "instructions applied on resume: {}",
        run.final_text.to_lowercase().contains("zebra")
    );
}

#[tokio::test]
#[ignore = "spends real Gemini quota"]
async fn approvals_reach_the_resolver() {
    for allow in [true, false] {
        let repo = throwaway_repo();
        let prompt = "Run `touch made.txt` in the shell, then reply with only the word done.";
        let mut request = request(repo.path(), prompt, &[]);
        request.configuration.permission_policy = PermissionPolicy::Supervised;
        let options = RunOptions::default().with_approval_resolver(Arc::new(move |request| {
            eprintln!("asked: {} {}", request.tool_name, request.tool_input);
            Box::pin(async move {
                if allow {
                    ApprovalDecision::Allow {
                        updated_input: None,
                    }
                } else {
                    ApprovalDecision::Deny {
                        message: "no".into(),
                        interrupt: false,
                    }
                }
            })
        }));
        let (active, sink) = start(request, options).await;
        let run = active.finish().await;
        report("approval", &run, &sink);
        assert!(!sink.events_of(EventType::ApprovalRequested).is_empty());
        assert_eq!(repo.path().join("made.txt").exists(), allow);
        assert_eq!(run.stop.reason == StopReason::Completed, allow);
    }
}

#[tokio::test]
#[ignore = "spends real Gemini quota"]
async fn steer_and_model_change_reach_a_running_turn() {
    let repo = throwaway_repo();
    let prompt = "Run `sleep 8` in the shell, then reply with only the word alpha.";
    let (mut active, sink) = start(request(repo.path(), prompt, &[]), RunOptions::default()).await;
    until_tool_starts(&mut active).await;
    let control = active.control.clone().unwrap();
    control
        .set_model(Some("gemini-4-carbon-low".into()))
        .await
        .unwrap();
    control
        .inject_message("Change: reply with only the word bravo instead.".into())
        .await
        .unwrap();
    eprintln!("context: {:?}", control.context_usage().await);
    let run = active.finish().await;
    report("steer", &run, &sink);
    assert!(run.final_text.to_lowercase().contains("bravo"));
}

#[tokio::test]
#[ignore = "spends real Gemini quota"]
async fn interrupt_ends_a_running_turn() {
    let repo = throwaway_repo();
    let prompt = "Run `sleep 611` in the shell.";
    let (mut active, sink) = start(request(repo.path(), prompt, &[]), RunOptions::default()).await;
    until_tool_starts(&mut active).await;
    active.control.clone().unwrap().interrupt().await.unwrap();
    let run = active.finish().await;
    report("interrupt", &run, &sink);
    assert_eq!(run.stop.reason, StopReason::Cancelled);
}

#[tokio::test]
#[ignore = "spends real Gemini quota"]
async fn the_turn_limit_stops_a_running_turn() {
    let repo = throwaway_repo();
    let prompt = "Run `echo one`, then `echo two`, then `echo three`, each as its own shell call, one after the other.";
    let mut request = request(repo.path(), prompt, &[]);
    request.configuration.max_turns = Some(1);
    let (active, sink) = start(request, RunOptions::default()).await;
    let run = active.finish().await;
    report("limit", &run, &sink);
    assert_eq!(run.stop.reason, StopReason::MaxTurns);
}

#[tokio::test]
#[ignore = "needs the installed agy CLI, signed in"]
async fn models_are_discovered() {
    let options = GeminiAdapter::new()
        .discover_options(DiscoveryContext {
            working_directory: None,
        })
        .await;
    eprintln!("models: {options:?}");
    assert!(options.warnings.is_empty() && !options.models.is_empty());
}
