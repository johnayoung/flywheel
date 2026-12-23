use super::spend::Spend;
use super::state::{AttemptError, Run, object, wait_shutdown};
use super::telemetry::RunTelemetry;
use super::{HarnessConfig, InvokeFn, RecoveryState};
use crate::agents_invoke::{InvocationAbort, InvocationObservers, InvocationRequest, InvokeFuture};
use crate::deadline::Deadline;
use crate::deadline_config::DeadlineClass;
use crate::envelope::{EnvelopeResult, Intent};
use crate::event_serde::format_timestamp;
use crate::faults::{
    FaultClass, SessionLimitReset, classify_status, derive_session_limit_reset_utc,
    rejected_rate_limit,
};
use crate::grader_transcript::{
    MessageKind, TranscriptCounter, TranscriptObservation, USAGE_TOKEN_KEYS, message_kind,
    message_usage, total_tokens_from_usage_map,
};
use crate::invoker::{InvocationSignals, IterationResult, Usage};
use crate::invoker_client::{FAILURE_HARNESS_RECOVERY, FAILURE_OPERATOR_INTERRUPT, RecoverySignal};
use crate::lifecycle::Attempt;
use crate::loop_guard::{LoopGuard, LoopGuardVerdict};
use crate::prompt::{CONTINUE_CONVERSATION_PREAMBLE, IterationInputs, build_iteration_prompt};
use crate::store::{AttemptStore, JsonObject};
use crate::task::{Grader, Task, TranscriptGrader};
use flywheel_agents::EventType;
use flywheel_agents::hosts::DEFAULT_KILL_GRACE;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const OCCUPANCY_USAGE_KEYS: [&str; 3] = [
    "input_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
];

pub const CONTEXT_OBSERVE_TIERS: [f64; 3] = [0.5, 0.75, 0.9];

pub const CAPACITY_SOURCE_SDK: &str = "sdk";
pub const CAPACITY_SOURCE_OPERATOR: &str = "operator";
pub const RECOVERY_TRIGGER_BOUNDARY: &str = "boundary";
pub const RECOVERY_TRIGGER_MID_TURN: &str = "mid_turn";

pub const HANG_WATCHDOG_MIN_TICK_SECONDS: f64 = 0.01;
pub const HANG_WATCHDOG_MAX_TICK_SECONDS: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecoveryTrigger {
    pub occupancy_tokens: u64,
    pub transcript_tail: String,
    pub iteration_number: u32,
    pub trigger: &'static str,
}

pub(super) struct Driven {
    pub result: Option<IterationResult>,
    pub iterations_run: u32,
    pub wall_seconds: f64,
    pub loop_guard_verdict: Option<LoopGuardVerdict>,
    pub recovery_trigger: Option<RecoveryTrigger>,
    pub transient_exhausted: bool,
    pub session_limit: Option<SessionLimitReset>,
    pub unopened: Option<String>,
}

