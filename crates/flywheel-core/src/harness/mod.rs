mod attempt;
mod iterate;
mod ops;
mod requires;
mod spend;
mod state;
mod telemetry;
#[cfg(test)]
mod tests;
mod validate;

pub use crate::agents_invoke::{
    InvocationObservers, InvocationRequest, InvokeFn, InvokeFuture, MessageObserver,
};
pub use iterate::{build_observation, build_usage_breakdown, occupancy_from_usage};
pub use ops::{
    FinalizeStrandedOptions, RecheckOptions, RecheckOutcome, ResolveApprovalOptions,
    ResolveApprovalOutcome, abandon_seeded_lifecycle, evaluate_blocked_predicate,
    finalize_stranded_lifecycle, recheck_blocked_lifecycle, resolve_manual_approval,
    seed_lifecycle,
};
pub use requires::{
    parse_blocked_requires_json, requires_json, serialize_requires,
    validate_blocked_requires_against_task,
};
pub use state::ShutdownSignal;
pub use telemetry::{
    DOMAIN_MIRROR_KIND_PREFIX, MirroringStore, RunTelemetry, SharedSink, TELEMETRY_FAILED_KIND,
    store_error_type,
};

use crate::deadline_config::DeadlineConfig;
use crate::events::{DomainEventPayload, LifecycleInitialized};
use crate::faults::{BackoffPolicy, ResetSource};
use crate::grader_command::CommandGraderError;
use crate::grader_rubric::JudgeInvoke;
use crate::grader_transcript::{MonotonicClock, monotonic_seconds};
use crate::invoker_client::{Clock, ProgressProbe};
use crate::lifecycle::{Attempt, Lifecycle, Status};
use crate::loop_guard::LoopGuardConfig;
use crate::prompt::RecoveryHandoff;
use crate::recovery_summarizer::SummarizerInvoke;
use crate::store::{
    AttemptStore, HarnessStore, LifecycleStore, StoreConflictError, StoreError, TaskStore,
};
use crate::task::Task;
use chrono::{DateTime, Utc};
use serde_json::json;
use state::{Run, object};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

pub const DEFERRED_LOOP_SUBSYSTEMS: [&str; 5] = [
    "thrash net-diff detection (sub-problem b)",
    "thrash input-novelty score (sub-problem c)",
    "hang threshold default value (mechanism shipped, value ungrounded)",
    "fine-grained crash classification",
    "blocked_implicit same-question-re-asked detection",
];

pub const BUDGET_CEILING_ERROR_PREFIX: &str = "budget ceiling breached:";

pub const DEFAULT_AGENT_ID: &str = "claude-code";

pub const DEFAULT_SUMMARIZER_MAX_TURNS: u32 = 8;

pub type SleepFn = Arc<dyn Fn(f64) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub type LandabilityGate = Arc<dyn Fn() -> Option<String> + Send + Sync>;

#[derive(Clone)]
pub struct HarnessConfig {
    pub max_retries: u32,
    pub max_cost_usd: f64,
    pub max_tokens: u64,
    pub wall_clock_seconds: u64,
    pub max_iterations_per_attempt: u32,
    pub max_transient_retries: u32,
    pub transient_backoff: BackoffPolicy,
    pub transient_sleep: Option<SleepFn>,
    pub artifacts_root: Option<PathBuf>,
    pub agent_context: BTreeMap<String, String>,
    pub worktree: Option<PathBuf>,
    pub grader_env: Option<BTreeMap<String, String>>,
    pub rubric_judge_model: Option<String>,
    pub rubric_judge_max_turns: u32,
    pub rubric_judge_retries: u32,
    pub rubric_judge_invoke: Option<Arc<dyn JudgeInvoke>>,
    pub loop_guard: LoopGuardConfig,
    pub deadlines: DeadlineConfig,
    pub context_window_tokens: Option<u64>,
    pub context_recovery_trigger_ratio: f64,
    pub max_context_recoveries: u32,
    pub recovery_summarizer_invoke: Option<Arc<dyn SummarizerInvoke>>,
    pub landability_gate: Option<LandabilityGate>,
    pub checkpoint_nudge_seconds: f64,
    pub checkpoint_progress_probe: Option<ProgressProbe>,
    pub agent_id: String,
    pub continue_conversation: bool,
    pub park_on_limit: bool,
    pub recovery_summarizer_max_turns: u32,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            max_retries: 0,
            max_cost_usd: 0.0,
            max_tokens: 0,
            wall_clock_seconds: 0,
            max_iterations_per_attempt: 1,
            max_transient_retries: 6,
            transient_backoff: BackoffPolicy::default(),
            transient_sleep: None,
            artifacts_root: None,
            agent_context: BTreeMap::new(),
            worktree: None,
            grader_env: None,
            rubric_judge_model: None,
            rubric_judge_max_turns: 32,
            rubric_judge_retries: 2,
            rubric_judge_invoke: None,
            loop_guard: LoopGuardConfig::default(),
            deadlines: DeadlineConfig::default(),
            context_window_tokens: None,
            context_recovery_trigger_ratio: 0.9,
            max_context_recoveries: 1,
            recovery_summarizer_invoke: None,
            landability_gate: None,
            checkpoint_nudge_seconds: 300.0,
            checkpoint_progress_probe: None,
            agent_id: DEFAULT_AGENT_ID.to_owned(),
            continue_conversation: false,
            park_on_limit: false,
            recovery_summarizer_max_turns: DEFAULT_SUMMARIZER_MAX_TURNS,
        }
    }
}

