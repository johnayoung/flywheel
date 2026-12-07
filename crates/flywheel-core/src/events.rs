use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fmt;

use crate::lifecycle::{Attempt, Lifecycle, LifecycleTransitionError, Outcome, Status, StopReason};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DomainEventKind {
    LifecycleInitialized,
    TransitionedTo,
    Blocked,
    Unblocked,
    AwaitingApproval,
    RetryScheduled,
    AttemptStarted,
    AttemptFinalized,
    SessionRecorded,
    GraderEvaluated,
    CommandApplied,
    LandingParked,
    Landed,
    HeldOutGateEvaluated,
    LandingRedriven,
    LandingRouted,
}

impl DomainEventKind {
    pub const ALL: [DomainEventKind; 16] = [
        DomainEventKind::LifecycleInitialized,
        DomainEventKind::TransitionedTo,
        DomainEventKind::Blocked,
        DomainEventKind::Unblocked,
        DomainEventKind::AwaitingApproval,
        DomainEventKind::RetryScheduled,
        DomainEventKind::AttemptStarted,
        DomainEventKind::AttemptFinalized,
        DomainEventKind::SessionRecorded,
        DomainEventKind::GraderEvaluated,
        DomainEventKind::CommandApplied,
        DomainEventKind::LandingParked,
        DomainEventKind::Landed,
        DomainEventKind::HeldOutGateEvaluated,
        DomainEventKind::LandingRedriven,
        DomainEventKind::LandingRouted,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            DomainEventKind::LifecycleInitialized => "lifecycle_initialized",
            DomainEventKind::TransitionedTo => "transitioned_to",
            DomainEventKind::Blocked => "blocked",
            DomainEventKind::Unblocked => "unblocked",
            DomainEventKind::AwaitingApproval => "awaiting_approval",
            DomainEventKind::RetryScheduled => "retry_scheduled",
            DomainEventKind::AttemptStarted => "attempt_started",
            DomainEventKind::AttemptFinalized => "attempt_finalized",
            DomainEventKind::SessionRecorded => "session_recorded",
            DomainEventKind::GraderEvaluated => "grader_evaluated",
            DomainEventKind::CommandApplied => "command_applied",
            DomainEventKind::LandingParked => "landing_parked",
            DomainEventKind::Landed => "landed",
            DomainEventKind::HeldOutGateEvaluated => "held_out_gate_evaluated",
            DomainEventKind::LandingRedriven => "landing_redriven",
            DomainEventKind::LandingRouted => "landing_routed",
        }
    }

    pub const fn is_identity_fold(self) -> bool {
        matches!(
            self,
            DomainEventKind::Unblocked
                | DomainEventKind::RetryScheduled
                | DomainEventKind::GraderEvaluated
                | DomainEventKind::CommandApplied
                | DomainEventKind::LandingParked
                | DomainEventKind::Landed
                | DomainEventKind::HeldOutGateEvaluated
                | DomainEventKind::LandingRedriven
                | DomainEventKind::LandingRouted
        )
    }
}