fn usage_field(usage: &Value, key: &str) -> Option<i64> {
    match usage.get(key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn non_negative_usage_field(usage: &Value, key: &str) -> u64 {
    usage_field(usage, key).map_or(0, |v| u64::try_from(v).unwrap_or(0))
}

pub fn occupancy_from_usage(usage: &Usage) -> u64 {
    OCCUPANCY_USAGE_KEYS
        .iter()
        .filter_map(|key| usage.get(*key))
        .sum()
}

fn occupancy_from_value(usage: &Value) -> u64 {
    OCCUPANCY_USAGE_KEYS
        .iter()
        .filter_map(|key| usage_field(usage, key))
        .filter_map(|v| u64::try_from(v).ok())
        .sum()
}

fn breakdown_from_value(usage: &Value) -> Usage {
    let mut out = Usage::new();
    for key in USAGE_TOKEN_KEYS {
        let value = non_negative_usage_field(usage, key);
        out.insert(key.to_owned(), value);
    }
    out
}

pub fn build_usage_breakdown(messages: &[Value]) -> Usage {
    let mut breakdown = Usage::new();
    for key in USAGE_TOKEN_KEYS {
        breakdown.insert(key.to_owned(), 0);
    }
    for msg in messages {
        let Some(usage) = message_usage(msg) else {
            continue;
        };
        match message_kind(msg) {
            MessageKind::Assistant | MessageKind::Usage => {
                for key in USAGE_TOKEN_KEYS {
                    let add = non_negative_usage_field(usage, key);
                    *breakdown.entry(key.to_owned()).or_insert(0) += add;
                }
            }
            MessageKind::Result => {
                let candidate = breakdown_from_value(usage);
                if total_tokens_from_usage_map(&candidate) > total_tokens_from_usage_map(&breakdown)
                {
                    breakdown = candidate;
                }
            }
            MessageKind::Other => {}
        }
    }
    breakdown
}

pub fn build_observation(messages: &[Value], wall_seconds: f64) -> TranscriptObservation {
    let mut counter = TranscriptCounter::start_with_clock(Arc::new(|| 0.0));
    for msg in messages {
        counter.observe(msg);
    }
    TranscriptObservation {
        turns: counter.turns,
        total_tokens: counter.total_tokens,
        wall_seconds,
    }
}

fn assistant_text_chunks(msg: &Value) -> Vec<String> {
    let mut chunks = Vec::new();
    let content = msg
        .get("content")
        .or_else(|| msg.get("message").and_then(|m| m.get("content")));
    if let Some(Value::Array(blocks)) = content {
        for block in blocks {
            let is_text = block
                .get("type")
                .and_then(Value::as_str)
                .is_none_or(|t| t == "text");
            if is_text && let Some(text) = block.get("text").and_then(Value::as_str) {
                chunks.push(text.to_owned());
            }
        }
    }
    if let Some(text) = msg
        .get("payload")
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
    {
        chunks.push(text.to_owned());
    } else if let Some(text) = msg.get("text").and_then(Value::as_str)
        && content.is_none()
    {
        chunks.push(text.to_owned());
    }
    chunks
}

pub(super) fn envelope_payload(envelope: &EnvelopeResult) -> JsonObject {
    object(match envelope {
        EnvelopeResult::Valid(v) => json!({
            "kind": "valid",
            "intent": v.intent.as_str(),
            "reason": v.reason,
        }),
        EnvelopeResult::Missing => json!({"kind": "missing"}),
        EnvelopeResult::Truncated { detail } => json!({"kind": "truncated", "detail": detail}),
        EnvelopeResult::Duplicate { count } => json!({"kind": "duplicate", "count": count}),
        EnvelopeResult::Malformed { reason, offending } => json!({
            "kind": "malformed",
            "reason": reason,
            "offending": offending,
        }),
    })
}

const REFUSALS_SHOWN: usize = 3;
const REFUSED_TARGET_KEYS: [&str; 6] = [
    "TargetFile",
    "CommandLine",
    "file_path",
    "path",
    "command",
    "Url",
];

pub(super) fn refused_actions(denials: &[Value]) -> String {
    let mut shown: Vec<String> = Vec::new();
    for denial in denials {
        let detail = denial.get("detail").unwrap_or(denial);
        let detail = detail.get("denial").unwrap_or(detail);
        let (Some(tool), Some(why)) = (
            detail.get("tool_name").and_then(Value::as_str),
            detail.get("message").and_then(Value::as_str),
        ) else {
            continue;
        };
        let target = REFUSED_TARGET_KEYS
            .iter()
            .find_map(|key| detail.get("tool_input")?.get(key)?.as_str())
            .map(|target| format!(" {}", target.chars().take(120).collect::<String>()))
            .unwrap_or_default();
        let action = format!("{tool}{target} ({why})");
        if !shown.contains(&action) {
            shown.push(action);
        }
    }
    if shown.is_empty() {
        return String::new();
    }
    let more = shown.len().saturating_sub(REFUSALS_SHOWN);
    shown.truncate(REFUSALS_SHOWN);
    let more = if more > 0 {
        format!(", and {more} more")
    } else {
        String::new()
    };
    format!("; refused in this turn: {}{more}", shown.join(", "))
}

pub(super) fn envelope_protocol_error(envelope: &EnvelopeResult) -> String {
    match envelope {
        EnvelopeResult::Missing => "protocol failure: missing iteration envelope".to_owned(),
        EnvelopeResult::Truncated { detail } => {
            format!("protocol failure: truncated envelope ({detail})")
        }
        EnvelopeResult::Duplicate { count } => {
            format!("protocol failure: duplicate envelope (count={count})")
        }
        EnvelopeResult::Malformed { reason, .. } => {
            format!("protocol failure: malformed envelope ({reason})")
        }
        EnvelopeResult::Valid(_) => "protocol failure: unrecognized envelope".to_owned(),
    }
}

fn continuing_prompt(fresh_prompt: &str) -> String {
    format!("{CONTINUE_CONVERSATION_PREAMBLE}\n\n{fresh_prompt}")
}

fn transient_rate_limit_reason(signals: &InvocationSignals) -> Option<String> {
    if let Some(status) = signals.api_error_status
        && classify_status(status) == Some(FaultClass::Transient)
    {
        return Some(format!("api_error_status={status}"));
    }
    signals
        .rate_limit_events
        .iter()
        .find_map(rejected_rate_limit)
        .map(|info| {
            format!(
                "rate_limit_rejected:{}",
                info.limit_type.as_deref().unwrap_or("None")
            )
        })
}

fn iteration_is_transient_rate_limit(result: &IterationResult) -> Option<String> {
    if result.envelope.as_valid().is_some() {
        return None;
    }
    transient_rate_limit_reason(&result.signals)
}

pub(super) fn override_ceiling(task_override: Option<f64>, resolved: Option<f64>) -> Option<f64> {
    match task_override {
        None => resolved,
        Some(value) if value > 0.0 => Some(value),
        Some(_) => None,
    }
}

#[derive(Default)]
struct IterationWatch {
    emitted_tiers: Vec<f64>,
    latest_sdk_reading: Option<Value>,
    accumulated_estimate: u64,
    midturn_armed: bool,
    midturn_occupancy: u64,
    partial_transcript: String,
}

struct ThresholdChecker {
    watch: Mutex<IterationWatch>,
    telemetry: Arc<RunTelemetry>,
    context_window_tokens: Option<u64>,
    trigger_ratio: f64,
    max_recoveries: u32,
    recoveries_used: Arc<std::sync::atomic::AtomicU32>,
    signal: RecoverySignal,
    attempt_number: u32,
    iteration_number: u32,
    spend: Mutex<Spend>,
    attempt: Attempt,
    run: Arc<SteeringRun>,
}

impl ThresholdChecker {
    fn spend(&self) -> std::sync::MutexGuard<'_, Spend> {
        self.spend
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn save_spend(&self) {
        let mut attempt = self.attempt.clone();
        self.spend().record(&mut attempt);
        self.run.save_running(&attempt);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, IterationWatch> {
        self.watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn check(&self) {
        let mut watch = self.lock();
        let mut capacity: Option<u64> = None;
        let mut source = "";
        let mut occupancy = watch.accumulated_estimate;
        if let Some(reading) = &watch.latest_sdk_reading {
            if let Some(max) = reading.get("maxTokens").and_then(Value::as_u64)
                && max > 0
            {
                capacity = Some(max);
                source = CAPACITY_SOURCE_SDK;
            }
            if let Some(total) = reading.get("totalTokens").and_then(Value::as_u64) {
                occupancy = total;
            }
        }
        if capacity.is_none() {
            match self.context_window_tokens {
                Some(knob) => {
                    capacity = Some(knob);
                    source = CAPACITY_SOURCE_OPERATOR;
                }
                None => return,
            }
        }
        let Some(capacity) = capacity.filter(|c| *c > 0) else {
            return;
        };
        let ratio = occupancy as f64 / capacity as f64;
        for tier in CONTEXT_OBSERVE_TIERS {
            if watch.emitted_tiers.contains(&tier) || ratio < tier {
                continue;
            }
            watch.emitted_tiers.push(tier);
            self.telemetry.emit(
                "harness.context_threshold_crossed",
                object(json!({
                    "iteration": self.iteration_number,
                    "tier": tier,
                    "occupancy_tokens": occupancy,
                    "capacity_tokens": capacity,
                    "percentage": ratio * 100.0,
                    "capacity_source": source,
                })),
                Some(self.attempt_number),
                Some(self.iteration_number),
            );
        }
        if !watch.midturn_armed
            && ratio >= self.trigger_ratio
            && self.recoveries_used.load(Ordering::SeqCst) < self.max_recoveries
        {
            watch.midturn_armed = true;
            watch.midturn_occupancy = occupancy;
            self.signal.request();
        }
    }

    fn on_message(&self, msg: &Value) {
        self.telemetry
            .sdk_message(msg, self.attempt_number, self.iteration_number);
        let spent = self.spend().observe(msg);
        if spent {
            self.save_spend();
        }
        let kind = message_kind(msg);
        let mut touched = false;
        {
            let mut watch = self.lock();
            if matches!(kind, MessageKind::Assistant) {
                for chunk in assistant_text_chunks(msg) {
                    watch.partial_transcript.push_str(&chunk);
                }
            }
            if matches!(kind, MessageKind::Assistant | MessageKind::Usage)
                && let Some(usage) = message_usage(msg)
            {
                watch.accumulated_estimate = occupancy_from_value(usage);
                touched = true;
            }
        }
        if touched {
            self.check();
        }
    }

    fn on_context_reading(&self, reading: &Value) {
        self.lock().latest_sdk_reading = Some(reading.clone());
        let moved = self.spend().read_context(reading);
        if moved {
            self.save_spend();
        }
        self.check();
    }
}

pub const INVOCATION_TEARDOWN_SECONDS: f64 = DEFAULT_KILL_GRACE.as_secs_f64() * 2.0;

async fn stop_invocation(invocation: InvokeFuture, abort: &InvocationAbort) {
    abort.abort();
    if abort.is_bound() {
        let _ = tokio::time::timeout(
            Duration::from_secs_f64(INVOCATION_TEARDOWN_SECONDS),
            invocation,
        )
        .await;
    }
}

async fn run_invocation(
    run: &Run,
    invoker: &InvokeFn,
    mut request: InvocationRequest,
    hang_timeout: Option<f64>,
    agent_ceiling: Option<f64>,
    attempt_number: u32,
    iteration_number: u32,
) -> Result<IterationResult, AttemptError> {
    if run
        .shutdown
        .as_ref()
        .is_some_and(super::ShutdownSignal::is_triggered)
    {
        return Err(AttemptError::Interrupted);
    }
    let hang_timeout = hang_timeout.filter(|timeout| *timeout > 0.0);
    let last_activity = Arc::new(Mutex::new(run.monotonic()));
    if hang_timeout.is_some() {
        let base = request.observers.on_message.take();
        let mclock = run.mclock.clone();
        let heartbeat = last_activity.clone();
        request.observers.on_message = Some(Arc::new(move |msg: &Value| {
            if let Ok(mut slot) = heartbeat.lock() {
                *slot = mclock();
            }
            if let Some(base) = &base {
                base(msg);
            }
        }));
    }
    let tick = hang_timeout.map(|timeout| {
        Duration::from_secs_f64((timeout / 4.0).clamp(
            HANG_WATCHDOG_MIN_TICK_SECONDS,
            HANG_WATCHDOG_MAX_TICK_SECONDS,
        ))
    });
    let abort = InvocationAbort::new();
    request.abort = Some(abort.clone());
    let deadline = Deadline::from_ceiling(agent_ceiling.map(Duration::from_secs_f64));
    let deadline_sleep = async {
        match deadline.remaining() {
            Some(remaining) => tokio::time::sleep(remaining).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(deadline_sleep);
    let mut invocation = invoker(request);
    loop {
        tokio::select! {
            biased;
            result = &mut invocation => return Ok(result),
            _ = &mut deadline_sleep => {
                let ceiling = agent_ceiling.unwrap_or_default();
                let elapsed = deadline.elapsed().as_secs_f64();
                run.telemetry.emit(
                    "harness.deadline_exceeded",
                    object(json!({
                        "iteration": iteration_number,
                        "deadline_class": DeadlineClass::AgentIteration.as_str(),
                        "ceiling_seconds": ceiling,
                        "elapsed_seconds": elapsed,
                    })),
                    Some(attempt_number),
                    None,
                );
                stop_invocation(invocation, &abort).await;
                return Err(AttemptError::Deadline {
                    ceiling_seconds: ceiling,
                    elapsed_seconds: elapsed,
                });
            }
            _ = async {
                match tick {
                    Some(tick) => tokio::time::sleep(tick).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let Some(hang_timeout) = hang_timeout else { continue };
                let last = last_activity.lock().map(|s| *s).unwrap_or(0.0);
                let silence = run.monotonic() - last;
                if silence > hang_timeout {
                    run.telemetry.emit(
                        "harness.hang_detected",
                        object(json!({
                            "iteration": iteration_number,
                            "hang_timeout_seconds": hang_timeout,
                            "silence_seconds": silence,
                        })),
                        Some(attempt_number),
                        None,
                    );
                    stop_invocation(invocation, &abort).await;
                    return Err(AttemptError::Hang {
                        timeout_seconds: hang_timeout,
                        silence_seconds: silence,
                    });
                }
            }
            _ = wait_shutdown(run.shutdown.as_ref()) => {
                stop_invocation(invocation, &abort).await;
                return Err(AttemptError::Interrupted);
            }
        }
    }
}

fn collect_prior_findings(
    run: &Run,
    current_attempt_number: u32,
    grader_type: crate::task::GraderType,
) -> Result<Vec<(String, u32, String, u32)>, AttemptError> {
    use crate::store::GraderResultStore;
    if current_attempt_number <= 1 {
        return Ok(Vec::new());
    }
    for prior in (1..current_attempt_number).rev() {
        let rows = run.store.list_grader_results(&run.run_id, prior)?;
        let mut failing: Vec<_> = rows
            .into_iter()
            .filter(|r| r.grader_type == grader_type && !r.passed)
            .collect();
        if failing.is_empty() {
            continue;
        }
        failing.sort_by_key(|r| r.ordinal);
        return Ok(failing
            .into_iter()
            .map(|row| {
                let summary = row
                    .payload
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                (
                    row.grader_name
                        .clone()
                        .unwrap_or_else(|| "<unnamed>".to_owned()),
                    row.attempt_number,
                    summary,
                    row.ordinal,
                )
            })
            .collect());
    }
    Ok(Vec::new())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn drive_iterations(
    run: &Run,
    task: &Task,
    config: &HarnessConfig,
    invoker: &InvokeFn,
    attempt: &mut Attempt,
    transcript_graders: &[TranscriptGrader],
    loop_guard: &mut LoopGuard,
    recovery_state: &mut RecoveryState,
) -> Result<Driven, AttemptError> {
    use crate::prompt::{ManualFinding, RubricFindings};
    use crate::task::GraderType;

    let attempt_number = attempt.number;
    let mut driven = Driven {
        result: None,
        iterations_run: 0,
        wall_seconds: 0.0,
        loop_guard_verdict: None,
        recovery_trigger: None,
        transient_exhausted: false,
        session_limit: None,
        unopened: None,
    };
    let started_monotonic = run.monotonic();

    let prior_rubric_findings: Vec<RubricFindings> =
        collect_prior_findings(run, attempt_number, GraderType::Rubric)?
            .into_iter()
            .map(|(name, number, summary, ordinal)| {
                RubricFindings::new(name, number, summary).with_ordinal(ordinal)
            })
            .collect();
    let prior_manual_findings: Vec<ManualFinding> =
        collect_prior_findings(run, attempt_number, GraderType::Manual)?
            .into_iter()
            .map(|(name, number, summary, ordinal)| {
                ManualFinding::new(name, number, summary).with_ordinal(ordinal)
            })
            .collect();
    let pending_handoff = recovery_state.pending_handoff.take();
    let mut resume_session = recovery_state.resume_session.clone();

    let steering_run = Arc::new(SteeringRun {
        store: run.store.clone(),
        lifecycle: run.lifecycle.clone(),
        run_id: run.run_id.clone(),
        clock: run.clock.clone(),
    });

    let mut iteration_number: u32 = 0;
    while iteration_number < config.max_iterations_per_attempt {
        iteration_number += 1;
        driven.iterations_run = iteration_number;

        let fresh_prompt = build_iteration_prompt(
            task,
            &run.snapshot(),
            &IterationInputs {
                max_retries: config.max_retries,
                prior_rubric_findings: prior_rubric_findings.clone(),
                prior_manual_findings: prior_manual_findings.clone(),
                recovery_handoff: if iteration_number == 1 {
                    pending_handoff.clone()
                } else {
                    None
                },
            },
        );

        let recovery_signal = RecoverySignal::new();
        let checker = Arc::new(ThresholdChecker {
            watch: Mutex::new(IterationWatch::default()),
            telemetry: run.telemetry.clone(),
            context_window_tokens: config.context_window_tokens,
            trigger_ratio: config.context_recovery_trigger_ratio,
            max_recoveries: config.max_context_recoveries,
            recoveries_used: recovery_state.recoveries_used.clone(),
            signal: recovery_signal.clone(),
            attempt_number,
            iteration_number,
            spend: Mutex::default(),
            attempt: attempt.clone(),
            run: steering_run.clone(),
        });
        let conversation_opened = Arc::new(AtomicBool::new(false));
        let on_message = {
            let checker = checker.clone();
            let opened = conversation_opened.clone();
            let sessions = config.continue_conversation.then(|| steering_run.clone());
            Arc::new(move |msg: &Value| {
                checker.on_message(msg);
                if msg.get("type").and_then(Value::as_str)
                    != Some(EventType::SessionStarted.as_str())
                {
                    return;
                }
                opened.store(true, Ordering::SeqCst);
                if let Some(run) = &sessions
                    && let Some(id) = msg.pointer("/payload/session_id").and_then(Value::as_str)
                {
                    run.record_session(id, attempt_number);
                }
            })
        };
        let context_observer = {
            let checker = checker.clone();
            Arc::new(move |reading: &Value| checker.on_context_reading(reading))
        };
        let on_command_applied = {
            let steering = steering_run.clone();
            Arc::new(
                move |command: &crate::store::ControlCommandRecord,
                      fact: &crate::events::CommandApplied| {
                    steering.ledger(command, fact, Some(attempt_number));
                },
            )
        };

        let agent_ceiling = override_ceiling(
            task.budgets.agent_iteration_seconds.map(|s| s.as_f64()),
            config.deadlines.for_class(DeadlineClass::AgentIteration),
        );
        let resumed = resume_session.take();
        let mut request = InvocationRequest {
            prompt: match resumed {
                Some(_) => continuing_prompt(&fresh_prompt),
                None => fresh_prompt.clone(),
            },
            transcript_graders: transcript_graders.to_vec(),
            attempt_number,
            iteration_number,
            checkpoint_nudge_seconds: Some(config.checkpoint_nudge_seconds),
            agent_iteration_ceiling_seconds: agent_ceiling,
            resume_session_id: resumed,
            abort: None,
            observers: InvocationObservers {
                on_message: Some(on_message),
                context_observer: Some(context_observer),
                recovery_interrupt: Some(recovery_signal.clone()),
                on_command_applied: Some(on_command_applied),
                checkpoint_progress_probe: config.checkpoint_progress_probe.clone(),
            },
        };
        let hang_timeout = config.loop_guard.hang_timeout_seconds;

        let mut transient_retries: u32 = 0;
        let iteration_result: Option<IterationResult> = loop {
            conversation_opened.store(false, Ordering::SeqCst);
            checker.spend().begin_invocation();
            let result = run_invocation(
                run,
                invoker,
                request.clone(),
                hang_timeout,
                agent_ceiling,
                attempt_number,
                iteration_number,
            )
            .await;
            if conversation_opened.load(Ordering::SeqCst) {
                recovery_state.resume_session = None;
            }
            let cut_short = match &result {
                Err(_) => true,
                Ok(result) => result.failure.as_ref().is_some_and(|failure| {
                    [FAILURE_HARNESS_RECOVERY, FAILURE_OPERATOR_INTERRUPT]
                        .contains(&failure.error_type.as_str())
                }),
            };
            if cut_short {
                checker.spend().record(attempt);
                steering_run.save_running(attempt);
            }
            let result = result?;
            if let Some(failure) = &result.failure {
                if failure.error_type == FAILURE_HARNESS_RECOVERY {
                    let watch = checker.lock();
                    driven.recovery_trigger = Some(RecoveryTrigger {
                        occupancy_tokens: watch.midturn_occupancy,
                        transcript_tail: watch.partial_transcript.clone(),
                        iteration_number,
                        trigger: RECOVERY_TRIGGER_MID_TURN,
                    });
                    driven.wall_seconds = run.monotonic() - started_monotonic;
                    break None;
                }
                if failure.error_type == FAILURE_OPERATOR_INTERRUPT {
                    return Err(AttemptError::Interrupted);
                }
            }

            let unopened = result.failure.as_ref().filter(|_| {
                request.resume_session_id.is_some() && result.signals.session_id.is_none()
            });
            if let Some(failure) = unopened
                && result.signals.conversation_lost
            {
                run.telemetry.emit(
                    "harness.conversation_lost",
                    object(json!({
                        "iteration": iteration_number,
                        "session_id": request.resume_session_id,
                        "error_type": failure.error_type,
                        "message": failure.message,
                    })),
                    Some(attempt_number),
                    Some(iteration_number),
                );
                request.resume_session_id = None;
                recovery_state.resume_session = None;
                request.prompt.clone_from(&fresh_prompt);
                continue;
            }

            if unopened.is_some() {
                recovery_state
                    .resume_session
                    .clone_from(&request.resume_session_id);
            }
            driven.unopened = unopened.map(|failure| failure.message.clone());
            let transient_reason = iteration_is_transient_rate_limit(&result).or_else(|| {
                unopened.map(|failure| format!("conversation_not_reopened:{}", failure.error_type))
            });
            let session_now = run.now();
            let derived = if result.envelope.as_valid().is_some() {
                None
            } else {
                derive_session_limit_reset_utc(
                    &result.signals.rate_limit_events,
                    &result.transcript,
                    session_now,
                )
                .or_else(|| {
                    (config.continue_conversation && result.signals.usage_limited)
                        .then(|| SessionLimitReset::assumed(session_now))
                })
                .map(|reset| {
                    if config.continue_conversation && config.park_on_limit {
                        let refusals = run.with_lifecycle(|lc| lc.consecutive_limit_refusals());
                        reset.at_least_a_short_wait(session_now, refusals)
                    } else {
                        reset
                    }
                })
            };
            if let Some(derived) = derived
                && derived.reset_at > session_now
            {
                driven.session_limit = Some(derived);
                driven.transient_exhausted = true;
                run.telemetry.emit(
                    "harness.session_limit",
                    object(json!({
                        "iteration": iteration_number,
                        "reason": transient_reason.clone().unwrap_or_else(|| "session_limit_refusal".to_owned()),
                        "reset_at": format_timestamp(&derived.reset_at),
                        "source": derived.source.as_str(),
                        "classification": FaultClass::Transient.as_str(),
                    })),
                    Some(attempt_number),
                    Some(iteration_number),
                );
                break Some(result);
            }
            let Some(transient_reason) = transient_reason else {
                break Some(result);
            };
            if transient_retries >= config.max_transient_retries {
                driven.transient_exhausted = true;
                run.telemetry.emit(
                    "harness.transient_exhausted",
                    object(json!({
                        "iteration": iteration_number,
                        "reason": transient_reason,
                        "invocations": transient_retries + 1,
                        "max_transient_retries": config.max_transient_retries,
                        "classification": FaultClass::Transient.as_str(),
                    })),
                    Some(attempt_number),
                    Some(iteration_number),
                );
                break Some(result);
            }
            let delay = config.transient_backoff.delay_for(transient_retries);
            transient_retries += 1;
            run.telemetry.emit(
                "harness.transient_retry",
                object(json!({
                    "iteration": iteration_number,
                    "reason": transient_reason,
                    "retry": transient_retries,
                    "max_transient_retries": config.max_transient_retries,
                    "delay_seconds": delay,
                    "classification": FaultClass::Transient.as_str(),
                })),
                Some(attempt_number),
                Some(iteration_number),
            );
            match &config.transient_sleep {
                Some(sleep) => sleep(delay).await,
                None => tokio::time::sleep(Duration::from_secs_f64(delay)).await,
            }
            if config.continue_conversation
                && let Some(session) = result.signals.session_id
            {
                request.resume_session_id = Some(session);
                request.prompt = continuing_prompt(&fresh_prompt);
            }
        };

        let Some(result) = iteration_result else {
            driven.result = None;
            break;
        };
        driven.wall_seconds = run.monotonic() - started_monotonic;

        let usage_breakdown = match &result.usage {
            Some(usage) => {
                let mut out = Usage::new();
                for key in USAGE_TOKEN_KEYS {
                    out.insert(key.to_owned(), usage.get(key).copied().unwrap_or(0));
                }
                out
            }
            None => build_usage_breakdown(&result.messages),
        };
        let mut usage_payload = JsonObject::new();
        for key in USAGE_TOKEN_KEYS {
            usage_payload.insert(
                key.to_owned(),
                json!(usage_breakdown.get(key).copied().unwrap_or(0)),
            );
        }
        usage_payload.insert(
            "total_tokens".into(),
            json!(total_tokens_from_usage_map(&usage_breakdown)),
        );
        let mut completed = object(json!({
            "iteration": iteration_number,
            "envelope": envelope_payload(&result.envelope),
            "failure": result.failure.as_ref().map(|f| json!({
                "error_type": f.error_type,
                "message": f.message,
            })),
            "stop_reason": result.signals.stop_reason,
            "rate_limited": !result.signals.rate_limit_events.is_empty(),
            "usage": usage_payload,
            "total_cost_usd": result.signals.total_cost_usd,
            "num_turns": result.signals.num_turns,
        }));
        if result.signals.cost_estimated {
            completed.insert("cost_estimated".into(), json!(true));
        }
        run.telemetry.emit(
            "harness.iteration_completed",
            completed,
            Some(attempt_number),
            None,
        );

        let get = |key: &str| usage_breakdown.get(key).copied().unwrap_or(0);
        attempt.input_tokens += get("input_tokens");
        attempt.output_tokens += get("output_tokens");
        attempt.cache_creation_input_tokens += get("cache_creation_input_tokens");
        attempt.cache_read_input_tokens += get("cache_read_input_tokens");
        attempt.iterations_completed = u64::from(iteration_number);
        if let Some(turns) = result.signals.num_turns {
            attempt.turns += turns;
        }
        if let Some(cost) = result.signals.total_cost_usd {
            attempt.add_cost(cost, result.signals.cost_estimated);
        }
        checker.spend().record_context(attempt);
        attempt.last_activity_at = Some(run.now());
        let version = run.with_lifecycle(|lc| lc.version);
        run.store
            .save_attempt(&run.run_id, attempt, Some(version))?;

        if result.failure.is_some() {
            driven.result = Some(result);
            break;
        }

        driven.loop_guard_verdict = loop_guard.observe(&result.signals.tool_interactions);
        if driven.loop_guard_verdict.is_some() {
            driven.result = Some(result);
            break;
        }

        let is_continue = matches!(
            &result.envelope,
            EnvelopeResult::Valid(v) if v.intent == Intent::Continue
        );
        if let Some(capacity) = config.context_window_tokens
            && recovery_state.recoveries_used.load(Ordering::SeqCst) < config.max_context_recoveries
            && is_continue
        {
            let occupancy = occupancy_from_usage(&usage_breakdown);
            let threshold = capacity as f64 * config.context_recovery_trigger_ratio;
            if occupancy as f64 >= threshold {
                driven.recovery_trigger = Some(RecoveryTrigger {
                    occupancy_tokens: occupancy,
                    transcript_tail: result.transcript.clone(),
                    iteration_number,
                    trigger: RECOVERY_TRIGGER_BOUNDARY,
                });
                driven.result = Some(result);
                break;
            }
        }

        driven.result = Some(result);
        if !is_continue {
            break;
        }
    }
    Ok(driven)
}

pub(super) struct SteeringRun {
    pub store: Arc<super::MirroringStore>,
    pub lifecycle: Arc<Mutex<crate::lifecycle::Lifecycle>>,
    pub run_id: String,
    pub clock: crate::invoker_client::Clock,
}

impl SteeringRun {
    fn record_session(&self, session_id: &str, attempt_number: u32) {
        use crate::events::{DomainEvent, DomainEventPayload, SessionRecorded};
        use crate::store::DomainEventStore;
        let mut lifecycle = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if lifecycle.session_id == session_id {
            return;
        }
        let mut event = DomainEvent::new(
            self.run_id.clone(),
            (self.clock)(),
            DomainEventPayload::SessionRecorded(SessionRecorded {
                session_id: session_id.to_owned(),
            }),
        );
        event.attempt_number = Some(attempt_number);
        match self.store.append_domain_event(&event, lifecycle.version) {
            Ok(folded) => {
                lifecycle.replace_from(&folded);
                lifecycle.attempts = folded.attempts;
            }
            Err(err) => eprintln!(
                "flywheel: conversation id of run {} not recorded: {}: {err}",
                self.run_id,
                super::store_error_type(&err)
            ),
        }
    }

    fn save_running(&self, attempt: &Attempt) {
        let version = self
            .lifecycle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .version;
        if let Err(err) = self
            .store
            .save_attempt(&self.run_id, attempt, Some(version))
        {
            eprintln!(
                "flywheel: usage of run {} attempt {} not recorded: {}: {err}",
                self.run_id,
                attempt.number,
                super::store_error_type(&err)
            );
        }
    }

    pub fn ledger(
        &self,
        command: &crate::store::ControlCommandRecord,
        fact: &crate::events::CommandApplied,
        attempt_number: Option<u32>,
    ) {
        use crate::events::{DomainEvent, DomainEventPayload};
        use crate::store::{ControlCommandStore, DomainEventStore};
        let mut event = DomainEvent::new(
            self.run_id.clone(),
            (self.clock)(),
            DomainEventPayload::CommandApplied(fact.clone()),
        );
        event.attempt_number = attempt_number;
        {
            let mut lifecycle = self
                .lifecycle
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match self.store.append_domain_event(&event, lifecycle.version) {
                Ok(folded) => {
                    lifecycle.replace_from(&folded);
                    lifecycle.attempts = folded.attempts;
                }
                Err(err) => {
                    eprintln!(
                        "flywheel: steering ledger append failed for command {:?} ({}): {}: {err}",
                        command.id,
                        command.kind,
                        super::store_error_type(&err)
                    );
                    return;
                }
            }
        }
        let Some(id) = command.id else {
            return;
        };
        if let Err(err) = self.store.delete_command(id) {
            eprintln!(
                "flywheel: applied control command row {id:?} could not be deleted: {}: {err}",
                super::store_error_type(&err)
            );
        }
    }
}

pub(super) fn transcript_graders(task: &Task) -> Vec<TranscriptGrader> {
    task.graders
        .iter()
        .filter_map(|g| match g {
            Grader::Transcript(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}
