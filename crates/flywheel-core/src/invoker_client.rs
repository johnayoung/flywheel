use crate::events::CommandApplied;
use crate::lifecycle::{Lifecycle, Status};
use crate::store::{
    ControlCommandRecord, ControlCommandStore, JsonObject, LifecycleStore, StoreError,
};
use chrono::{DateTime, Utc};
use flywheel_agents::runtime::CancelHandle;
use flywheel_agents::{AgentControl, AgentError};
use serde_json::{Value, json};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::watch;

pub const ENVELOPE_SALVAGE_PROMPT: &str = "Your previous response ended without the required LOOP_STATUS iteration \
envelope. Do not take any further action or make any further edits. \
Emit exactly one iteration envelope now -- the fenced `<!-- LOOP_STATUS \
-->` block defined in your instructions -- describing the state you have \
already reached, and output nothing else.";

pub const CHECKPOINT_NUDGE_PROMPT: &str = "You are close to this iteration's wall-clock time limit and no new commit \
has landed yet. Stop what you are doing and commit your work-in-progress \
NOW as one or more incremental checkpoint commits on the current task \
branch, so no progress is lost if the iteration is cut off. Commit \
whatever is on disk even if it is incomplete; you may keep working \
afterward if time still allows.";

pub const DEFAULT_CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(250);

pub const DEFAULT_CONTEXT_POLL_INTERVAL: Duration = Duration::from_secs(2);

pub const CONTROL_COMMAND_INTERRUPT: &str = "interrupt";
pub const CONTROL_COMMAND_SET_MODEL: &str = "set_model";
pub const CONTROL_COMMAND_SAY: &str = "say";
pub const CONTROL_COMMAND_APPROVE: &str = "approve";
pub const CONTROL_COMMAND_REJECT: &str = "reject";

pub const EVENT_CONTROL_APPLIED: &str = "harness.control_command_applied";
pub const EVENT_CONTROL_FAILED: &str = "harness.control_command_failed";
pub const EVENT_CONTROL_CLAIM_FAILED: &str = "harness.control_command_claim_failed";
pub const EVENT_CONTROL_NOT_APPLICABLE: &str = "harness.control_command_not_applicable";
pub const EVENT_CHECKPOINT_NUDGE: &str = "harness.checkpoint_nudge";

pub const FAILURE_OPERATOR_INTERRUPT: &str = "operator_interrupt";
pub const FAILURE_HARNESS_RECOVERY: &str = "harness_recovery_requested";

pub type AuditEmit = Arc<dyn Fn(&str, &JsonObject) + Send + Sync>;
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;
pub type ContextUsageObserver = Arc<dyn Fn(&Value) + Send + Sync>;
pub type ProgressProbe = Arc<dyn Fn() -> Option<Value> + Send + Sync>;
pub type CommandAppliedObserver = Arc<dyn Fn(&ControlCommandRecord, &CommandApplied) + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct RecoverySignal(Arc<AtomicBool>);

impl RecoverySignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn request(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

fn utc_now_clock() -> Clock {
    Arc::new(Utc::now)
}

fn guarded(f: impl FnOnce()) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlCommandError {
    #[error("control command 'say' payload requires non-empty 'text' (str)")]
    SayText,
    #[error("control command 'set_model' payload 'model' must be str or null")]
    SetModelModel,
    #[error("control command 'reject' payload 'feedback' must be str if provided")]
    RejectFeedback,
    #[error("unknown control command kind: {0:?}")]
    UnknownKind(String),
}

impl ControlCommandError {
    pub const fn error_type(&self) -> &'static str {
        match self {
            ControlCommandError::UnknownKind(_) => "unknown_command_kind",
            _ => "invalid_payload",
        }
    }
}

pub fn payload_text(payload: &JsonObject) -> Result<&str, ControlCommandError> {
    match payload.get("text").and_then(Value::as_str) {
        Some(text) if !text.is_empty() => Ok(text),
        _ => Err(ControlCommandError::SayText),
    }
}

pub fn payload_model(payload: &JsonObject) -> Result<Option<&str>, ControlCommandError> {
    match payload.get("model") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(model)) => Ok(Some(model.as_str())),
        Some(_) => Err(ControlCommandError::SetModelModel),
    }
}