impl fmt::Display for DomainEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for DomainEventKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        DomainEventKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| format!("unknown domain event kind {s:?}"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleInitialized {
    pub task_id: String,
    #[serde(default)]
    pub worker_id: String,
    #[serde(default)]
    pub artifacts_dir: String,
    #[serde(default)]
    pub task_content_hash: String,
    #[serde(default)]
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransitionedTo {
    pub target: Status,
    #[serde(default)]
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    pub requires_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwaitingApproval {
    pub awaiting_ordinal: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryScheduled {
    pub retries_used: u32,
    pub max_retries: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptStarted {
    pub number: u32,
    pub attempt_run_id: String,
    #[serde(with = "crate::event_serde::timestamp")]
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub agent_context: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptFinalized {
    pub number: u32,
    pub outcome: Outcome,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ended_at: DateTime<Utc>,
    #[serde(default)]
    pub agent_output: String,
    #[serde(default)]
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecorded {
    pub session_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraderEvaluated {
    pub ordinal: u32,
    pub grader_type: String,
    pub passed: bool,
    pub duration_ms: u64,
    #[serde(default)]
    pub grader_name: Option<String>,
    #[serde(default)]
    pub grader_spec: Map<String, Value>,
    #[serde(default)]
    pub payload: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandApplied {
    pub command_kind: String,
    #[serde(default)]
    pub command_payload: Map<String, Value>,
    #[serde(default)]
    pub command_id: Option<i64>,
}

pub const GATE_EXCERPT_MAX_BYTES: usize = 8192;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateGraderReceipt {
    #[serde(default)]
    pub grader_name: Option<String>,
    #[serde(default)]
    pub passed: bool,
    #[serde(default)]
    pub output_excerpt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reran: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flaky: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LandingParked {
    pub park_kind: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<GateGraderReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_wall_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tree: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Landed {
    pub strategy: String,
    pub landed_ref: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rung: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_wall_seconds: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<LandedBatch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receipts: Vec<GateGraderReceipt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LandedBatch {
    pub id: String,
    pub index: u32,
    pub size: u32,
}

impl LandedBatch {
    pub fn single(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            index: 1,
            size: 1,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingRedriven {
    pub result: String,
    #[serde(default)]
    pub park_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub initiator: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldOutGateEvaluated {
    pub outcome: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub receipts: Vec<GateGraderReceipt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandingRouted {
    pub winning_tier: u32,
    pub strategy: String,
    #[serde(default)]
    pub per_file_tiers: BTreeMap<String, u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DomainEventPayload {
    LifecycleInitialized(LifecycleInitialized),
    TransitionedTo(TransitionedTo),
    Blocked(Blocked),
    Unblocked,
    AwaitingApproval(AwaitingApproval),
    RetryScheduled(RetryScheduled),
    AttemptStarted(AttemptStarted),
    AttemptFinalized(AttemptFinalized),
    SessionRecorded(SessionRecorded),
    GraderEvaluated(GraderEvaluated),
    CommandApplied(CommandApplied),
    LandingParked(LandingParked),
    Landed(Landed),
    HeldOutGateEvaluated(HeldOutGateEvaluated),
    LandingRedriven(LandingRedriven),
    LandingRouted(LandingRouted),
}

impl DomainEventPayload {
    pub const fn kind(&self) -> DomainEventKind {
        match self {
            DomainEventPayload::LifecycleInitialized(_) => DomainEventKind::LifecycleInitialized,
            DomainEventPayload::TransitionedTo(_) => DomainEventKind::TransitionedTo,
            DomainEventPayload::Blocked(_) => DomainEventKind::Blocked,
            DomainEventPayload::Unblocked => DomainEventKind::Unblocked,
            DomainEventPayload::AwaitingApproval(_) => DomainEventKind::AwaitingApproval,
            DomainEventPayload::RetryScheduled(_) => DomainEventKind::RetryScheduled,
            DomainEventPayload::AttemptStarted(_) => DomainEventKind::AttemptStarted,
            DomainEventPayload::AttemptFinalized(_) => DomainEventKind::AttemptFinalized,
            DomainEventPayload::SessionRecorded(_) => DomainEventKind::SessionRecorded,
            DomainEventPayload::GraderEvaluated(_) => DomainEventKind::GraderEvaluated,
            DomainEventPayload::CommandApplied(_) => DomainEventKind::CommandApplied,
            DomainEventPayload::LandingParked(_) => DomainEventKind::LandingParked,
            DomainEventPayload::Landed(_) => DomainEventKind::Landed,
            DomainEventPayload::HeldOutGateEvaluated(_) => DomainEventKind::HeldOutGateEvaluated,
            DomainEventPayload::LandingRedriven(_) => DomainEventKind::LandingRedriven,
            DomainEventPayload::LandingRouted(_) => DomainEventKind::LandingRouted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainEvent {
    pub run_id: String,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub attempt_number: Option<u32>,
    #[serde(default)]
    pub sequence: Option<u64>,
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(flatten)]
    pub payload: DomainEventPayload,
}

impl DomainEvent {
    pub fn new(run_id: impl Into<String>, ts: DateTime<Utc>, payload: DomainEventPayload) -> Self {
        Self {
            run_id: run_id.into(),
            ts,
            attempt_number: None,
            sequence: None,
            id: None,
            payload,
        }
    }

    pub fn with_attempt_number(mut self, attempt_number: u32) -> Self {
        self.attempt_number = Some(attempt_number);
        self
    }

    pub const fn kind(&self) -> DomainEventKind {
        self.payload.kind()
    }
}

pub const PARK_KIND_UNCOMMITTED_WORK: &str = "uncommitted-work";
pub const PARK_KIND_DIVERGENT_BASE: &str = "divergent-base";
pub const PARK_KIND_STANDING_VERIFY: &str = "standing-verify";
pub const PARK_KIND_HELD_OUT_GATE: &str = "held-out-gate";
pub const PARK_KIND_PROTECTED_PATHS: &str = "protected-paths";
pub const PARK_KIND_PUSH_FAILED: &str = "push-failed";
pub const PARK_KIND_SUBMIT_ERROR: &str = "submit-error";
pub const PARK_KIND_MERGE_CONFLICT: &str = "merge-conflict";

pub const LANDING_PARK_KINDS: [&str; 8] = [
    PARK_KIND_UNCOMMITTED_WORK,
    PARK_KIND_DIVERGENT_BASE,
    PARK_KIND_STANDING_VERIFY,
    PARK_KIND_HELD_OUT_GATE,
    PARK_KIND_PROTECTED_PATHS,
    PARK_KIND_PUSH_FAILED,
    PARK_KIND_SUBMIT_ERROR,
    PARK_KIND_MERGE_CONFLICT,
];

pub const LANDING_STRAND_KINDS: [&str; 4] = [
    PARK_KIND_UNCOMMITTED_WORK,
    PARK_KIND_DIVERGENT_BASE,
    PARK_KIND_STANDING_VERIFY,
    PARK_KIND_PROTECTED_PATHS,
];

pub const LANDING_STRATEGY_MERGE: &str = "merge";
pub const LANDING_STRATEGY_PR: &str = "pr";

pub const LANDING_STRATEGIES: [&str; 2] = [LANDING_STRATEGY_MERGE, LANDING_STRATEGY_PR];

pub const RUNG_FAST_FORWARD: &str = "fast-forward";
pub const RUNG_REBASE: &str = "rebase";
pub const RUNG_MERGE_FALLBACK: &str = "merge-fallback";
pub const RUNG_AGENT_RESOLVED: &str = "agent-resolved";

pub const LANDING_RUNGS: [&str; 4] = [
    RUNG_FAST_FORWARD,
    RUNG_REBASE,
    RUNG_MERGE_FALLBACK,
    RUNG_AGENT_RESOLVED,
];

pub const REDRIVE_RESULT_LANDED: &str = "landed";
pub const REDRIVE_RESULT_REPARKED: &str = "re-parked";
pub const REDRIVE_RESULT_ROUTED: &str = "routed";

pub const LANDING_REDRIVE_RESULTS: [&str; 3] = [
    REDRIVE_RESULT_LANDED,
    REDRIVE_RESULT_REPARKED,
    REDRIVE_RESULT_ROUTED,
];

pub const REDRIVE_INITIATOR_OPERATOR: &str = "operator";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EventReplayError {
    #[error("cannot replay an empty event stream")]
    EmptyStream,
    #[error("event stream must begin with LifecycleInitialized")]
    MissingSeed,
    #[error("LifecycleInitialized must be the first and only seed event")]
    DuplicateSeed,
    #[error("AttemptStarted for attempt number {number} that is already open")]
    DuplicateAttempt { number: u32 },
    #[error("AttemptFinalized for unknown attempt number {number}")]
    UnknownAttempt { number: u32 },
    #[error(transparent)]
    Transition(#[from] LifecycleTransitionError),
}

fn seed(event: &DomainEvent, init: &LifecycleInitialized) -> Lifecycle {
    let mut lifecycle = Lifecycle::new(init.task_id.clone()).with_run_id(event.run_id.clone());
    lifecycle.worker_id = init.worker_id.clone();
    lifecycle.artifacts_dir = init.artifacts_dir.clone();
    lifecycle.task_content_hash = init.task_content_hash.clone();
    lifecycle.source = init.source.clone();
    lifecycle
}

pub fn fold_into(state: &mut Lifecycle, event: &DomainEvent) -> Result<(), EventReplayError> {
    state.version += 1;
    match &event.payload {
        DomainEventPayload::LifecycleInitialized(_) => {
            return Err(EventReplayError::DuplicateSeed);
        }
        DomainEventPayload::TransitionedTo(t) => {
            state.apply_transition(t.target, &t.error, Some(event.ts))?;
        }
        DomainEventPayload::Blocked(b) => {
            state.blocked_requires_json = Some(b.requires_json.clone());
        }
        DomainEventPayload::AwaitingApproval(a) => {
            state.awaiting_manual_ordinal = Some(a.awaiting_ordinal);
        }
        DomainEventPayload::AttemptStarted(a) => {
            if state
                .attempts
                .iter()
                .any(|existing| existing.number == a.number)
            {
                return Err(EventReplayError::DuplicateAttempt { number: a.number });
            }
            let mut attempt = Attempt::new(a.number, a.started_at, a.attempt_run_id.clone());
            attempt.agent_context = a.agent_context.clone();
            state.attempts.push(attempt);
        }
        DomainEventPayload::AttemptFinalized(f) => {
            let attempt = state
                .attempts
                .iter_mut()
                .find(|existing| existing.number == f.number)
                .ok_or(EventReplayError::UnknownAttempt { number: f.number })?;
            attempt.ended_at = Some(f.ended_at);
            attempt.outcome = Some(f.outcome);
            attempt.agent_output = f.agent_output.clone();
            attempt.error = f.error.clone();
            attempt.stop_reason = f.stop_reason.clone();
            state.agent_output = f.agent_output.clone();
        }
        DomainEventPayload::SessionRecorded(s) => {
            state.session_id = s.session_id.clone();
        }
        DomainEventPayload::Unblocked
        | DomainEventPayload::RetryScheduled(_)
        | DomainEventPayload::GraderEvaluated(_)
        | DomainEventPayload::CommandApplied(_)
        | DomainEventPayload::LandingParked(_)
        | DomainEventPayload::Landed(_)
        | DomainEventPayload::HeldOutGateEvaluated(_)
        | DomainEventPayload::LandingRedriven(_)
        | DomainEventPayload::LandingRouted(_) => {}
    }
    Ok(())
}

pub fn apply(
    state: Option<&Lifecycle>,
    event: &DomainEvent,
) -> Result<Lifecycle, EventReplayError> {
    match (&event.payload, state) {
        (DomainEventPayload::LifecycleInitialized(init), None) => Ok(seed(event, init)),
        (DomainEventPayload::LifecycleInitialized(_), Some(_)) => {
            Err(EventReplayError::DuplicateSeed)
        }
        (_, None) => Err(EventReplayError::MissingSeed),
        (_, Some(current)) => {
            let mut next = current.clone();
            fold_into(&mut next, event)?;
            Ok(next)
        }
    }
}

pub fn replay<'a, I>(events: I) -> Result<Lifecycle, EventReplayError>
where
    I: IntoIterator<Item = &'a DomainEvent>,
{
    let mut state: Option<Lifecycle> = None;
    for event in events {
        match state.as_mut() {
            None => state = Some(apply(None, event)?),
            Some(current) => fold_into(current, event)?,
        }
    }
    state.ok_or(EventReplayError::EmptyStream)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ts(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_780_027_200 + secs, 0).unwrap()
    }

    fn ev(secs: i64, payload: DomainEventPayload) -> DomainEvent {
        DomainEvent::new("run-1", ts(secs), payload)
    }

    fn init(secs: i64) -> DomainEvent {
        ev(
            secs,
            DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
                task_id: "task-1".into(),
                worker_id: "worker-1".into(),
                artifacts_dir: "/artifacts/run-1".into(),
                ..LifecycleInitialized::default()
            }),
        )
    }

    fn to(secs: i64, target: Status) -> DomainEvent {
        ev(
            secs,
            DomainEventPayload::TransitionedTo(TransitionedTo {
                target,
                error: String::new(),
            }),
        )
    }

    fn to_err(secs: i64, target: Status, error: &str) -> DomainEvent {
        ev(
            secs,
            DomainEventPayload::TransitionedTo(TransitionedTo {
                target,
                error: error.into(),
            }),
        )
    }

    fn happy_path() -> Vec<DomainEvent> {
        vec![
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            ev(
                3,
                DomainEventPayload::AttemptStarted(AttemptStarted {
                    number: 1,
                    attempt_run_id: "run-1".into(),
                    started_at: ts(3),
                    agent_context: BTreeMap::from([(
                        "model".to_owned(),
                        "claude-opus-4-8".to_owned(),
                    )]),
                }),
            )
            .with_attempt_number(1),
            to(4, Status::Validating),
            ev(
                5,
                DomainEventPayload::GraderEvaluated(GraderEvaluated {
                    ordinal: 0,
                    grader_type: "command".into(),
                    passed: true,
                    duration_ms: 12,
                    grader_name: Some("pytest".into()),
                    grader_spec: json!({"run": "uv run pytest"}).as_object().unwrap().clone(),
                    payload: json!({"exit_code": 0}).as_object().unwrap().clone(),
                }),
            )
            .with_attempt_number(1),
            ev(
                6,
                DomainEventPayload::AttemptFinalized(AttemptFinalized {
                    number: 1,
                    outcome: Outcome::Succeeded,
                    ended_at: ts(6),
                    agent_output: "all done".into(),
                    error: String::new(),
                    stop_reason: None,
                }),
            )
            .with_attempt_number(1),
            to(7, Status::Done),
        ]
    }

    fn done_run() -> Lifecycle {
        replay(&[
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            to(3, Status::Validating),
            to(4, Status::Done),
        ])
        .unwrap()
    }

    #[test]
    fn replay_rejects_empty_stream() {
        assert_eq!(replay(&[]).unwrap_err(), EventReplayError::EmptyStream);
    }

    #[test]
    fn replay_requires_leading_initialized() {
        assert_eq!(
            replay(&[to(1, Status::Ready)]).unwrap_err(),
            EventReplayError::MissingSeed
        );
    }

    #[test]
    fn duplicate_initialization_raises() {
        assert_eq!(
            replay(&[init(0), init(1)]).unwrap_err(),
            EventReplayError::DuplicateSeed
        );
        let seeded = replay(&[init(0)]).unwrap();
        assert_eq!(
            apply(Some(&seeded), &init(1)).unwrap_err(),
            EventReplayError::DuplicateSeed
        );
    }

    #[test]
    fn version_equals_domain_event_count() {
        let events = happy_path();
        let lc = replay(&events).unwrap();
        assert_eq!(lc.version as usize, events.len());
    }

    #[test]
    fn stop_reason_on_the_finalizing_event_survives_replay() {
        let reasons = [
            None,
            Some(StopReason::Verified),
            Some(StopReason::ChecksFailed {
                check: "pytest".into(),
            }),
            Some(StopReason::LandingBlocked {
                reason: "divergent-base".into(),
            }),
            Some(StopReason::Crash),
        ];
        for reason in reasons {
            let events: Vec<DomainEvent> = happy_path()
                .into_iter()
                .map(|mut event| {
                    if let DomainEventPayload::AttemptFinalized(f) = &mut event.payload {
                        f.stop_reason = reason.clone();
                    }
                    event
                })
                .collect();
            let lc = replay(&events).unwrap();
            assert_eq!(lc.attempts[0].stop_reason, reason);
            let rows: Vec<_> = events
                .iter()
                .map(|e| crate::event_serde::event_to_row(e).unwrap())
                .collect();
            let restored: Vec<DomainEvent> = rows
                .iter()
                .map(|r| crate::event_serde::event_from_row(r).unwrap())
                .collect();
            assert_eq!(replay(&restored).unwrap(), lc);
        }
    }

    #[test]
    fn stop_reason_is_none_for_an_attempt_that_never_finalized() {
        let events: Vec<DomainEvent> = happy_path()
            .into_iter()
            .filter(|e| !matches!(e.payload, DomainEventPayload::AttemptFinalized(_)))
            .collect();
        let lc = replay(&events).unwrap();
        assert_eq!(lc.attempts[0].stop_reason, None);
    }

    #[test]
    fn replay_is_deterministic_and_matches_stepwise_apply() {
        let events = happy_path();
        let whole = replay(&events).unwrap();
        assert_eq!(whole, replay(&events).unwrap());
        let mut stepwise: Option<Lifecycle> = None;
        for event in &events {
            stepwise = Some(apply(stepwise.as_ref(), event).unwrap());
        }
        assert_eq!(stepwise.unwrap(), whole);
    }

    #[test]
    fn happy_path_folds_to_done_with_finalized_attempt() {
        let lc = replay(&happy_path()).unwrap();
        assert_eq!(lc.status, Status::Done);
        assert_eq!(lc.task_id, "task-1");
        assert_eq!(lc.run_id, "run-1");
        assert_eq!(lc.worker_id, "worker-1");
        assert_eq!(lc.artifacts_dir, "/artifacts/run-1");
        assert_eq!(lc.agent_output, "all done");
        assert_eq!(lc.attempts.len(), 1);
        let only = &lc.attempts[0];
        assert_eq!(only.number, 1);
        assert_eq!(only.run_id, "run-1");
        assert_eq!(only.outcome, Some(Outcome::Succeeded));
        assert_eq!(only.ended_at, Some(ts(6)));
        assert_eq!(only.agent_output, "all done");
        assert_eq!(only.agent_context["model"], "claude-opus-4-8");
        assert_eq!(lc.timestamps[&Status::Done], ts(7));
    }

    #[test]
    fn illegal_transition_surfaces_loudly() {
        let err = replay(&[init(0), to(1, Status::Running)]).unwrap_err();
        assert_eq!(
            err,
            EventReplayError::Transition(LifecycleTransitionError::IllegalEdge {
                from: Status::Pending,
                to: Status::Running,
            })
        );
    }

    #[test]
    fn transition_to_failure_requires_error() {
        let err = replay(&[
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            to(3, Status::Validating),
            to(4, Status::FailedValidation),
        ])
        .unwrap_err();
        assert_eq!(
            err,
            EventReplayError::Transition(LifecycleTransitionError::MissingError {
                to: Status::FailedValidation,
            })
        );
    }

    #[test]
    fn retry_edge_increments_retries_and_clears_error() {
        let events = vec![
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            to(3, Status::Validating),
            to_err(4, Status::FailedValidation, "grader failed"),
            ev(
                5,
                DomainEventPayload::RetryScheduled(RetryScheduled {
                    retries_used: 0,
                    max_retries: 2,
                }),
            ),
            to(6, Status::Ready),
        ];
        let lc = replay(&events).unwrap();
        assert_eq!(lc.status, Status::Ready);
        assert_eq!(lc.retries, 1);
        assert_eq!(lc.error, "");
        assert_eq!(lc.version as usize, events.len());
    }

    #[test]
    fn blocked_snapshot_set_then_cleared_on_ready() {
        let snapshot = r#"[{"type": "command_grader", "name": "build"}]"#;
        let mut events = vec![
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            ev(
                3,
                DomainEventPayload::Blocked(Blocked {
                    requires_json: snapshot.into(),
                }),
            ),
            to(4, Status::Interrupted),
        ];
        let interrupted = replay(&events).unwrap();
        assert_eq!(interrupted.status, Status::Interrupted);
        assert_eq!(interrupted.blocked_requires_json.as_deref(), Some(snapshot));

        events.push(ev(5, DomainEventPayload::Unblocked));
        events.push(to(6, Status::Ready));
        let recovered = replay(&events).unwrap();
        assert_eq!(recovered.status, Status::Ready);
        assert_eq!(recovered.blocked_requires_json, None);
        assert_eq!(recovered.retries, 0);
    }

    #[test]
    fn awaiting_approval_folds_ordinal_and_clears_on_exit() {
        let mut events = vec![
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            to(3, Status::Validating),
            ev(
                4,
                DomainEventPayload::AwaitingApproval(AwaitingApproval {
                    awaiting_ordinal: 2,
                }),
            ),
            to(5, Status::AwaitingApproval),
        ];
        let parked = replay(&events).unwrap();
        assert_eq!(parked.status, Status::AwaitingApproval);
        assert_eq!(parked.awaiting_manual_ordinal, Some(2));
        events.push(to(6, Status::Done));
        let approved = replay(&events).unwrap();
        assert_eq!(approved.awaiting_manual_ordinal, None);
    }

    #[test]
    fn session_recorded_folds_session_id() {
        let lc = replay(&[
            init(0),
            ev(
                1,
                DomainEventPayload::SessionRecorded(SessionRecorded {
                    session_id: "sess-42".into(),
                }),
            ),
        ])
        .unwrap();
        assert_eq!(lc.session_id, "sess-42");
    }

    #[test]
    fn identity_fold_events_only_advance_version() {
        let before = replay(&[init(0), to(1, Status::Ready)]).unwrap();
        let identity_events = [
            DomainEventPayload::Unblocked,
            DomainEventPayload::RetryScheduled(RetryScheduled {
                retries_used: 0,
                max_retries: 1,
            }),
            DomainEventPayload::GraderEvaluated(GraderEvaluated {
                ordinal: 0,
                grader_type: "command".into(),
                passed: true,
                duration_ms: 1,
                grader_name: None,
                grader_spec: Map::new(),
                payload: Map::new(),
            }),
            DomainEventPayload::CommandApplied(CommandApplied {
                command_kind: "say".into(),
                command_payload: json!({"text": "focus on graders"})
                    .as_object()
                    .unwrap()
                    .clone(),
                command_id: Some(7),
            }),
            DomainEventPayload::LandingParked(LandingParked {
                park_kind: PARK_KIND_UNCOMMITTED_WORK.into(),
                detail: "DONE with an uncommitted tree on flywheel/01/t1".into(),
                ..LandingParked::default()
            }),
            DomainEventPayload::Landed(Landed {
                strategy: LANDING_STRATEGY_MERGE.into(),
                landed_ref: "a".repeat(40),
                batch: Some(LandedBatch::single("batch-1")),
                ..Landed::default()
            }),
            DomainEventPayload::HeldOutGateEvaluated(HeldOutGateEvaluated {
                outcome: "fail".into(),
                reason: "held-out gate FAILED".into(),
                receipts: vec![GateGraderReceipt {
                    grader_name: Some("oracle".into()),
                    passed: false,
                    output_excerpt: "boom\n".into(),
                    ..Default::default()
                }],
            }),
            DomainEventPayload::LandingRedriven(LandingRedriven {
                result: REDRIVE_RESULT_LANDED.into(),
                park_kind: PARK_KIND_STANDING_VERIFY.into(),
                ..LandingRedriven::default()
            }),
            DomainEventPayload::LandingRouted(LandingRouted {
                winning_tier: 1,
                strategy: "phase".into(),
                per_file_tiers: BTreeMap::from([("src/x.py".to_owned(), 1)]),
            }),
        ];
        for payload in identity_events {
            assert!(payload.kind().is_identity_fold(), "{}", payload.kind());
            let after = apply(Some(&before), &ev(2, payload)).unwrap();
            assert_eq!(after.version, before.version + 1);
            assert_eq!(after.status, before.status);
            assert_eq!(after.retries, before.retries);
            assert_eq!(after.error, before.error);
            assert_eq!(after.attempts, before.attempts);
            assert_eq!(after.blocked_requires_json, before.blocked_requires_json);
            assert_eq!(after.agent_output, before.agent_output);
            assert_eq!(after.timestamps, before.timestamps);
        }
    }

    #[test]
    fn landing_witnesses_leave_terminal_done_in_place() {
        let done = done_run();
        for payload in [
            DomainEventPayload::LandingParked(LandingParked {
                park_kind: PARK_KIND_DIVERGENT_BASE.into(),
                detail: "base advanced; rebase conflicted".into(),
                ..LandingParked::default()
            }),
            DomainEventPayload::Landed(Landed {
                strategy: LANDING_STRATEGY_PR.into(),
                landed_ref: "https://example.test/pr/7".into(),
                batch: Some(LandedBatch::single("batch-1")),
                ..Landed::default()
            }),
            DomainEventPayload::HeldOutGateEvaluated(HeldOutGateEvaluated {
                outcome: "no_gate".into(),
                ..HeldOutGateEvaluated::default()
            }),
            DomainEventPayload::LandingRedriven(LandingRedriven {
                result: REDRIVE_RESULT_ROUTED.into(),
                park_kind: String::new(),
                ..LandingRedriven::default()
            }),
            DomainEventPayload::LandingRouted(LandingRouted {
                winning_tier: 2,
                strategy: "pr".into(),
                per_file_tiers: BTreeMap::from([
                    ("docs/a.md".to_owned(), 0),
                    (".github/ci.yml".to_owned(), 2),
                ]),
            }),
        ] {
            let after = apply(Some(&done), &ev(5, payload)).unwrap();
            assert_eq!(after.status, Status::Done);
            assert_eq!(after.version, done.version + 1);
        }
    }

    #[test]
    fn apply_does_not_mutate_input() {
        let before = replay(&[init(0), to(1, Status::Ready)]).unwrap();
        let snapshot = before.clone();
        let after = apply(Some(&before), &to(2, Status::Running)).unwrap();
        assert_eq!(before, snapshot);
        assert_eq!(after.status, Status::Running);
        assert_eq!(after.version, before.version + 1);
    }

    #[test]
    fn finalize_unknown_attempt_raises() {
        let err = replay(&[
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            ev(
                3,
                DomainEventPayload::AttemptFinalized(AttemptFinalized {
                    number: 99,
                    outcome: Outcome::Succeeded,
                    ended_at: ts(3),
                    agent_output: String::new(),
                    error: String::new(),
                    stop_reason: None,
                }),
            ),
        ])
        .unwrap_err();
        assert_eq!(err, EventReplayError::UnknownAttempt { number: 99 });
    }

    #[test]
    fn duplicate_attempt_start_raises() {
        let start = |secs| {
            ev(
                secs,
                DomainEventPayload::AttemptStarted(AttemptStarted {
                    number: 1,
                    attempt_run_id: "run-1".into(),
                    started_at: ts(secs),
                    agent_context: BTreeMap::new(),
                }),
            )
        };
        let err = replay(&[
            init(0),
            to(1, Status::Ready),
            to(2, Status::Running),
            start(3),
            start(4),
        ])
        .unwrap_err();
        assert_eq!(err, EventReplayError::DuplicateAttempt { number: 1 });
    }

    #[test]
    fn reducer_matches_imperative_transition_to() {
        let mut imperative = Lifecycle::new("task-1").with_run_id("run-1");
        imperative.worker_id = "worker-1".into();
        imperative.artifacts_dir = "/artifacts/run-1".into();
        imperative
            .transition_to(Status::Ready, "", Some(ts(1)))
            .unwrap();
        imperative
            .transition_to(Status::Running, "", Some(ts(2)))
            .unwrap();

        let folded = replay(&[init(0), to(1, Status::Ready), to(2, Status::Running)]).unwrap();
        assert_eq!(folded, imperative);
    }

    #[test]
    fn kind_strings_are_stable_and_round_trip() {
        for kind in DomainEventKind::ALL {
            assert_eq!(kind.as_str().parse::<DomainEventKind>().unwrap(), kind);
            assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{kind}\""));
        }
        assert_eq!(DomainEventKind::LandingParked.as_str(), "landing_parked");
        assert_eq!(DomainEventKind::Landed.as_str(), "landed");
        assert_eq!(
            DomainEventKind::HeldOutGateEvaluated.as_str(),
            "held_out_gate_evaluated"
        );
        assert_eq!(
            DomainEventKind::LandingRedriven.as_str(),
            "landing_redriven"
        );
        assert_eq!(DomainEventKind::LandingRouted.as_str(), "landing_routed");
        assert!("nope".parse::<DomainEventKind>().is_err());
        assert_eq!(
            ev(0, DomainEventPayload::Unblocked).kind(),
            DomainEventKind::Unblocked
        );
    }

    #[test]
    fn vocabularies_are_closed_and_strands_are_a_subset_of_park_kinds() {
        assert_eq!(LANDING_PARK_KINDS.len(), 8);
        for kind in LANDING_STRAND_KINDS {
            assert!(LANDING_PARK_KINDS.contains(&kind), "{kind}");
        }
        assert!(!LANDING_STRAND_KINDS.contains(&PARK_KIND_MERGE_CONFLICT));
        assert_eq!(LANDING_STRATEGIES, ["merge", "pr"]);
        assert_eq!(LANDING_RUNGS.len(), 4);
        assert_eq!(LANDING_REDRIVE_RESULTS, ["landed", "re-parked", "routed"]);
        assert_eq!(GATE_EXCERPT_MAX_BYTES, 8192);
    }
}
