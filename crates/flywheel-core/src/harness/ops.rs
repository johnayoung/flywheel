use super::iterate::SteeringRun;
use super::requires::{graders_by_name, parse_blocked_requires_json};
use super::state::{Run, object};
use super::telemetry::{MirroringStore, RunTelemetry, SharedSink};
use super::validate::awaiting_approval_payload;
use super::{append_seed, default_clock, default_monotonic};
use crate::deadline_config::DeadlineClass;
use crate::envelope::BlockedRequirement;
use crate::events::{AttemptFinalized, AwaitingApproval, DomainEventPayload};
use crate::grader_manual::{
    ManualGate, build_approve_result, build_reject_result, next_pending_manual_gate,
};
use crate::invoker_client::{
    CONTROL_COMMAND_APPROVE, CONTROL_COMMAND_REJECT, Clock, GateBinding, command_applied_event,
};
use crate::lifecycle::{Lifecycle, Outcome, Status, StopReason};
use crate::store::{
    AttemptStore, ControlCommandRecord, ControlCommandStore, GraderResultStore, HarnessStore,
    JsonObject, LifecycleStore, StoreError, TaskStore,
};
use crate::task::{Grader, Task};
use serde_json::{Value, json};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct FinalizeStrandedOptions {
    pub reason: String,
    pub classification: String,
    pub stop_reason: StopReason,
    pub sink: Option<SharedSink>,
    pub now: Option<Clock>,
}

impl Default for FinalizeStrandedOptions {
    fn default() -> Self {
        Self {
            reason: "worker interrupted before finalization".to_owned(),
            classification: "worker_interrupted".to_owned(),
            stop_reason: StopReason::WorkerInterrupted,
            sink: None,
            now: None,
        }
    }
}

impl fmt::Debug for FinalizeStrandedOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FinalizeStrandedOptions")
            .field("reason", &self.reason)
            .field("classification", &self.classification)
            .field("stop_reason", &self.stop_reason)
            .field("sink", &self.sink.is_some())
            .finish_non_exhaustive()
    }
}

impl FinalizeStrandedOptions {
    pub fn with_sink(mut self, sink: SharedSink) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn with_now(mut self, now: Clock) -> Self {
        self.now = Some(now);
        self
    }
}

fn session(
    store: Arc<dyn HarnessStore>,
    run_id: &str,
    sink: Option<SharedSink>,
    now: Option<Clock>,
) -> (Arc<MirroringStore>, Arc<RunTelemetry>, Clock) {
    let clock = now.unwrap_or_else(default_clock);
    let telemetry = Arc::new(RunTelemetry::new(sink, run_id.to_owned(), clock.clone()));
    let store = Arc::new(MirroringStore::new(store, telemetry.clone()));
    (store, telemetry, clock)
}

pub fn seed_lifecycle(
    task: &Task,
    lifecycle: &mut Lifecycle,
    store: Arc<dyn HarnessStore>,
    sink: Option<SharedSink>,
    now: Option<Clock>,
) -> Result<(), StoreError> {
    let (store, telemetry, clock) = session(store, &lifecycle.run_id, sink, now);
    lifecycle.task_content_hash = store.save_task(task, clock())?;
    let run = Run::new(
        store,
        telemetry,
        lifecycle.clone(),
        clock,
        default_monotonic(),
        None,
    );
    let seeded = append_seed(&run, lifecycle);
    *lifecycle = run.snapshot();
    seeded
}

pub fn abandon_seeded_lifecycle(
    store: Arc<dyn HarnessStore>,
    run_id: &str,
    sink: Option<SharedSink>,
    now: Option<Clock>,
) -> Result<bool, StoreError> {
    let (store, telemetry, clock) = session(store, run_id, sink, now);
    let Some(lifecycle) = store.load_lifecycle(run_id)? else {
        return Ok(false);
    };
    if lifecycle.status != Status::Pending {
        return Ok(false);
    }
    let run = Run::new(
        store,
        telemetry,
        lifecycle,
        clock,
        default_monotonic(),
        None,
    );
    run.transition(Status::Interrupted, "")?;
    Ok(true)
}