pub fn payload_feedback(payload: &JsonObject) -> Result<Option<&str>, ControlCommandError> {
    match payload.get("feedback") {
        None => Ok(None),
        Some(Value::String(feedback)) => Ok(Some(feedback.as_str())),
        Some(_) => Err(ControlCommandError::RejectFeedback),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dispatch {
    Applied,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ApplyError {
    #[error(transparent)]
    Payload(#[from] ControlCommandError),
    #[error(transparent)]
    Agent(#[from] AgentError),
}

impl ApplyError {
    pub const fn error_type(&self) -> &'static str {
        match self {
            ApplyError::Payload(err) => err.error_type(),
            ApplyError::Agent(err) => err.code(),
        }
    }
}

pub async fn apply_command(
    control: &dyn AgentControl,
    command: &ControlCommandRecord,
) -> Result<Dispatch, ApplyError> {
    match command.kind.as_str() {
        CONTROL_COMMAND_INTERRUPT => {
            control.interrupt().await?;
            Ok(Dispatch::Applied)
        }
        CONTROL_COMMAND_SET_MODEL => {
            let model = payload_model(&command.payload)?.map(str::to_owned);
            control.set_model(model).await?;
            Ok(Dispatch::Applied)
        }
        CONTROL_COMMAND_SAY => {
            let text = payload_text(&command.payload)?.to_owned();
            control.inject_message(text).await?;
            Ok(Dispatch::Applied)
        }
        CONTROL_COMMAND_APPROVE => Ok(Dispatch::NotApplicable),
        CONTROL_COMMAND_REJECT => {
            payload_feedback(&command.payload)?;
            Ok(Dispatch::NotApplicable)
        }
        other => Err(ControlCommandError::UnknownKind(other.to_owned()).into()),
    }
}

pub fn command_applied_event(command: &ControlCommandRecord) -> CommandApplied {
    CommandApplied {
        command_kind: command.kind.clone(),
        command_payload: command.payload.clone(),
        command_id: command.id,
    }
}

pub fn enqueue_say<S: ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    text: &str,
    now: DateTime<Utc>,
) -> Result<ControlCommandRecord, StoreError> {
    let mut payload = JsonObject::new();
    payload.insert("text".into(), json!(text));
    store.enqueue_command(run_id, CONTROL_COMMAND_SAY, payload, now)
}

pub fn enqueue_interrupt<S: ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<ControlCommandRecord, StoreError> {
    store.enqueue_command(run_id, CONTROL_COMMAND_INTERRUPT, JsonObject::new(), now)
}

pub fn enqueue_set_model<S: ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    model: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ControlCommandRecord, StoreError> {
    let mut payload = JsonObject::new();
    payload.insert("model".into(), json!(model));
    store.enqueue_command(run_id, CONTROL_COMMAND_SET_MODEL, payload, now)
}

pub const GATE_BINDING_ORDINAL: &str = "awaiting_ordinal";
pub const GATE_BINDING_ATTEMPT: &str = "attempt_number";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateBinding {
    pub awaiting_ordinal: u32,
    pub attempt_number: u32,
}

impl GateBinding {
    #[must_use]
    pub fn of_parked(lifecycle: &Lifecycle) -> Option<Self> {
        if lifecycle.status != Status::AwaitingApproval {
            return None;
        }
        Some(Self {
            awaiting_ordinal: lifecycle.awaiting_manual_ordinal?,
            attempt_number: lifecycle.attempts.iter().map(|a| a.number).max()?,
        })
    }

    #[must_use]
    pub fn of_command(command: &ControlCommandRecord) -> Option<Self> {
        let field = |key: &str| {
            command
                .payload
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
        };
        Some(Self {
            awaiting_ordinal: field(GATE_BINDING_ORDINAL)?,
            attempt_number: field(GATE_BINDING_ATTEMPT)?,
        })
    }

    pub fn stamp(self, payload: &mut JsonObject) {
        GatePin::from(self).stamp(payload);
    }
}

impl std::fmt::Display for GateBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "awaiting_ordinal={} attempt_number={}",
            self.awaiting_ordinal, self.attempt_number
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GatePin {
    pub awaiting_ordinal: Option<u32>,
    pub attempt_number: Option<u32>,
}

impl GatePin {
    pub fn stamp(self, payload: &mut JsonObject) {
        if let Some(ordinal) = self.awaiting_ordinal {
            payload.insert(GATE_BINDING_ORDINAL.into(), json!(ordinal));
        }
        if let Some(attempt) = self.attempt_number {
            payload.insert(GATE_BINDING_ATTEMPT.into(), json!(attempt));
        }
    }
}

impl From<GateBinding> for GatePin {
    fn from(binding: GateBinding) -> Self {
        Self {
            awaiting_ordinal: Some(binding.awaiting_ordinal),
            attempt_number: Some(binding.attempt_number),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GateDecisionError {
    #[error("run {0:?} is unknown to this store; no command enqueued")]
    UnknownRun(String),
    #[error(
        "run {run_id:?} has no parked manual gate to decide (status={status}); \
         approve/reject apply only to a gate parked at awaiting_approval, nothing enqueued"
    )]
    NotParked { run_id: String, status: String },
    #[error(
        "run {run_id:?} is parked on manual gate {parked}, not the gate this decision \
         names ({requested}); nothing enqueued"
    )]
    GateMismatch {
        run_id: String,
        parked: GateBinding,
        requested: String,
    },
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub fn enqueue_gate_decision<S: LifecycleStore + ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    kind: &str,
    mut payload: JsonObject,
    now: DateTime<Utc>,
) -> Result<(ControlCommandRecord, GateBinding), GateDecisionError> {
    let lifecycle = store
        .load_lifecycle(run_id)?
        .ok_or_else(|| GateDecisionError::UnknownRun(run_id.to_owned()))?;
    let binding =
        GateBinding::of_parked(&lifecycle).ok_or_else(|| GateDecisionError::NotParked {
            run_id: run_id.to_owned(),
            status: lifecycle.status.as_str().to_owned(),
        })?;
    let mut requested = Vec::new();
    let mut admitted = true;
    for (key, parked) in [
        (GATE_BINDING_ORDINAL, binding.awaiting_ordinal),
        (GATE_BINDING_ATTEMPT, binding.attempt_number),
    ] {
        if let Some(value) = payload.get(key) {
            requested.push(format!("{key}={value}"));
            admitted &= value.as_u64() == Some(u64::from(parked));
        }
    }
    if !admitted {
        return Err(GateDecisionError::GateMismatch {
            run_id: run_id.to_owned(),
            parked: binding,
            requested: requested.join(" "),
        });
    }
    binding.stamp(&mut payload);
    Ok((store.enqueue_command(run_id, kind, payload, now)?, binding))
}

pub fn enqueue_approve<S: LifecycleStore + ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    now: DateTime<Utc>,
) -> Result<ControlCommandRecord, GateDecisionError> {
    enqueue_gate_decision(
        store,
        run_id,
        CONTROL_COMMAND_APPROVE,
        JsonObject::new(),
        now,
    )
    .map(|(record, _)| record)
}

pub fn enqueue_reject<S: LifecycleStore + ControlCommandStore + ?Sized>(
    store: &S,
    run_id: &str,
    feedback: Option<&str>,
    now: DateTime<Utc>,
) -> Result<ControlCommandRecord, GateDecisionError> {
    let mut payload = JsonObject::new();
    if let Some(feedback) = feedback {
        payload.insert("feedback".into(), json!(feedback));
    }
    enqueue_gate_decision(store, run_id, CONTROL_COMMAND_REJECT, payload, now)
        .map(|(record, _)| record)
}

pub struct CheckpointNudge {
    probe: ProgressProbe,
    threshold_seconds: f64,
    ceiling_seconds: f64,
    baseline: Value,
    started_at: DateTime<Utc>,
    fired: bool,
}

impl fmt::Debug for CheckpointNudge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointNudge")
            .field("threshold_seconds", &self.threshold_seconds)
            .field("ceiling_seconds", &self.ceiling_seconds)
            .field("baseline", &self.baseline)
            .field("started_at", &self.started_at)
            .field("fired", &self.fired)
            .finish_non_exhaustive()
    }
}

impl CheckpointNudge {
    pub fn arm(
        probe: Option<ProgressProbe>,
        threshold_seconds: Option<f64>,
        ceiling_seconds: Option<f64>,
        started_at: DateTime<Utc>,
    ) -> Option<Self> {
        let probe = probe?;
        let threshold_seconds = threshold_seconds.filter(|t| *t > 0.0)?;
        let ceiling_seconds = ceiling_seconds?;
        let baseline = probe_guarded(&probe)?;
        Some(Self {
            probe,
            threshold_seconds,
            ceiling_seconds,
            baseline,
            started_at,
            fired: false,
        })
    }

    pub fn fired(&self) -> bool {
        self.fired
    }

    pub fn remaining_seconds(&self, now: DateTime<Utc>) -> f64 {
        let elapsed = (now - self.started_at).as_seconds_f64();
        self.ceiling_seconds - elapsed
    }

    pub fn should_fire(&mut self, now: DateTime<Utc>) -> Option<f64> {
        if self.fired {
            return None;
        }
        let remaining = self.remaining_seconds(now);
        if remaining > self.threshold_seconds {
            return None;
        }
        let token = probe_guarded(&self.probe)?;
        if token != self.baseline {
            return None;
        }
        self.fired = true;
        Some(remaining)
    }

