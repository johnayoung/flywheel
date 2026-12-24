use super::super::event::QuestionType;
use super::super::reduce::Snapshot;
use super::super::{Telemetry, now_ms};
use super::*;
use crate::test_golden::fixture;

const HOST: &str = "0123456789abcdef0123456789abcdef";

struct Capture {
    _dir: tempfile::TempDir,
    telemetry: Telemetry,
    hooks: Vec<(i64, String, Value)>,
    rollout: Vec<Value>,
}

fn read(path: &str) -> Vec<Value> {
    let path = fixture("codex").join(path);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}", path.display()))
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

impl Capture {
    fn open(hooks: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let telemetry = Telemetry::open(dir.path(), HOST).unwrap();
        let mut events: Vec<(f64, String, Value)> = read(&format!("hooks/{hooks}.jsonl"))
            .into_iter()
            .map(|e| {
                (
                    e["t"].as_f64().unwrap(),
                    e["event"].as_str().unwrap().to_owned(),
                    e["payload"].clone(),
                )
            })
            .collect();
        let shift = now_ms() as f64 / 1000.0 - events.last().unwrap().0 - 1.0;
        for event in &mut events {
            event.0 += shift;
        }
        Self {
            _dir: dir,
            telemetry,
            hooks: events
                .into_iter()
                .map(|(t, event, payload)| ((t * 1000.0) as i64, event, payload))
                .collect(),
            rollout: Vec::new(),
        }
    }

    fn with_rollout(mut self, name: &str) -> Self {
        self.rollout = read(&format!("rollouts/{name}.jsonl"));
        self
    }

    fn feed(&mut self, until: impl Fn(&str, &Value) -> bool) -> Snapshot {
        while !self.hooks.is_empty() {
            let (ts, event, payload) = self.hooks.remove(0);
            self.telemetry.record("cx", hook(&event, &payload, ts));
            if until(&event, &payload) {
                break;
            }
        }
        self.telemetry.snapshot("cx").unwrap()
    }

    fn after(&mut self, event: &str) -> Snapshot {
        self.feed(|e, _| e == event)
    }

    fn end(&mut self) -> Snapshot {
        self.feed(|_, _| false)
    }
}

#[test]
fn a_turn_with_a_tool_names_its_conversation_and_ends_done() {
    let mut run = Capture::open("tool-and-mcp-call");
    let prompted = run.after("UserPromptSubmit");
    assert_eq!(prompted.status, "working");
    assert_eq!(prompted.harness.as_deref(), Some("codex"));
    assert_eq!(prompted.model.as_deref(), Some("gpt-6-luna"));
    assert!(prompted.conversation.is_some());
    assert!(prompted.turn_title.is_some());
    let tool = run.after("PreToolUse");
    assert_eq!(tool.open_tools, 1);
    assert_eq!(tool.tool.unwrap().name, "Bash");
    let done = run.end();
    assert_eq!((done.status.as_str(), done.open_tools), ("done", 0));
    assert_eq!((done.tools, done.tool_errors), (2, 0));
}

#[test]
fn a_subagent_is_counted_and_its_tools_do_not_end_the_turn() {
    let mut run = Capture::open("subagent");
    assert_eq!(run.after("SubagentStart").subagents_active, 1);
    let nested = run.feed(|e, p| e == "PostToolUse" && from_subagent(p));
    assert_eq!(nested.status, "working");
    assert_eq!(nested.subagents_active, 1);
    let left = run.after("SubagentStop");
    assert_eq!((left.subagents_active, left.subagents_total), (0, 1));
    assert_eq!(left.status, "working");
    assert_eq!(run.end().status, "done");
}

#[test]
fn a_native_question_outlives_the_stop_and_ends_at_the_next_prompt() {
    let mut run = Capture::open("native-question");
    assert!(run.after("UserPromptSubmit").ask.is_none());
    let working = run.after("PreToolUse");
    assert_eq!(working.status, "working");
    let shown = working.ask.expect("the question shows when it is asked");
    let stopped = run.after("Stop");
    assert_eq!(stopped.status, "asking");
    let ask = stopped.ask.unwrap();
    assert_eq!(ask, shown, "one question from the asking to the answer");
    assert_eq!((ask.kind, ask.questions.len()), (AskKind::Answer, 1));
    let question = &ask.questions[0];
    assert_eq!(question.text, "Tea or coffee?");
    assert_eq!(question.kind, QuestionType::Choice);
    let labels: Vec<&str> = question.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(labels, ["Tea", "Coffee"]);
    assert!(run.after("UserPromptSubmit").ask.is_none());
}