pub fn finalize_stranded_lifecycle(
    store: Arc<dyn HarnessStore>,
    run_id: &str,
    options: FinalizeStrandedOptions,
) -> Result<bool, StoreError> {
    let (store, telemetry, clock) = session(store, run_id, options.sink, options.now);
    let Some(lifecycle) = store.load_lifecycle(run_id)? else {
        return Ok(false);
    };
    if !matches!(lifecycle.status, Status::Running | Status::Validating) {
        return Ok(false);
    }
    let from_status = lifecycle.status;
    let run = Run::new(
        store.clone(),
        telemetry,
        lifecycle,
        clock,
        default_monotonic(),
        None,
    );

    let attempts = store.list_attempts(run_id)?;
    let open: Vec<_> = attempts.iter().filter(|a| a.ended_at.is_none()).collect();
    let last_attempt_number = open
        .last()
        .map(|a| a.number)
        .or_else(|| attempts.last().map(|a| a.number));
    for attempt in open {
        let ended_at = run.now();
        run.append_payload(
            ended_at,
            Some(attempt.number),
            DomainEventPayload::AttemptFinalized(AttemptFinalized {
                number: attempt.number,
                outcome: Outcome::InternalError,
                ended_at,
                agent_output: attempt.agent_output.clone(),
                error: options.reason.clone(),
                stop_reason: Some(options.stop_reason.clone()),
            }),
        )?;
        run.emit_attempt_finalized(attempt.number, Outcome::InternalError, &options.reason);
    }
    run.emit(
        "harness.crash",
        object(json!({
            "classification": options.classification,
            "message": options.reason,
            "from_status": from_status.as_str(),
        })),
        last_attempt_number,
    );
    run.transition(Status::Interrupted, "")?;
    Ok(true)
}

#[derive(Debug, Clone, PartialEq)]
pub struct RecheckOutcome {
    pub applied: bool,
    pub reason: String,
    pub per_predicate: Vec<JsonObject>,
}

impl RecheckOutcome {
    fn not_blocked() -> Self {
        Self {
            applied: false,
            reason: "not_blocked".to_owned(),
            per_predicate: Vec::new(),
        }
    }
}

#[derive(Clone)]
pub struct RecheckOptions {
    pub dry_run: bool,
    pub cwd: Option<PathBuf>,
    pub command_timeout: Option<Duration>,
    pub sink: Option<SharedSink>,
    pub now: Option<Clock>,
}

impl Default for RecheckOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            cwd: None,
            command_timeout: Some(Duration::from_secs_f64(
                DeadlineClass::CommandGrader.default_seconds(),
            )),
            sink: None,
            now: None,
        }
    }
}

impl fmt::Debug for RecheckOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RecheckOptions")
            .field("dry_run", &self.dry_run)
            .field("cwd", &self.cwd)
            .field("sink", &self.sink.is_some())
            .finish_non_exhaustive()
    }
}

impl RecheckOptions {
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_command_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.command_timeout = timeout;
        self
    }

    pub fn with_sink(mut self, sink: SharedSink) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn with_now(mut self, now: Clock) -> Self {
        self.now = Some(now);
        self
    }
}

fn predicate_entry(kind: &str, identifier: Value, satisfied: bool, detail: &str) -> JsonObject {
    object(json!({
        "type": kind,
        "identifier": identifier,
        "satisfied": satisfied,
        "detail": detail,
    }))
}