    fn audit_payload(&self, remaining: f64) -> JsonObject {
        let mut payload = JsonObject::new();
        payload.insert("ceiling_seconds".into(), json!(self.ceiling_seconds));
        payload.insert("threshold_seconds".into(), json!(self.threshold_seconds));
        payload.insert("remaining_seconds".into(), json!(remaining));
        payload
    }
}

fn probe_guarded(probe: &ProgressProbe) -> Option<Value> {
    catch_unwind(AssertUnwindSafe(|| probe())).ok().flatten()
}

#[derive(Clone)]
pub struct ControlPlane {
    pub store: Arc<dyn ControlCommandStore + Send + Sync>,
    pub run_id: String,
    pub poll_interval: Duration,
    pub audit_emit: Option<AuditEmit>,
    pub clock: Clock,
}

impl fmt::Debug for ControlPlane {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlPlane")
            .field("run_id", &self.run_id)
            .field("poll_interval", &self.poll_interval)
            .field("audit_emit", &self.audit_emit.is_some())
            .finish_non_exhaustive()
    }
}

impl ControlPlane {
    pub fn new(
        store: Arc<dyn ControlCommandStore + Send + Sync>,
        run_id: impl Into<String>,
    ) -> Self {
        Self {
            store,
            run_id: run_id.into(),
            poll_interval: DEFAULT_CONTROL_POLL_INTERVAL,
            audit_emit: None,
            clock: utc_now_clock(),
        }
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_audit_emit(mut self, audit_emit: AuditEmit) -> Self {
        self.audit_emit = Some(audit_emit);
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }
}

#[derive(Debug, Default)]
pub struct DrainReport {
    pub applied: Vec<ControlCommandRecord>,
    pub failed: Vec<(ControlCommandRecord, ApplyError)>,
    pub not_applicable: Vec<ControlCommandRecord>,
    pub interrupt: Option<ControlCommandRecord>,
    pub claim_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatcherStop {
    Finished,
    OperatorInterrupt { command_id: Option<i64> },
    RecoveryRequested,
}

pub struct ControlCommandWatcher {
    store: Option<Arc<dyn ControlCommandStore + Send + Sync>>,
    run_id: String,
    poll_interval: Duration,
    audit_emit: Option<AuditEmit>,
    clock: Clock,
    on_applied: Option<CommandAppliedObserver>,
    context_observer: Option<ContextUsageObserver>,
    context_poll_interval: Duration,
    last_context_poll: Option<tokio::time::Instant>,
    recovery_signal: Option<RecoverySignal>,
    nudge: Option<CheckpointNudge>,
}

impl fmt::Debug for ControlCommandWatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlCommandWatcher")
            .field("run_id", &self.run_id)
            .field("has_store", &self.store.is_some())
            .field("poll_interval", &self.poll_interval)
            .field("nudge", &self.nudge)
            .finish_non_exhaustive()
    }
}

impl Default for ControlCommandWatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl ControlCommandWatcher {
    pub fn new() -> Self {
        Self {
            store: None,
            run_id: String::new(),
            poll_interval: DEFAULT_CONTROL_POLL_INTERVAL,
            audit_emit: None,
            clock: utc_now_clock(),
            on_applied: None,
            context_observer: None,
            context_poll_interval: DEFAULT_CONTEXT_POLL_INTERVAL,
            last_context_poll: None,
            recovery_signal: None,
            nudge: None,
        }
    }

    pub fn with_control_plane(mut self, plane: &ControlPlane) -> Self {
        self.store = Some(plane.store.clone());
        self.run_id = plane.run_id.clone();
        self.poll_interval = plane.poll_interval;
        self.audit_emit = plane.audit_emit.clone();
        self.clock = plane.clock.clone();
        self
    }

    pub fn with_commands(
        mut self,
        store: Arc<dyn ControlCommandStore + Send + Sync>,
        run_id: impl Into<String>,
    ) -> Self {
        self.store = Some(store);
        self.run_id = run_id.into();
        self
    }

    pub fn with_poll_interval(mut self, poll_interval: Duration) -> Self {
        self.poll_interval = poll_interval;
        self
    }

    pub fn with_audit_emit(mut self, audit_emit: AuditEmit) -> Self {
        self.audit_emit = Some(audit_emit);
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_on_applied(mut self, on_applied: CommandAppliedObserver) -> Self {
        self.on_applied = Some(on_applied);
        self
    }

    pub fn with_context_observer(mut self, observer: ContextUsageObserver) -> Self {
        self.context_observer = Some(observer);
        self
    }

    pub fn with_context_poll_interval(mut self, interval: Duration) -> Self {
        self.context_poll_interval = interval;
        self
    }

    pub fn with_recovery_signal(mut self, signal: RecoverySignal) -> Self {
        self.recovery_signal = Some(signal);
        self
    }

    pub fn with_checkpoint_nudge(mut self, nudge: Option<CheckpointNudge>) -> Self {
        self.nudge = nudge;
        self
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    pub fn nudge(&self) -> Option<&CheckpointNudge> {
        self.nudge.as_ref()
    }

    fn emit(&self, kind: &str, payload: JsonObject) {
        if let Some(emit) = &self.audit_emit {
            guarded(|| emit(kind, &payload));
        }
    }

    fn command_payload(command: &ControlCommandRecord) -> JsonObject {
        let mut payload = JsonObject::new();
        payload.insert("command_id".into(), json!(command.id));
        payload.insert("kind".into(), json!(command.kind));
        payload.insert("payload".into(), Value::Object(command.payload.clone()));
        payload
    }

    pub async fn drain_pending(&self, control: &dyn AgentControl) -> DrainReport {
        let mut report = DrainReport::default();
        let Some(store) = &self.store else {
            return report;
        };
        let pending = match store.claim_commands(&self.run_id, (self.clock)()) {
            Ok(pending) => pending,
            Err(err) => {
                let mut payload = JsonObject::new();
                payload.insert("error_type".into(), json!(audit_error_type(&err)));
                payload.insert("message".into(), json!(err.to_string()));
                self.emit(EVENT_CONTROL_CLAIM_FAILED, payload);
                report.claim_failed = true;
                return report;
            }
        };
        for command in pending {
            let dispatched = match apply_command(control, &command).await {
                Ok(dispatch) => dispatch,
                Err(err) => {
                    let mut payload = Self::command_payload(&command);
                    payload.insert("error_type".into(), json!(err.error_type()));
                    payload.insert("message".into(), json!(err.to_string()));
                    self.emit(EVENT_CONTROL_FAILED, payload);
                    report.failed.push((command, err));
                    continue;
                }
            };
            let kind = match dispatched {
                Dispatch::Applied => EVENT_CONTROL_APPLIED,
                Dispatch::NotApplicable => EVENT_CONTROL_NOT_APPLICABLE,
            };
            self.emit(kind, Self::command_payload(&command));
            match dispatched {
                Dispatch::Applied => {
                    if let Some(on_applied) = &self.on_applied {
                        let fact = command_applied_event(&command);
                        guarded(|| on_applied(&command, &fact));
                    }
                    if command.kind == CONTROL_COMMAND_INTERRUPT && report.interrupt.is_none() {
                        report.interrupt = Some(command.clone());
                    }
                    report.applied.push(command);
                }
                Dispatch::NotApplicable => report.not_applicable.push(command),
            }
        }
        report
    }

    async fn observe(&mut self, control: &dyn AgentControl) -> bool {
        if let Some(observer) = &self.context_observer {
            let now = tokio::time::Instant::now();
            let due = self
                .last_context_poll
                .is_none_or(|last| now.duration_since(last) >= self.context_poll_interval);
            if due {
                self.last_context_poll = Some(now);
                if let Ok(reading) = control.context_usage().await {
                    guarded(|| observer(&reading));
                }
            }
        }
        if self
            .recovery_signal
            .as_ref()
            .is_some_and(RecoverySignal::is_requested)
        {
            let _ = control.interrupt().await;
            return true;
        }
        if let Some(nudge) = &mut self.nudge
            && let Some(remaining) = nudge.should_fire((self.clock)())
            && control
                .inject_message(CHECKPOINT_NUDGE_PROMPT.to_owned())
                .await
                .is_ok()
        {
            let payload = nudge.audit_payload(remaining);
            self.emit(EVENT_CHECKPOINT_NUDGE, payload);
        }
        false
    }

    pub async fn run(
        mut self,
        control: Arc<dyn AgentControl>,
        cancel: CancelHandle,
        mut stop: watch::Receiver<bool>,
    ) -> WatcherStop {
        loop {
            if *stop.borrow() {
                return WatcherStop::Finished;
            }
            let report = self.drain_pending(control.as_ref()).await;
            if let Some(command) = report.interrupt {
                cancel.cancel();
                return WatcherStop::OperatorInterrupt {
                    command_id: command.id,
                };
            }
            if self.observe(control.as_ref()).await {
                cancel.cancel();
                return WatcherStop::RecoveryRequested;
            }
            tokio::select! {
                _ = tokio::time::sleep(self.poll_interval) => {}
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return WatcherStop::Finished;
                    }
                }
            }
        }
    }
}