impl fmt::Debug for HarnessConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HarnessConfig")
            .field("max_retries", &self.max_retries)
            .field("max_cost_usd", &self.max_cost_usd)
            .field("max_tokens", &self.max_tokens)
            .field("wall_clock_seconds", &self.wall_clock_seconds)
            .field(
                "max_iterations_per_attempt",
                &self.max_iterations_per_attempt,
            )
            .field("max_transient_retries", &self.max_transient_retries)
            .field("transient_backoff", &self.transient_backoff)
            .field("artifacts_root", &self.artifacts_root)
            .field("agent_context", &self.agent_context)
            .field("worktree", &self.worktree)
            .field("rubric_judge_model", &self.rubric_judge_model)
            .field("rubric_judge_max_turns", &self.rubric_judge_max_turns)
            .field("rubric_judge_retries", &self.rubric_judge_retries)
            .field("rubric_judge_invoke", &self.rubric_judge_invoke.is_some())
            .field("loop_guard", &self.loop_guard)
            .field("deadlines", &self.deadlines)
            .field("context_window_tokens", &self.context_window_tokens)
            .field(
                "context_recovery_trigger_ratio",
                &self.context_recovery_trigger_ratio,
            )
            .field("max_context_recoveries", &self.max_context_recoveries)
            .field(
                "recovery_summarizer_invoke",
                &self.recovery_summarizer_invoke.is_some(),
            )
            .field("landability_gate", &self.landability_gate.is_some())
            .field("checkpoint_nudge_seconds", &self.checkpoint_nudge_seconds)
            .field(
                "checkpoint_progress_probe",
                &self.checkpoint_progress_probe.is_some(),
            )
            .field("agent_id", &self.agent_id)
            .field("continue_conversation", &self.continue_conversation)
            .field("park_on_limit", &self.park_on_limit)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HarnessConfigError(pub String);