pub fn evaluate_blocked_predicate(
    req: &BlockedRequirement,
    task: &Task,
    cwd: Option<&Path>,
    timeout: Option<Duration>,
) -> JsonObject {
    match req {
        BlockedRequirement::CommandGrader { name } => {
            let grader = graders_by_name(task).get(name.as_str()).copied();
            let Some(Grader::Command(grader)) = grader else {
                return predicate_entry("command_grader", json!(name), false, "grader not found");
            };
            let detail = match run_predicate_command(&grader.run, cwd, timeout) {
                Ok(exit_code) => {
                    return predicate_entry(
                        "command_grader",
                        json!(name),
                        exit_code == 0,
                        &format!("exit_code={exit_code}"),
                    );
                }
                Err(detail) => detail,
            };
            predicate_entry("command_grader", json!(name), false, &detail)
        }
        BlockedRequirement::FileExists { path, present } => {
            let probe = match cwd {
                Some(cwd) if !Path::new(path).is_absolute() => cwd.join(path),
                _ => PathBuf::from(path),
            };
            let exists = probe.exists();
            let satisfied = if *present { exists } else { !exists };
            let observed = if exists { "present" } else { "absent" };
            let expected = if *present { "present" } else { "absent" };
            let detail = if satisfied {
                observed.to_owned()
            } else {
                format!("observed={observed}, expected={expected}")
            };
            predicate_entry("file_exists", json!(path), satisfied, &detail)
        }
        BlockedRequirement::EnvVarSet { name } => {
            let satisfied = std::env::var(name).is_ok_and(|v| !v.is_empty());
            predicate_entry(
                "env_var_set",
                json!(name),
                satisfied,
                if satisfied { "set" } else { "unset_or_empty" },
            )
        }
    }
}

fn run_predicate_command(
    run: &str,
    cwd: Option<&Path>,
    timeout: Option<Duration>,
) -> Result<i32, String> {
    use std::process::{Command, Stdio};
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(run)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    let mut child = command
        .spawn()
        .map_err(|err| format!("subprocess failed to start: {err}"))?;
    let Some(timeout) = timeout else {
        let status = child
            .wait()
            .map_err(|err| format!("subprocess wait failed: {err}"))?;
        return Ok(exit_code_of(&status));
    };
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(exit_code_of(&status)),
            Ok(None) => {}
            Err(err) => return Err(format!("subprocess wait failed: {err}")),
        }
        if started.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "timed out after {}s",
                crate::task::python_float_repr(timeout.as_secs_f64())
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn exit_code_of(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return -signal;
        }
    }
    -1
}