fn audit_error_type(err: &StoreError) -> &'static str {
    if err.is_schema_mismatch() {
        "store_schema_error"
    } else if err.as_conflict().is_some() {
        "store_conflict_error"
    } else {
        "store_error"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_memory::InMemoryStore;
    use flywheel_agents::BoxFuture;
    use flywheel_agents::PermissionPolicy;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct ScriptedControl {
        injected: Mutex<Vec<String>>,
        inject_attempts: Mutex<u32>,
        models: Mutex<Vec<Option<String>>>,
        interrupts: Mutex<u32>,
        usage_reads: Mutex<u32>,
        fail_set_model: bool,
        fail_interrupt: bool,
        fail_inject: bool,
        usage: Option<Value>,
    }

    impl ScriptedControl {
        fn injected(&self) -> Vec<String> {
            self.injected.lock().unwrap().clone()
        }

        fn models(&self) -> Vec<Option<String>> {
            self.models.lock().unwrap().clone()
        }

        fn interrupts(&self) -> u32 {
            *self.interrupts.lock().unwrap()
        }
    }

    impl AgentControl for ScriptedControl {
        fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async move {
                *self.interrupts.lock().unwrap() += 1;
                if self.fail_interrupt {
                    return Err(AgentError::ControlRequest("interrupt rejected".into()));
                }
                Ok(())
            })
        }

        fn set_model(&self, model: Option<String>) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async move {
                if self.fail_set_model {
                    return Err(AgentError::ControlRequest("set_model rejected".into()));
                }
                self.models.lock().unwrap().push(model);
                Ok(())
            })
        }

        fn set_permission_policy(
            &self,
            _policy: PermissionPolicy,
        ) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async { Ok(()) })
        }

        fn inject_message(&self, text: String) -> BoxFuture<'_, Result<(), AgentError>> {
            Box::pin(async move {
                *self.inject_attempts.lock().unwrap() += 1;
                if self.fail_inject {
                    return Err(AgentError::ControlRequest("inject rejected".into()));
                }
                self.injected.lock().unwrap().push(text);
                Ok(())
            })
        }

        fn context_usage(&self) -> BoxFuture<'_, Result<Value, AgentError>> {
            Box::pin(async move {
                *self.usage_reads.lock().unwrap() += 1;
                self.usage
                    .clone()
                    .ok_or_else(|| AgentError::ControlRequest("no usage".into()))
            })
        }
    }

    struct FailingClaimStore;

    impl ControlCommandStore for FailingClaimStore {
        fn enqueue_command(
            &self,
            _run_id: &str,
            _kind: &str,
            _payload: JsonObject,
            _now: DateTime<Utc>,
        ) -> Result<ControlCommandRecord, StoreError> {
            Err(StoreError::backend(std::io::Error::other("db locked")))
        }

        fn claim_commands(
            &self,
            _run_id: &str,
            _now: DateTime<Utc>,
        ) -> Result<Vec<ControlCommandRecord>, StoreError> {
            Err(StoreError::backend(std::io::Error::other("db locked")))
        }

        fn delete_command(&self, _command_id: i64) -> Result<(), StoreError> {
            Ok(())
        }

        fn pending_commands(&self, _run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError> {
            Err(StoreError::backend(std::io::Error::other("db locked")))
        }
    }

    type AuditLog = Arc<Mutex<Vec<(String, JsonObject)>>>;

    fn audit() -> (AuditLog, AuditEmit) {
        let log: AuditLog = Arc::new(Mutex::new(Vec::new()));
        let sink = log.clone();
        let emit: AuditEmit = Arc::new(move |kind: &str, payload: &JsonObject| {
            sink.lock()
                .unwrap()
                .push((kind.to_owned(), payload.clone()));
        });
        (log, emit)
    }

    fn kinds(log: &AuditLog) -> Vec<String> {
        log.lock().unwrap().iter().map(|(k, _)| k.clone()).collect()
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn ticking(inner: Clock) -> (Arc<AtomicUsize>, Clock) {
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let clock: Clock = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            inner()
        });
        (ticks, clock)
    }

    async fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn wait_for_more_polls(ticks: &AtomicUsize, polls: usize) {
        let target = ticks.load(Ordering::SeqCst) + polls;
        wait_for("further watcher polls", || {
            ticks.load(Ordering::SeqCst) >= target
        })
        .await;
    }

    fn watcher(store: &Arc<InMemoryStore>, emit: AuditEmit) -> ControlCommandWatcher {
        let store: Arc<dyn ControlCommandStore + Send + Sync> = store.clone();
        ControlCommandWatcher::new()
            .with_commands(store, "run-1")
            .with_audit_emit(emit)
            .with_poll_interval(Duration::from_millis(5))
    }

    #[test]
    fn payload_coercions_match_the_wire_contract() {
        let say = json!({"text": "focus"}).as_object().unwrap().clone();
        assert_eq!(payload_text(&say).unwrap(), "focus");
        let empty = json!({"text": ""}).as_object().unwrap().clone();
        assert_eq!(payload_text(&empty), Err(ControlCommandError::SayText));
        assert_eq!(
            payload_text(&JsonObject::new()),
            Err(ControlCommandError::SayText)
        );

        assert_eq!(payload_model(&JsonObject::new()).unwrap(), None);
        let null = json!({"model": null}).as_object().unwrap().clone();
        assert_eq!(payload_model(&null).unwrap(), None);
        let named = json!({"model": "opus"}).as_object().unwrap().clone();
        assert_eq!(payload_model(&named).unwrap(), Some("opus"));
        let bad = json!({"model": 7}).as_object().unwrap().clone();
        assert_eq!(payload_model(&bad), Err(ControlCommandError::SetModelModel));

        assert_eq!(payload_feedback(&JsonObject::new()).unwrap(), None);
        let fb = json!({"feedback": "needs tests"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(payload_feedback(&fb).unwrap(), Some("needs tests"));
        let bad_fb = json!({"feedback": ["x"]}).as_object().unwrap().clone();
        assert_eq!(
            payload_feedback(&bad_fb),
            Err(ControlCommandError::RejectFeedback)
        );
        assert_eq!(
            ControlCommandError::UnknownKind("zap".into()).error_type(),
            "unknown_command_kind"
        );
        assert_eq!(ControlCommandError::SayText.error_type(), "invalid_payload");
    }

    #[test]
    fn verb_constants_match_wire_values() {
        assert_eq!(CONTROL_COMMAND_INTERRUPT, "interrupt");
        assert_eq!(CONTROL_COMMAND_SET_MODEL, "set_model");
        assert_eq!(CONTROL_COMMAND_SAY, "say");
        assert_eq!(CONTROL_COMMAND_APPROVE, "approve");
        assert_eq!(CONTROL_COMMAND_REJECT, "reject");
    }

    fn seed_parked(store: &InMemoryStore, run_id: &str) {
        use crate::lifecycle::{Attempt, Outcome};
        use crate::store::AttemptStore;
        let mut lc = Lifecycle::new("t").with_run_id(run_id);
        for status in [
            Status::Ready,
            Status::Running,
            Status::Validating,
            Status::AwaitingApproval,
        ] {
            lc.transition_to(status, "", Some(now())).unwrap();
        }
        lc.awaiting_manual_ordinal = Some(2);
        store.create_lifecycle(&lc).unwrap();
        let mut attempt = Attempt::new(1, now(), run_id);
        attempt.outcome = Some(Outcome::Succeeded);
        store.save_attempt(run_id, &attempt, None).unwrap();
    }

    #[test]
    fn gate_decisions_refuse_a_run_with_no_parked_gate() {
        let store = InMemoryStore::new();
        assert!(matches!(
            enqueue_approve(&store, "run-x", now()),
            Err(GateDecisionError::UnknownRun(_))
        ));
        let mut lc = Lifecycle::new("t").with_run_id("run-v");
        for status in [Status::Ready, Status::Running, Status::Validating] {
            lc.transition_to(status, "", Some(now())).unwrap();
        }
        store.create_lifecycle(&lc).unwrap();
        match enqueue_reject(&store, "run-v", Some("no"), now()) {
            Err(GateDecisionError::NotParked { status, .. }) => assert_eq!(status, "validating"),
            other => panic!("expected NotParked, got {other:?}"),
        }
        assert!(store.claim_commands("run-v", now()).unwrap().is_empty());
        assert!(store.claim_commands("run-x", now()).unwrap().is_empty());
    }

    #[test]
    fn enqueue_helpers_persist_the_documented_payloads() {
        let store = InMemoryStore::new();
        seed_parked(&store, "run-1");
        let bound = json!({"awaiting_ordinal": 2, "attempt_number": 1});
        let say = enqueue_say(&store, "run-1", "focus", now()).unwrap();
        assert_eq!(say.kind, "say");
        assert_eq!(say.payload.get("text"), Some(&json!("focus")));
        let interrupt = enqueue_interrupt(&store, "run-1", now()).unwrap();
        assert!(interrupt.payload.is_empty());
        let model = enqueue_set_model(&store, "run-1", Some("opus"), now()).unwrap();
        assert_eq!(model.payload.get("model"), Some(&json!("opus")));
        let reset = enqueue_set_model(&store, "run-1", None, now()).unwrap();
        assert_eq!(reset.payload.get("model"), Some(&Value::Null));
        let approve = enqueue_approve(&store, "run-1", now()).unwrap();
        assert_eq!(Value::Object(approve.payload), bound);
        let reject = enqueue_reject(&store, "run-1", Some("nope"), now()).unwrap();
        assert_eq!(
            Value::Object(reject.payload),
            json!({"feedback": "nope", "awaiting_ordinal": 2, "attempt_number": 1})
        );
        let bare_reject = enqueue_reject(&store, "run-1", None, now()).unwrap();
        assert_eq!(Value::Object(bare_reject.payload), bound);
        assert_eq!(store.claim_commands("run-1", now()).unwrap().len(), 7);
    }

    #[test]
    fn command_applied_event_snapshots_the_row() {
        let mut record = ControlCommandRecord::pending(
            "run-1",
            "say",
            json!({"text": "x"}).as_object().unwrap().clone(),
            now(),
        );
        record.id = Some(9);
        let fact = command_applied_event(&record);
        assert_eq!(fact.command_kind, "say");
        assert_eq!(fact.command_payload.get("text"), Some(&json!("x")));
        assert_eq!(fact.command_id, Some(9));
    }

    #[tokio::test]
    async fn no_pending_commands_is_silent() {
        let store = Arc::new(InMemoryStore::new());
        let (log, emit) = audit();
        let control = ScriptedControl::default();
        let report = watcher(&store, emit).drain_pending(&control).await;
        assert!(report.applied.is_empty());
        assert!(report.interrupt.is_none());
        assert!(!report.claim_failed);
        assert!(kinds(&log).is_empty());
    }

    #[tokio::test]
    async fn say_injects_and_emits_applied_with_ledger_fact() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_say(
            store.as_ref(),
            "run-1",
            "please address rubric finding",
            now(),
        )
        .unwrap();
        let (log, emit) = audit();
        let facts: Arc<Mutex<Vec<CommandApplied>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = facts.clone();
        let control = ScriptedControl::default();
        let report = watcher(&store, emit)
            .with_on_applied(Arc::new(move |_record, fact| {
                sink.lock().unwrap().push(fact.clone());
            }))
            .drain_pending(&control)
            .await;
        assert_eq!(control.injected(), vec!["please address rubric finding"]);
        assert_eq!(report.applied.len(), 1);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, EVENT_CONTROL_APPLIED);
        assert_eq!(log[0].1["kind"], "say");
        assert_eq!(log[0].1["payload"]["text"], "please address rubric finding");
        assert_eq!(log[0].1["command_id"], 1);
        let facts = facts.lock().unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].command_kind, "say");
        assert_eq!(facts[0].command_id, Some(1));
    }

    #[tokio::test]
    async fn set_model_applies_and_emits_event() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_set_model(store.as_ref(), "run-1", Some("claude-opus"), now()).unwrap();
        enqueue_set_model(store.as_ref(), "run-1", None, now()).unwrap();
        let (log, emit) = audit();
        let control = ScriptedControl::default();
        watcher(&store, emit).drain_pending(&control).await;
        assert_eq!(control.models(), vec![Some("claude-opus".to_owned()), None]);
        assert_eq!(
            kinds(&log),
            vec![EVENT_CONTROL_APPLIED, EVENT_CONTROL_APPLIED]
        );
    }

    #[tokio::test]
    async fn interrupt_is_reported_after_the_ledger_fact() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_interrupt(store.as_ref(), "run-1", now()).unwrap();
        let (log, emit) = audit();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let control = ScriptedControl::default();
        let report = watcher(&store, emit)
            .with_on_applied(Arc::new(move |record, _fact| {
                sink.lock().unwrap().push(record.kind.clone());
            }))
            .drain_pending(&control)
            .await;
        assert_eq!(control.interrupts(), 1);
        assert_eq!(report.interrupt.unwrap().kind, "interrupt");
        assert_eq!(kinds(&log), vec![EVENT_CONTROL_APPLIED]);
        assert_eq!(seen.lock().unwrap().as_slice(), ["interrupt"]);
    }

    #[tokio::test]
    async fn command_is_not_double_applied_across_ticks() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_say(store.as_ref(), "run-1", "once", now()).unwrap();
        let (_, emit) = audit();
        let control = ScriptedControl::default();
        let w = watcher(&store, emit);
        w.drain_pending(&control).await;
        w.drain_pending(&control).await;
        w.drain_pending(&control).await;
        assert_eq!(control.injected(), vec!["once"]);
    }

    #[tokio::test]
    async fn failed_dispatch_records_failed_event_and_continues() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_set_model(store.as_ref(), "run-1", Some("x"), now()).unwrap();
        enqueue_say(store.as_ref(), "run-1", "after failure", now()).unwrap();
        let (log, emit) = audit();
        let facts = Arc::new(Mutex::new(0u32));
        let sink = facts.clone();
        let control = ScriptedControl {
            fail_set_model: true,
            ..ScriptedControl::default()
        };
        let report = watcher(&store, emit)
            .with_on_applied(Arc::new(move |_r, _f| {
                *sink.lock().unwrap() += 1;
            }))
            .drain_pending(&control)
            .await;
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.applied.len(), 1);
        assert_eq!(control.injected(), vec!["after failure"]);
        let log = log.lock().unwrap();
        assert_eq!(log[0].0, EVENT_CONTROL_FAILED);
        assert_eq!(log[0].1["kind"], "set_model");
        assert_eq!(log[0].1["error_type"], "control_request_failed");
        assert_eq!(log[0].1["message"], "set_model rejected");
        assert_eq!(log[1].0, EVENT_CONTROL_APPLIED);
        assert_eq!(*facts.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn bad_say_payload_and_unknown_kind_record_failed_events() {
        let store = Arc::new(InMemoryStore::new());
        store
            .enqueue_command(
                "run-1",
                CONTROL_COMMAND_SAY,
                json!({"text": 42}).as_object().unwrap().clone(),
                now(),
            )
            .unwrap();
        store
            .enqueue_command("run-1", "teleport", JsonObject::new(), now())
            .unwrap();
        let (log, emit) = audit();
        let control = ScriptedControl::default();
        let report = watcher(&store, emit).drain_pending(&control).await;
        assert!(control.injected().is_empty());
        assert_eq!(report.failed.len(), 2);
        let log = log.lock().unwrap();
        assert_eq!(log[0].0, EVENT_CONTROL_FAILED);
        assert_eq!(log[0].1["error_type"], "invalid_payload");
        assert_eq!(log[1].0, EVENT_CONTROL_FAILED);
        assert_eq!(log[1].1["error_type"], "unknown_command_kind");
        assert_eq!(log[1].1["kind"], "teleport");
    }

    #[tokio::test]
    async fn command_for_other_run_is_left_alone() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_say(store.as_ref(), "run-2", "not mine", now()).unwrap();
        let (log, emit) = audit();
        let control = ScriptedControl::default();
        watcher(&store, emit).drain_pending(&control).await;
        assert!(control.injected().is_empty());
        assert!(kinds(&log).is_empty());
        assert_eq!(store.claim_commands("run-2", now()).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn claim_failure_records_event_and_keeps_going() {
        let (log, emit) = audit();
        let store: Arc<dyn ControlCommandStore + Send + Sync> = Arc::new(FailingClaimStore);
        let control = ScriptedControl::default();
        let w = ControlCommandWatcher::new()
            .with_commands(store, "run-1")
            .with_audit_emit(emit);
        let report = w.drain_pending(&control).await;
        assert!(report.claim_failed);
        let log = log.lock().unwrap();
        assert_eq!(log[0].0, EVENT_CONTROL_CLAIM_FAILED);
        assert_eq!(log[0].1["error_type"], "store_error");
        assert!(log[0].1["message"].as_str().unwrap().contains("db locked"));
    }

    #[tokio::test]
    async fn commands_dispatch_in_enqueue_order() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_say(store.as_ref(), "run-1", "first", now()).unwrap();
        enqueue_set_model(store.as_ref(), "run-1", Some("m"), now()).unwrap();
        enqueue_say(store.as_ref(), "run-1", "second", now()).unwrap();
        let (log, emit) = audit();
        let control = ScriptedControl::default();
        watcher(&store, emit).drain_pending(&control).await;
        assert_eq!(control.injected(), vec!["first", "second"]);
        let ids: Vec<i64> = log
            .lock()
            .unwrap()
            .iter()
            .map(|(_, p)| p["command_id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn approve_and_reject_are_not_dispatched() {
        let store = Arc::new(InMemoryStore::new());
        seed_parked(&store, "run-1");
        enqueue_approve(store.as_ref(), "run-1", now()).unwrap();
        enqueue_reject(store.as_ref(), "run-1", None, now()).unwrap();
        enqueue_reject(store.as_ref(), "run-1", Some("missing tests"), now()).unwrap();
        store
            .enqueue_command(
                "run-1",
                CONTROL_COMMAND_REJECT,
                json!({"feedback": 1}).as_object().unwrap().clone(),
                now(),
            )
            .unwrap();
        let (log, emit) = audit();
        let facts = Arc::new(Mutex::new(0u32));
        let sink = facts.clone();
        let control = ScriptedControl::default();
        let report = watcher(&store, emit)
            .with_on_applied(Arc::new(move |_r, _f| {
                *sink.lock().unwrap() += 1;
            }))
            .drain_pending(&control)
            .await;
        assert!(control.injected().is_empty());
        assert_eq!(control.interrupts(), 0);
        assert_eq!(report.not_applicable.len(), 3);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(
            kinds(&log),
            vec![
                EVENT_CONTROL_NOT_APPLICABLE,
                EVENT_CONTROL_NOT_APPLICABLE,
                EVENT_CONTROL_NOT_APPLICABLE,
                EVENT_CONTROL_FAILED
            ]
        );
        assert_eq!(*facts.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn panicking_callbacks_never_break_the_drain() {
        let store = Arc::new(InMemoryStore::new());
        enqueue_say(store.as_ref(), "run-1", "a", now()).unwrap();
        enqueue_say(store.as_ref(), "run-1", "b", now()).unwrap();
        let control = ScriptedControl::default();
        let report = watcher(
            &store,
            Arc::new(|_k: &str, _p: &JsonObject| panic!("audit sink exploded")),
        )
        .with_on_applied(Arc::new(|_r, _f| panic!("ledger exploded")))
        .drain_pending(&control)
        .await;
        assert_eq!(report.applied.len(), 2);
        assert_eq!(control.injected(), vec!["a", "b"]);
    }

    #[tokio::test]
    async fn run_loop_finishes_when_stopped() {
        let store = Arc::new(InMemoryStore::new());
        let (log, emit) = audit();
        let control: Arc<dyn AgentControl> = Arc::new(ScriptedControl::default());
        let cancel = CancelHandle::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (ticks, clock) = ticking(utc_now_clock());
        let task = tokio::spawn(watcher(&store, emit).with_clock(clock).run(
            control,
            cancel.clone(),
            stop_rx,
        ));
        wait_for_more_polls(&ticks, 2).await;
        stop_tx.send(true).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcome, WatcherStop::Finished);
        assert!(!cancel.is_cancelled());
        assert!(kinds(&log).is_empty());
    }

    #[tokio::test]
    async fn run_loop_cancels_on_operator_interrupt() {
        let store = Arc::new(InMemoryStore::new());
        let (log, emit) = audit();
        let scripted = Arc::new(ScriptedControl::default());
        let control: Arc<dyn AgentControl> = scripted.clone();
        let cancel = CancelHandle::new();
        let (_stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(watcher(&store, emit).run(control, cancel.clone(), stop_rx));
        tokio::time::sleep(Duration::from_millis(10)).await;
        enqueue_interrupt(store.as_ref(), "run-1", now()).unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            outcome,
            WatcherStop::OperatorInterrupt {
                command_id: Some(1)
            }
        );
        assert!(cancel.is_cancelled());
        assert_eq!(scripted.interrupts(), 1);
        assert_eq!(kinds(&log), vec![EVENT_CONTROL_APPLIED]);
    }

    #[tokio::test]
    async fn run_loop_observes_context_usage_each_poll() {
        let store = Arc::new(InMemoryStore::new());
        let (_, emit) = audit();
        let control: Arc<dyn AgentControl> = Arc::new(ScriptedControl {
            usage: Some(json!({"used_percentage": 42})),
            ..ScriptedControl::default()
        });
        let readings: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = readings.clone();
        let cancel = CancelHandle::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(
            watcher(&store, emit)
                .with_context_observer(Arc::new(move |reading| {
                    sink.lock().unwrap().push(reading.clone());
                }))
                .with_context_poll_interval(Duration::ZERO)
                .run(control, cancel, stop_rx),
        );
        wait_for("two context readings", || {
            readings.lock().unwrap().len() >= 2
        })
        .await;
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        let readings = readings.lock().unwrap();
        assert!(readings.len() >= 2, "{}", readings.len());
        assert_eq!(readings[0]["used_percentage"], 42);
    }

    #[tokio::test]
    async fn context_usage_is_sampled_at_its_own_slower_cadence() {
        let store = Arc::new(InMemoryStore::new());
        let (_, emit) = audit();
        let control: Arc<dyn AgentControl> = Arc::new(ScriptedControl {
            usage: Some(json!({"used_percentage": 42})),
            ..ScriptedControl::default()
        });
        let readings: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = readings.clone();
        let cancel = CancelHandle::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let (ticks, clock) = ticking(utc_now_clock());
        let task = tokio::spawn(
            watcher(&store, emit)
                .with_clock(clock)
                .with_context_observer(Arc::new(move |reading| {
                    sink.lock().unwrap().push(reading.clone());
                }))
                .run(control, cancel, stop_rx),
        );
        wait_for("the first context reading", || {
            !readings.lock().unwrap().is_empty()
        })
        .await;
        wait_for_more_polls(&ticks, 5).await;
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(readings.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn context_usage_errors_and_panicking_observers_are_swallowed() {
        for usage in [None, Some(json!({"used_percentage": 42}))] {
            let store = Arc::new(InMemoryStore::new());
            let (_, emit) = audit();
            let succeeds = usage.is_some();
            let scripted = Arc::new(ScriptedControl {
                usage,
                ..ScriptedControl::default()
            });
            let control: Arc<dyn AgentControl> = scripted.clone();
            let observed = Arc::new(AtomicUsize::new(0));
            let counter = observed.clone();
            let cancel = CancelHandle::new();
            let (stop_tx, stop_rx) = watch::channel(false);
            let task = tokio::spawn(
                watcher(&store, emit)
                    .with_context_poll_interval(Duration::ZERO)
                    .with_context_observer(Arc::new(move |_reading| {
                        counter.fetch_add(1, Ordering::SeqCst);
                        panic!("observer exploded")
                    }))
                    .run(control, cancel, stop_rx),
            );
            wait_for("repeated context reads", || {
                *scripted.usage_reads.lock().unwrap() >= 3
            })
            .await;
            stop_tx.send(true).unwrap();
            assert_eq!(task.await.unwrap(), WatcherStop::Finished);
            let calls = observed.load(Ordering::SeqCst);
            if succeeds {
                assert!(calls >= 2, "{calls}");
            } else {
                assert_eq!(calls, 0);
            }
        }
    }

    #[tokio::test]
    async fn recovery_signal_interrupts_and_cancels() {
        for fail_interrupt in [false, true] {
            let store = Arc::new(InMemoryStore::new());
            let (_, emit) = audit();
            let scripted = Arc::new(ScriptedControl {
                fail_interrupt,
                ..ScriptedControl::default()
            });
            let control: Arc<dyn AgentControl> = scripted.clone();
            let signal = RecoverySignal::new();
            let cancel = CancelHandle::new();
            let (_stop_tx, stop_rx) = watch::channel(false);
            let task = tokio::spawn(
                watcher(&store, emit)
                    .with_recovery_signal(signal.clone())
                    .run(control, cancel.clone(), stop_rx),
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
            signal.request();
            let outcome = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(outcome, WatcherStop::RecoveryRequested);
            assert!(cancel.is_cancelled());
            assert_eq!(scripted.interrupts(), 1);
        }
    }

    fn fixed_clock(seconds: Arc<Mutex<i64>>) -> Clock {
        Arc::new(move || {
            DateTime::<Utc>::from_timestamp(1_700_000_000 + *seconds.lock().unwrap(), 0).unwrap()
        })
    }

    fn probe_returning(token: Value) -> ProgressProbe {
        Arc::new(move || Some(token.clone()))
    }

    #[test]
    fn nudge_is_dormant_without_probe_threshold_or_ceiling() {
        let probe = probe_returning(json!("base"));
        let at = Utc::now();
        assert!(CheckpointNudge::arm(None, Some(60.0), Some(600.0), at).is_none());
        assert!(CheckpointNudge::arm(Some(probe.clone()), None, Some(600.0), at).is_none());
        assert!(CheckpointNudge::arm(Some(probe.clone()), Some(0.0), Some(600.0), at).is_none());
        assert!(CheckpointNudge::arm(Some(probe.clone()), Some(60.0), None, at).is_none());
        let failing: ProgressProbe = Arc::new(|| None);
        assert!(CheckpointNudge::arm(Some(failing), Some(60.0), Some(600.0), at).is_none());
        let panicking: ProgressProbe = Arc::new(|| panic!("probe exploded"));
        assert!(CheckpointNudge::arm(Some(panicking), Some(60.0), Some(600.0), at).is_none());
        assert!(CheckpointNudge::arm(Some(probe), Some(60.0), Some(600.0), at).is_some());
    }

    #[test]
    fn nudge_fires_once_when_threshold_crossed_without_progress() {
        let seconds = Arc::new(Mutex::new(0));
        let clock = fixed_clock(seconds.clone());
        let mut nudge = CheckpointNudge::arm(
            Some(probe_returning(json!("base"))),
            Some(60.0),
            Some(600.0),
            clock(),
        )
        .unwrap();
        assert_eq!(nudge.should_fire(clock()), None);
        *seconds.lock().unwrap() = 500;
        assert_eq!(nudge.should_fire(clock()), None);
        *seconds.lock().unwrap() = 545;
        let remaining = nudge.should_fire(clock()).unwrap();
        assert!((remaining - 55.0).abs() < 1e-9);
        assert!(nudge.fired());
        *seconds.lock().unwrap() = 590;
        assert_eq!(nudge.should_fire(clock()), None);
    }

    #[test]
    fn nudge_skipped_when_progress_reported_or_probe_fails_at_check() {
        let seconds = Arc::new(Mutex::new(0));
        let clock = fixed_clock(seconds.clone());
        let calls = Arc::new(Mutex::new(0u32));
        let counter = calls.clone();
        let probe: ProgressProbe = Arc::new(move || {
            let mut n = counter.lock().unwrap();
            *n += 1;
            match *n {
                1 => Some(json!(1)),
                2 => Some(json!(2)),
                3 => None,
                _ => Some(json!(1)),
            }
        });
        let mut nudge =
            CheckpointNudge::arm(Some(probe), Some(60.0), Some(600.0), clock()).unwrap();
        *seconds.lock().unwrap() = 590;
        assert_eq!(nudge.should_fire(clock()), None);
        assert!(!nudge.fired());
        assert_eq!(nudge.should_fire(clock()), None);
        assert!(!nudge.fired());
        assert!(nudge.should_fire(clock()).is_some());
    }

    #[tokio::test]
    async fn watcher_injects_nudge_prompt_and_emits_event() {
        let store = Arc::new(InMemoryStore::new());
        let (log, emit) = audit();
        let scripted = Arc::new(ScriptedControl::default());
        let control: Arc<dyn AgentControl> = scripted.clone();
        let seconds = Arc::new(Mutex::new(0));
        let clock = fixed_clock(seconds.clone());
        let nudge = CheckpointNudge::arm(
            Some(probe_returning(json!("same"))),
            Some(60.0),
            Some(100.0),
            clock(),
        );
        let (ticks, clock) = ticking(clock);
        let cancel = CancelHandle::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(
            watcher(&store, emit)
                .with_clock(clock)
                .with_checkpoint_nudge(nudge)
                .run(control, cancel, stop_rx),
        );
        wait_for_more_polls(&ticks, 4).await;
        assert!(scripted.injected().is_empty());
        *seconds.lock().unwrap() = 50;
        wait_for("the nudge injection", || !scripted.injected().is_empty()).await;
        wait_for_more_polls(&ticks, 4).await;
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(scripted.injected(), vec![CHECKPOINT_NUDGE_PROMPT]);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].0, EVENT_CHECKPOINT_NUDGE);
        assert_eq!(log[0].1["ceiling_seconds"], 100.0);
        assert_eq!(log[0].1["threshold_seconds"], 60.0);
        assert_eq!(log[0].1["remaining_seconds"], 50.0);
    }

    #[tokio::test]
    async fn failed_nudge_injection_emits_nothing_and_never_refires() {
        let store = Arc::new(InMemoryStore::new());
        let (log, emit) = audit();
        let scripted = Arc::new(ScriptedControl {
            fail_inject: true,
            ..ScriptedControl::default()
        });
        let control: Arc<dyn AgentControl> = scripted.clone();
        let clock: Clock = Arc::new(|| DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap());
        let nudge = CheckpointNudge::arm(
            Some(probe_returning(json!(0))),
            Some(60.0),
            Some(10.0),
            clock(),
        );
        let (ticks, clock) = ticking(clock);
        let cancel = CancelHandle::new();
        let (stop_tx, stop_rx) = watch::channel(false);
        let task = tokio::spawn(
            watcher(&store, emit)
                .with_clock(clock)
                .with_checkpoint_nudge(nudge)
                .run(control, cancel, stop_rx),
        );
        wait_for("the nudge injection attempt", || {
            *scripted.inject_attempts.lock().unwrap() >= 1
        })
        .await;
        wait_for_more_polls(&ticks, 5).await;
        stop_tx.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(*scripted.inject_attempts.lock().unwrap(), 1);
        assert!(kinds(&log).is_empty());
    }

    #[test]
    fn control_plane_builder_threads_knobs_into_watcher() {
        let store: Arc<dyn ControlCommandStore + Send + Sync> = Arc::new(InMemoryStore::new());
        let (_, emit) = audit();
        let plane = ControlPlane::new(store, "run-9")
            .with_poll_interval(Duration::from_millis(7))
            .with_audit_emit(emit);
        let w = ControlCommandWatcher::new().with_control_plane(&plane);
        assert_eq!(w.run_id(), "run-9");
        assert_eq!(w.poll_interval, Duration::from_millis(7));
        assert!(w.audit_emit.is_some());
        assert!(w.store.is_some());
        assert!(format!("{plane:?}").contains("run-9"));
    }

    #[test]
    fn recovery_signal_is_shared_and_idempotent() {
        let signal = RecoverySignal::new();
        let twin = signal.clone();
        assert!(!signal.is_requested());
        twin.request();
        twin.request();
        assert!(signal.is_requested());
    }
}