impl HarnessConfig {
    pub fn validate(&self) -> Result<(), HarnessConfigError> {
        let ratio = self.context_recovery_trigger_ratio;
        if !ratio.is_finite() || ratio <= 0.0 || ratio > 1.0 {
            return Err(HarnessConfigError(format!(
                "context_recovery_trigger_ratio must be in (0, 1], got {ratio}"
            )));
        }
        if let Some(capacity) = self.context_window_tokens
            && capacity == 0
        {
            return Err(HarnessConfigError(
                "context_window_tokens must be a positive int or None, got 0".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct HarnessOutcome {
    pub lifecycle: Lifecycle,
    pub attempts: Vec<Attempt>,
    pub session_limit_reset: Option<DateTime<Utc>>,
    pub session_limit_source: Option<ResetSource>,
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("harness config: {0}")]
    Config(#[from] HarnessConfigError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    CommandGrader(#[from] CommandGraderError),
    #[error("harness io: {0}")]
    Io(#[from] std::io::Error),
    #[error("harness encountered unexpected lifecycle status: {0}")]
    UnexpectedStatus(Status),
    #[error("operator interrupted the run")]
    Interrupted,
}

impl HarnessError {
    pub fn error_type(&self) -> &'static str {
        match self {
            HarnessError::Config(_) => "HarnessConfigError",
            HarnessError::Store(err) => store_error_type(err),
            HarnessError::CommandGrader(CommandGraderError::Store(err)) => store_error_type(err),
            HarnessError::CommandGrader(CommandGraderError::Artifact { .. }) => {
                "ArtifactWriteError"
            }
            HarnessError::Io(_) => "IoError",
            HarnessError::UnexpectedStatus(_) => "RuntimeError",
            HarnessError::Interrupted => "Interrupted",
        }
    }
}

#[derive(Clone, Default)]
pub struct RunOptions {
    pub sink: Option<SharedSink>,
    pub now: Option<Clock>,
    pub monotonic: Option<MonotonicClock>,
    pub shutdown: Option<ShutdownSignal>,
}

impl fmt::Debug for RunOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunOptions")
            .field("sink", &self.sink.is_some())
            .field("now", &self.now.is_some())
            .field("monotonic", &self.monotonic.is_some())
            .field("shutdown", &self.shutdown.is_some())
            .finish()
    }
}

impl RunOptions {
    pub fn with_sink(mut self, sink: SharedSink) -> Self {
        self.sink = Some(sink);
        self
    }

    pub fn with_now(mut self, now: Clock) -> Self {
        self.now = Some(now);
        self
    }

    pub fn with_monotonic(mut self, monotonic: MonotonicClock) -> Self {
        self.monotonic = Some(monotonic);
        self
    }

    pub fn with_shutdown(mut self, shutdown: ShutdownSignal) -> Self {
        self.shutdown = Some(shutdown);
        self
    }
}

pub(crate) fn default_clock() -> Clock {
    Arc::new(Utc::now)
}

pub(crate) fn default_monotonic() -> MonotonicClock {
    Arc::new(monotonic_seconds)
}

pub(crate) struct RecoveryState {
    pub recoveries_used: Arc<AtomicU32>,
    pub pending_handoff: Option<RecoveryHandoff>,
    pub resume_session: Option<String>,
}

impl RecoveryState {
    fn new() -> Self {
        Self {
            recoveries_used: Arc::new(AtomicU32::new(0)),
            pending_handoff: None,
            resume_session: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct SessionLimitState {
    pub reset_at: Option<DateTime<Utc>>,
    pub source: Option<ResetSource>,
}

pub async fn run_task(
    task: &Task,
    lifecycle: &mut Lifecycle,
    store: Arc<dyn HarnessStore>,
    config: &HarnessConfig,
    invoke: InvokeFn,
    options: RunOptions,
) -> Result<HarnessOutcome, HarnessError> {
    config.validate()?;
    let clock = options.now.unwrap_or_else(default_clock);
    let mclock = options.monotonic.unwrap_or_else(default_monotonic);
    let telemetry = Arc::new(RunTelemetry::new(
        options.sink,
        lifecycle.run_id.clone(),
        clock.clone(),
    ));
    let store = Arc::new(MirroringStore::new(store, telemetry.clone()));

    lifecycle.task_content_hash = store.save_task(task, clock())?;

    let run = Run::new(
        store.clone(),
        telemetry,
        lifecycle.clone(),
        clock,
        mclock,
        options.shutdown,
    );

    if let Err(err) = append_seed(&run, lifecycle) {
        *lifecycle = run.snapshot();
        return Err(err.into());
    }

    let result = match store.load_lifecycle(&run.run_id) {
        Ok(stored) => {
            if let Some(stored) = stored {
                run.with_lifecycle(|lc| {
                    lc.replace_from(&stored);
                    lc.attempts = stored.attempts.clone();
                });
            }
            drive(task, &run, config, &invoke).await
        }
        Err(err) => Err(err.into()),
    };

    let outcome = match result {
        Ok(session_state) => match store.list_attempts(&run.run_id) {
            Ok(attempts) => Ok((attempts, session_state)),
            Err(err) => Err(HarnessError::Store(err)),
        },
        Err(err) => Err(err),
    };
    let outcome = match outcome {
        Ok(done) => Ok(done),
        Err(HarnessError::Interrupted) => Err(HarnessError::Interrupted),
        Err(err) => match record_entry_crash(&run, &err) {
            Ok(()) => Err(err),
            Err(secondary) => Err(secondary.into()),
        },
    };

    *lifecycle = run.snapshot();
    outcome.map(|(attempts, session_state)| HarnessOutcome {
        lifecycle: lifecycle.clone(),
        attempts,
        session_limit_reset: session_state.reset_at,
        session_limit_source: session_state.source,
    })
}

fn append_seed(run: &Run, lifecycle: &Lifecycle) -> Result<(), StoreError> {
    let seed = run.append_payload(
        run.now(),
        None,
        DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
            task_id: lifecycle.task_id.clone(),
            worker_id: lifecycle.worker_id.clone(),
            artifacts_dir: lifecycle.artifacts_dir.clone(),
            task_content_hash: lifecycle.task_content_hash.clone(),
            source: lifecycle.source.clone(),
        }),
    );
    match seed {
        Ok(()) | Err(StoreError::Conflict(StoreConflictError::LifecycleAlreadyExists { .. })) => {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

async fn drive(
    task: &Task,
    run: &Run,
    config: &HarnessConfig,
    invoke: &InvokeFn,
) -> Result<SessionLimitState, HarnessError> {
    let mut recovery_state = RecoveryState::new();
    let mut session_state = SessionLimitState::default();

    if config.continue_conversation && run.status() == Status::Interrupted {
        recovery_state.resume_session = run.with_lifecycle(|lc| {
            let same_agent = lc.attempts.last().is_some_and(|attempt| {
                attempt.agent_context.get("agent_id") == Some(&config.agent_id)
            });
            (same_agent && !lc.session_id.is_empty()).then(|| lc.session_id.clone())
        });
    }
    match run.status() {
        Status::Pending | Status::Interrupted => run.transition(Status::Ready, "")?,
        _ => {}
    }

    loop {
        match run.status() {
            Status::Done | Status::Failed | Status::Interrupted | Status::AwaitingApproval => {
                break;
            }
            Status::Ready => {
                attempt::run_attempt(
                    task,
                    run,
                    config,
                    invoke,
                    &mut recovery_state,
                    &mut session_state,
                )
                .await?;
            }
            Status::FailedValidation | Status::InternalError => {
                let (eligible, retries, error) = run.with_lifecycle(|lc| {
                    (
                        lc.is_retry_eligible(config.max_retries),
                        lc.retries,
                        lc.error.clone(),
                    )
                });
                if eligible {
                    run.emit(
                        "harness.retry_scheduled",
                        object(json!({
                            "retries_used": retries,
                            "max_retries": config.max_retries,
                        })),
                        None,
                    );
                    run.transition(Status::Ready, "")?;
                    continue;
                }
                let terminal_error = if error.is_empty() {
                    format!("retries exhausted ({retries}/{})", config.max_retries)
                } else {
                    error
                };
                run.transition(Status::Failed, &terminal_error)?;
            }
            other => return Err(HarnessError::UnexpectedStatus(other)),
        }
    }
    Ok(session_state)
}

fn entry_crash_path(status: Status) -> &'static [Status] {
    match status {
        Status::Pending => &[Status::Ready, Status::Running, Status::Failed],
        Status::Ready => &[Status::Running, Status::Failed],
        Status::Running => &[Status::Failed],
        Status::Validating => &[Status::InternalError, Status::Failed],
        Status::FailedValidation | Status::InternalError => &[Status::Failed],
        Status::Done | Status::Failed | Status::Interrupted | Status::AwaitingApproval => &[],
    }
}

fn record_entry_crash(run: &Run, err: &HarnessError) -> Result<(), StoreError> {
    let error = format!("harness entry crash: {}: {err}", err.error_type());
    run.emit(
        "harness.crash",
        object(json!({
            "classification": "entry_error",
            "exception_type": err.error_type(),
            "message": err.to_string(),
        })),
        None,
    );
    for target in entry_crash_path(run.status()) {
        let target_error = if target.requires_error() {
            error.as_str()
        } else {
            ""
        };
        run.transition(*target, target_error)?;
    }
    Ok(())
}