#[test]
fn an_interrupt_ends_the_turn_and_a_quit_leaves_no_open_tool() {
    let mut run = Capture::open("interrupt-then-quit");
    let stopped = run.after("Interrupt");
    assert_eq!((stopped.status.as_str(), stopped.open_tools), ("done", 0));
    assert_eq!(run.end().open_tools, 0);
}

#[test]
fn a_compaction_shows_while_it_runs_and_is_counted_once() {
    let mut run = Capture::open("compact-manual");
    assert!(run.after("PreCompact").compacting.is_some());
    let after = run.after("PostCompact");
    assert!(after.compacting.is_none());
    assert_eq!(after.compactions, 1);
    assert_eq!(run.end().compactions, 1);
}

#[test]
fn a_permission_report_alone_does_not_block_the_session() {
    let mut run = Capture::open("approval-answered-in-terminal");
    let asked = run.after("PermissionRequest");
    assert_eq!(asked.status, "working");
    assert!(asked.blocked_tool.is_none());
}

#[test]
fn a_usage_limit_fails_the_turn_from_the_rollout_beside_the_hooks() {
    let mut run = Capture::open("usage-limit-error").with_rollout("usage-limit-error");
    let working = run.end();
    assert_eq!(working.status, "working");
    let since = working.turn_started.unwrap();
    let mut drafts: Vec<Draft> = run.rollout.iter().flat_map(|l| line(l, since)).collect();
    assert!(
        drafts
            .iter()
            .any(|d| matches!(&d.what, What::TurnFailed { error, .. } if error == "rate_limit"))
    );
    let old: Vec<Draft> = beside_hooks(drafts.clone(), Some(i64::MAX), working.last_ts);
    assert!(
        !old.iter()
            .any(|d| matches!(d.what, What::TurnFailed { .. } | What::RateLimited { .. }))
    );
    for draft in &mut drafts {
        draft.ts = since + 1;
    }
    run.telemetry
        .record("cx", beside_hooks(drafts, Some(since), working.last_ts));
    let failed = run.telemetry.snapshot("cx").unwrap();
    assert_eq!(failed.errors, 1);
    assert!(failed.last_error.unwrap().contains("usage limit"));
    assert!(failed.limited_at.is_some());
}

#[test]
fn beside_hooks_the_rollout_adds_readings_and_never_moves_the_turn() {
    let drafts: Vec<Draft> = read("rollouts/subagent.jsonl")
        .iter()
        .flat_map(|l| line(l, 0))
        .collect();
    assert!(
        drafts
            .iter()
            .any(|d| matches!(d.what, What::TurnFinished { .. }))
    );
    let kept = beside_hooks(drafts, Some(0), 7);
    let kinds: Vec<&str> = kept.iter().map(|d| d.what.kind()).collect();
    assert!(
        kinds.contains(&"usage") && kinds.contains(&"context.usage"),
        "{kinds:?}"
    );
    assert!(
        !kept.iter().any(|d| matches!(
            d.what,
            What::TurnStarted { .. }
                | What::TurnFinished { .. }
                | What::ToolStarted { .. }
                | What::ToolFinished { .. }
        )),
        "{kinds:?}"
    );
}

#[test]
fn beside_hooks_a_fresh_compaction_of_the_rollout_is_counted_and_an_old_one_is_not() {
    let now = crate::telemetry::now_ms();
    let compact = |ts: i64| {
        let phase = "end".to_owned();
        Draft::new(
            ts,
            What::Compact {
                phase,
                trigger: None,
            },
        )
    };
    let kept = beside_hooks(
        vec![compact(now - 600_000), compact(now - 1000), compact(now)],
        Some(0),
        7,
    );
    assert_eq!(kept.len(), 2, "{kept:?}");
}

#[test]
fn a_watch_is_identified_before_its_marker_falls_out_of_the_rollout_summary() {
    let goal = format!("/persistent {}", "x".repeat(300));
    let delivered = format!("{goal}\n\n[watch w1234567, every 6h] due now");
    for (text, expected) in [(&goal, false), (&delivered, true)] {
        let drafts = event_msg(
            &serde_json::json!({"type":"user_message","message":text}),
            1,
        );
        assert!(
            matches!(&drafts[0].what, What::TurnStarted {title, relayed, ..} if *relayed == expected && title.starts_with("/persistent") && !title.contains("[watch"))
        );
    }
}