pub fn recheck_blocked_lifecycle(
    store: Arc<dyn HarnessStore>,
    run_id: &str,
    task: &Task,
    options: RecheckOptions,
) -> Result<RecheckOutcome, StoreError> {
    let (store, telemetry, clock) = session(store, run_id, options.sink, options.now);
    let Some(lifecycle) = store.load_lifecycle(run_id)? else {
        return Ok(RecheckOutcome::not_blocked());
    };
    if lifecycle.status != Status::Interrupted {
        return Ok(RecheckOutcome::not_blocked());
    }
    let Some(snapshot) = lifecycle.blocked_requires_json.clone() else {
        return Ok(RecheckOutcome::not_blocked());
    };
    let run = Run::new(
        store,
        telemetry,
        lifecycle,
        clock,
        default_monotonic(),
        None,
    );

    let parsed = match parse_blocked_requires_json(&snapshot) {
        Ok(parsed) => parsed,
        Err(error) => {
            let per_predicate = vec![predicate_entry("parse_error", Value::Null, false, &error)];
            run.emit(
                "harness.recheck_attempted",
                object(json!({
                    "per_predicate": per_predicate,
                    "all_satisfied": false,
                    "dry_run": options.dry_run,
                })),
                None,
            );
            return Ok(RecheckOutcome {
                applied: false,
                reason: format!("parse_error: {error}"),
                per_predicate,
            });
        }
    };

    let evaluated: Vec<JsonObject> = parsed
        .iter()
        .map(|req| {
            evaluate_blocked_predicate(req, task, options.cwd.as_deref(), options.command_timeout)
        })
        .collect();
    let all_satisfied = evaluated
        .iter()
        .all(|p| p.get("satisfied").and_then(Value::as_bool).unwrap_or(false));
    run.emit(
        "harness.recheck_attempted",
        object(json!({
            "per_predicate": evaluated,
            "all_satisfied": all_satisfied,
            "dry_run": options.dry_run,
        })),
        None,
    );
    if options.dry_run {
        return Ok(RecheckOutcome {
            applied: false,
            reason: "dry_run".to_owned(),
            per_predicate: evaluated,
        });
    }
    if !all_satisfied {
        return Ok(RecheckOutcome {
            applied: false,
            reason: "unsatisfied".to_owned(),
            per_predicate: evaluated,
        });
    }
    run.transition(Status::Ready, "")?;
    run.emit(
        "harness.unblocked",
        object(json!({
            "from_status": Status::Interrupted.as_str(),
            "to_status": Status::Ready.as_str(),
        })),
        None,
    );
    Ok(RecheckOutcome {
        applied: true,
        reason: "unblocked".to_owned(),
        per_predicate: evaluated,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveApprovalOutcome {
    pub applied: bool,
    pub reason: String,
    pub command_id: Option<i64>,
}

impl ResolveApprovalOutcome {
    fn skipped(reason: &str) -> Self {
        Self {
            applied: false,
            reason: reason.to_owned(),
            command_id: None,
        }
    }
}

#[derive(Clone, Default)]
pub struct ResolveApprovalOptions {
    pub max_retries: u32,
    pub sink: Option<SharedSink>,
    pub now: Option<Clock>,
}

impl fmt::Debug for ResolveApprovalOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolveApprovalOptions")
            .field("max_retries", &self.max_retries)
            .field("sink", &self.sink.is_some())
            .finish_non_exhaustive()
    }
}

impl ResolveApprovalOptions {
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_sink(mut self, sink: SharedSink) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn with_now(mut self, now: Clock) -> Self {
        self.now = Some(now);
        self
    }
}

fn reject_feedback_text(payload: &JsonObject) -> &str {
    match payload.get("feedback").and_then(Value::as_str) {
        Some(feedback) if !feedback.is_empty() => feedback,
        _ => crate::grader_manual::NO_FEEDBACK_PLACEHOLDER,
    }
}

fn emit_control_applied(run: &Run, command: &ControlCommandRecord, attempt_number: Option<u32>) {
    run.emit(
        crate::invoker_client::EVENT_CONTROL_APPLIED,
        object(json!({
            "command_id": command.id,
            "kind": command.kind,
            "payload": command.payload,
        })),
        attempt_number,
    );
}

fn emit_control_not_applicable(
    run: &Run,
    command: &ControlCommandRecord,
    reason: &str,
    attempt_number: Option<u32>,
) {
    run.emit(
        crate::invoker_client::EVENT_CONTROL_NOT_APPLICABLE,
        object(json!({
            "command_id": command.id,
            "kind": command.kind,
            "payload": command.payload,
            "reason": reason,
        })),
        attempt_number,
    );
}

pub fn resolve_manual_approval(
    lifecycle: &mut Lifecycle,
    store: Arc<dyn HarnessStore>,
    task: &Task,
    options: ResolveApprovalOptions,
) -> Result<ResolveApprovalOutcome, StoreError> {
    if lifecycle.status != Status::AwaitingApproval {
        return Ok(ResolveApprovalOutcome::skipped("not_awaiting"));
    }
    let Some(ordinal) = lifecycle.awaiting_manual_ordinal else {
        return Ok(ResolveApprovalOutcome::skipped("not_awaiting"));
    };
    let Some(Grader::Manual(grader)) = task.graders.get(ordinal as usize) else {
        return Ok(ResolveApprovalOutcome::skipped("missing_gate"));
    };
    let gate = ManualGate {
        ordinal,
        instruction: grader.instruction.clone(),
        grader_name: grader.name.clone(),
    };

    let (store, telemetry, clock) = session(store, &lifecycle.run_id, options.sink, options.now);
    let run = Run::new(
        store.clone(),
        telemetry,
        lifecycle.clone(),
        clock,
        default_monotonic(),
        None,
    );
    let outcome = resolve_on_run(&run, store, task, &gate, options.max_retries);
    *lifecycle = run.snapshot();
    outcome
}

fn resolve_on_run(
    run: &Run,
    store: Arc<MirroringStore>,
    task: &Task,
    gate: &ManualGate,
    max_retries: u32,
) -> Result<ResolveApprovalOutcome, StoreError> {
    let ordinal = gate.ordinal;
    let attempts = store.list_attempts(&run.run_id)?;
    let Some(attempt_number) = attempts.last().map(|a| a.number) else {
        return Ok(ResolveApprovalOutcome::skipped("no_attempt"));
    };
    let parked = GateBinding {
        awaiting_ordinal: ordinal,
        attempt_number,
    };

    let claimed = store.claim_commands(&run.run_id, run.now())?;
    let mut target = None;
    for command in claimed {
        let decision =
            command.kind == CONTROL_COMMAND_APPROVE || command.kind == CONTROL_COMMAND_REJECT;
        let reason = if !decision {
            "not_a_gate_decision"
        } else if target.is_some() {
            "superseded"
        } else if GateBinding::of_command(&command) == Some(parked) {
            target = Some(command);
            continue;
        } else {
            "not_bound_to_this_gate"
        };
        emit_control_not_applicable(run, &command, reason, Some(attempt_number));
    }
    let Some(target) = target else {
        return Ok(ResolveApprovalOutcome::skipped("no_pending_command"));
    };
    let steering = SteeringRun {
        store: store.clone(),
        lifecycle: run.lifecycle.clone(),
        run_id: run.run_id.clone(),
        clock: run.clock.clone(),
    };
    let artifacts_dir = run.with_lifecycle(|lc| lc.artifacts_dir.clone());

    if target.kind == CONTROL_COMMAND_APPROVE {
        store.append_grader_result(&build_approve_result(
            gate,
            &run.run_id,
            attempt_number,
            "",
            "approved",
            run.now(),
        ))?;
        let reason = match next_pending_manual_gate(task, Some(ordinal)) {
            Some(next_gate) => {
                run.append_payload(
                    run.now(),
                    Some(attempt_number),
                    DomainEventPayload::AwaitingApproval(AwaitingApproval {
                        awaiting_ordinal: next_gate.ordinal,
                    }),
                )?;
                run.emit(
                    "harness.awaiting_approval",
                    awaiting_approval_payload(
                        &next_gate,
                        &run.run_id,
                        attempt_number,
                        &artifacts_dir,
                    ),
                    Some(attempt_number),
                );
                "approved_next_gate"
            }
            None => {
                run.transition(Status::Done, "")?;
                "approved_done"
            }
        };
        run.emit(
            "harness.manual_approved",
            object(json!({"grader_name": gate.grader_name, "awaiting_ordinal": ordinal})),
            Some(attempt_number),
        );
        emit_control_applied(run, &target, Some(attempt_number));
        steering.ledger(
            &target,
            &command_applied_event(&target),
            Some(attempt_number),
        );
        return Ok(ResolveApprovalOutcome {
            applied: true,
            reason: reason.to_owned(),
            command_id: target.id,
        });
    }

    let feedback_text = reject_feedback_text(&target.payload).to_owned();
    store.append_grader_result(&build_reject_result(
        gate,
        &run.run_id,
        attempt_number,
        "",
        &feedback_text,
        run.now(),
    ))?;
    let grader_label = gate
        .grader_name
        .clone()
        .unwrap_or_else(|| "manual".to_owned());
    let error = format!("manual grader '{grader_label}' rejected by operator");
    run.transition(Status::FailedValidation, &error)?;
    run.emit(
        "harness.manual_rejected",
        object(json!({
            "grader_name": gate.grader_name,
            "awaiting_ordinal": ordinal,
            "feedback": feedback_text,
        })),
        Some(attempt_number),
    );
    emit_control_applied(run, &target, Some(attempt_number));
    steering.ledger(
        &target,
        &command_applied_event(&target),
        Some(attempt_number),
    );

    let (eligible, retries) =
        run.with_lifecycle(|lc| (lc.is_retry_eligible(max_retries), lc.retries));
    if eligible {
        run.emit(
            "harness.retry_scheduled",
            object(json!({"retries_used": retries, "max_retries": max_retries})),
            Some(attempt_number),
        );
        run.transition(Status::Ready, "")?;
        return Ok(ResolveApprovalOutcome {
            applied: true,
            reason: "rejected_retry".to_owned(),
            command_id: target.id,
        });
    }
    run.transition(Status::Failed, &error)?;
    Ok(ResolveApprovalOutcome {
        applied: true,
        reason: "rejected_failed".to_owned(),
        command_id: target.id,
    })
}
