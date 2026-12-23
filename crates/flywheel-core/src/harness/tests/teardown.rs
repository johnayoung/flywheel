#![cfg(target_os = "linux")]

use super::support::*;
use crate::agents_invoke::AgentsInvoker;
use crate::agents_invoke::test_support::{fake_configuration, write_fake_claude};
use crate::deadline_config::DeadlineConfig;
use crate::harness::{HarnessConfig, HarnessError, InvokeFn, ShutdownSignal};
use crate::lifecycle::Status;
use crate::loop_guard::LoopGuardConfig;
use std::path::Path;
use std::time::{Duration, Instant};

fn tree_invoker(dir: &Path) -> InvokeFn {
    let script = write_fake_claude(dir);
    AgentsInvoker::new(fake_configuration(&script, "tree"), dir).into_invoke_fn()
}

fn process_gone(pid: &str) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.split_whitespace().next() == Some("Z")),
        Err(_) => true,
    }
}

fn assert_tree_dead_on_return(dir: &Path) {
    assert!(
        dir.join("terminated.marker").exists(),
        "the agent was never sent SIGTERM"
    );
    let pid = std::fs::read_to_string(dir.join("grandchild.pid")).unwrap();
    let pid = pid.trim();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline && !process_gone(pid) {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(process_gone(pid), "grandchild {pid} outlived the attempt");
}

async fn agent_started(dir: &Path) {
    let pid_file = dir.join("grandchild.pid");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::fs::read_to_string(&pid_file).is_ok_and(|text| !text.trim().is_empty()) {
        assert!(Instant::now() < deadline, "the fake agent never started");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn hang_waits_for_the_agent_tree_to_die() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let mut lc = lifecycle("run-teardown-hang");
    let config = HarnessConfig {
        loop_guard: LoopGuardConfig {
            hang_timeout_seconds: Some(0.5),
            ..LoopGuardConfig::default()
        },
        ..HarnessConfig::default()
    };
    let outcome = h
        .run(&task(vec![]), &mut lc, &config, tree_invoker(dir.path()))
        .await;
    assert!(outcome.attempts[0].error.contains("hang watchdog"));
    assert_tree_dead_on_return(dir.path());
}

#[tokio::test]
async fn deadline_waits_for_the_agent_tree_to_die() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let mut lc = lifecycle("run-teardown-deadline");
    let config = HarnessConfig {
        deadlines: DeadlineConfig {
            agent_iteration_seconds: Some(1.0),
            ..DeadlineConfig::default()
        },
        ..HarnessConfig::default()
    };
    let outcome = h
        .run(&task(vec![]), &mut lc, &config, tree_invoker(dir.path()))
        .await;
    assert!(outcome.attempts[0].error.contains("deadline"));
    assert_tree_dead_on_return(dir.path());
}

#[tokio::test]
async fn shutdown_waits_for_the_agent_tree_to_die() {
    let dir = tempfile::tempdir().unwrap();
    let h = Harness::new();
    let mut lc = lifecycle("run-teardown-shutdown");
    let shutdown = ShutdownSignal::new();
    let trigger = shutdown.clone();
    let watched = dir.path().to_path_buf();
    tokio::spawn(async move {
        agent_started(&watched).await;
        trigger.trigger();
    });
    let err = h
        .run_with(
            &task(vec![]),
            &mut lc,
            &HarnessConfig::default(),
            tree_invoker(dir.path()),
            h.options().with_shutdown(shutdown),
        )
        .await
        .expect_err("interrupted");
    assert!(matches!(err, HarnessError::Interrupted));
    assert_tree_dead_on_return(dir.path());
    let reloaded = crate::store::LifecycleStore::load_lifecycle(&*h.store, "run-teardown-shutdown")
        .unwrap()
        .unwrap();
    assert_eq!(reloaded.status, Status::Interrupted);
}

type Then = dyn Fn() -> Option<crate::invoker::IterationResult> + Send + Sync;

fn spending_invoker(then: std::sync::Arc<Then>) -> InvokeFn {
    std::sync::Arc::new(move |request| {
        let then = then.clone();
        Box::pin(async move {
            let say = request.observers.on_message.clone().unwrap();
            let call = serde_json::json!({"type": "context.usage", "payload": {
                "usage": {
                    "input_tokens": 20, "output_tokens": 3,
                    "cache_read_input_tokens": 100, "cache_creation_input_tokens": 7,
                },
                "total_cost_usd": 0.25, "cost_estimated": true,
            }});
            say(&call);
            say(&call);
            let read = request.observers.context_observer.clone().unwrap();
            read(&serde_json::json!({"totalTokens": 130, "maxTokens": 1000}));
            match then() {
                Some(result) => result,
                None => std::future::pending().await,
            }
        })
    })
}

fn assert_spent(attempt: &crate::lifecycle::Attempt) {
    assert_eq!(attempt.total_tokens(), 130, "{attempt:?}");
    assert_eq!(attempt.total_cost_usd, 0.25);
    assert!(attempt.cost_estimated());
    assert_eq!(attempt.context_use().unwrap().to_string(), "130/1000 (13%)");
}

#[tokio::test]
async fn usage_up_to_a_kill_or_an_interrupt_is_recorded() {
    use crate::store::AttemptStore;
    let h = Harness::new();
    let mut lc = lifecycle("run-spent");
    let shutdown = ShutdownSignal::new();
    let trigger = shutdown.clone();
    let store = h.store.clone();
    let while_running = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen = while_running.clone();
    h.run_with(
        &task(vec![]),
        &mut lc,
        &HarnessConfig::default(),
        spending_invoker(std::sync::Arc::new(move || {
            *seen.lock().unwrap() = store.load_attempt("run-spent", 1).unwrap();
            trigger.trigger();
            None
        })),
        h.options().with_shutdown(shutdown),
    )
    .await
    .expect_err("interrupted");
    let open = while_running.lock().unwrap().take().unwrap();
    assert!(open.ended_at.is_none());
    assert_spent(&open);
    let closed = h.store.load_attempt("run-spent", 1).unwrap().unwrap();
    assert!(closed.ended_at.is_some());
    assert_spent(&closed);
}

#[tokio::test]
async fn usage_up_to_an_operator_stop_or_a_deadline_is_recorded() {
    use crate::store::AttemptStore;
    let h = Harness::new();
    let mut lc = lifecycle("run-stopped");
    let stopped = || {
        let mut result = iteration(crate::envelope::EnvelopeResult::Missing, vec![]);
        result.failure = Some(failure(
            crate::invoker_client::FAILURE_OPERATOR_INTERRUPT,
            "interrupted",
        ));
        result
    };
    h.run_with(
        &task(vec![]),
        &mut lc,
        &HarnessConfig::default(),
        spending_invoker(std::sync::Arc::new(move || Some(stopped()))),
        h.options(),
    )
    .await
    .expect_err("interrupted");
    assert_spent(&h.store.load_attempt("run-stopped", 1).unwrap().unwrap());

    let mut lc = lifecycle("run-late");
    let config = HarnessConfig {
        deadlines: DeadlineConfig {
            agent_iteration_seconds: Some(0.3),
            ..DeadlineConfig::default()
        },
        ..HarnessConfig::default()
    };
    h.run(
        &task(vec![]),
        &mut lc,
        &config,
        spending_invoker(std::sync::Arc::new(|| None)),
    )
    .await;
    assert_spent(&h.store.load_attempt("run-late", 1).unwrap().unwrap());
}

#[tokio::test]
async fn a_finished_iteration_keeps_the_agents_own_totals() {
    use crate::store::AttemptStore;
    let h = Harness::new();
    let mut lc = lifecycle("run-finished");
    let finished = || {
        let mut result = iteration(crate::envelope::EnvelopeResult::Missing, vec![]);
        result.usage = Some([("input_tokens".to_owned(), 9)].into());
        result.signals.total_cost_usd = Some(0.5);
        result.failure = Some(failure("agent_exit", "agent exited 1"));
        result
    };
    h.run(
        &task(vec![]),
        &mut lc,
        &HarnessConfig::default(),
        spending_invoker(std::sync::Arc::new(move || Some(finished()))),
    )
    .await;
    let attempt = h.store.load_attempt("run-finished", 1).unwrap().unwrap();
    assert_eq!((attempt.total_tokens(), attempt.total_cost_usd), (9, 0.5));
    assert!(!attempt.cost_estimated());
    assert_eq!(attempt.context_use().unwrap().tokens, 130);
}
