use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Ready,
    Running,
    Validating,
    AwaitingApproval,
    FailedValidation,
    InternalError,
    Done,
    Failed,
    Interrupted,
}

impl Status {
    pub const ALL: [Status; 10] = [
        Status::Pending,
        Status::Ready,
        Status::Running,
        Status::Validating,
        Status::AwaitingApproval,
        Status::FailedValidation,
        Status::InternalError,
        Status::Done,
        Status::Failed,
        Status::Interrupted,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Ready => "ready",
            Status::Running => "running",
            Status::Validating => "validating",
            Status::AwaitingApproval => "awaiting_approval",
            Status::FailedValidation => "failed_validation",
            Status::InternalError => "internal_error",
            Status::Done => "done",
            Status::Failed => "failed",
            Status::Interrupted => "interrupted",
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Status::Done | Status::Failed)
    }

    pub const fn is_retry_source(self) -> bool {
        matches!(self, Status::FailedValidation | Status::InternalError)
    }

    pub const fn requires_error(self) -> bool {
        matches!(
            self,
            Status::Failed | Status::FailedValidation | Status::InternalError
        )
    }

    pub const fn valid_targets(self) -> &'static [Status] {
        match self {
            Status::Pending => &[Status::Ready, Status::Interrupted],
            Status::Ready => &[Status::Running],
            Status::Running => &[
                Status::Validating,
                Status::Failed,
                Status::Interrupted,
                Status::InternalError,
            ],
            Status::Validating => &[
                Status::Done,
                Status::AwaitingApproval,
                Status::FailedValidation,
                Status::Interrupted,
                Status::InternalError,
            ],
            Status::AwaitingApproval => &[Status::Done, Status::FailedValidation],
            Status::FailedValidation => &[Status::Ready, Status::Failed],
            Status::InternalError => &[Status::Ready, Status::Failed],
            Status::Interrupted => &[Status::Ready],
            Status::Done | Status::Failed => &[],
        }
    }

    pub fn can_transition_to(self, target: Status) -> bool {
        self.valid_targets().contains(&target)
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Status {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Status::ALL
            .into_iter()
            .find(|st| st.as_str() == s)
            .ok_or_else(|| format!("unknown status {s:?}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    ValidationFailed,
    AgentError,
    Cancelled,
    InternalError,
    Recovered,
}

impl Outcome {
    pub const ALL: [Outcome; 6] = [
        Outcome::Succeeded,
        Outcome::ValidationFailed,
        Outcome::AgentError,
        Outcome::Cancelled,
        Outcome::InternalError,
        Outcome::Recovered,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Outcome::Succeeded => "succeeded",
            Outcome::ValidationFailed => "validation_failed",
            Outcome::AgentError => "agent_error",
            Outcome::Cancelled => "cancelled",
            Outcome::InternalError => "internal_error",
            Outcome::Recovered => "recovered",
        }
    }

    pub const fn is_failed(self) -> bool {
        matches!(
            self,
            Outcome::ValidationFailed | Outcome::AgentError | Outcome::InternalError
        )
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Outcome {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Outcome::ALL
            .into_iter()
            .find(|o| o.as_str() == s)
            .ok_or_else(|| format!("unknown outcome {s:?}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    Verified,
    ChecksFailed { check: String },
    JudgeFailed { check: String },
    AgentGaveUp,
    AgentClaimedAlreadyDone,
    TransientExhausted,
    ProviderRateLimited,
    DeadlineExceeded,
    Hang,
    ProtocolFailure,
    DidNotConverge,
    OperatorInterrupted,
    WorkerInterrupted,
    LandingBlocked { reason: String },
    BudgetExceeded,
    Crash,
}

impl StopReason {
    pub const fn kind(&self) -> &'static str {
        match self {
            StopReason::Verified => "verified",
            StopReason::ChecksFailed { .. } => "checks_failed",
            StopReason::JudgeFailed { .. } => "judge_failed",
            StopReason::AgentGaveUp => "agent_gave_up",
            StopReason::AgentClaimedAlreadyDone => "agent_claimed_already_done",
            StopReason::TransientExhausted => "transient_exhausted",
            StopReason::ProviderRateLimited => "provider_rate_limited",
            StopReason::DeadlineExceeded => "deadline_exceeded",
            StopReason::Hang => "hang",
            StopReason::ProtocolFailure => "protocol_failure",
            StopReason::DidNotConverge => "did_not_converge",
            StopReason::OperatorInterrupted => "operator_interrupted",
            StopReason::WorkerInterrupted => "worker_interrupted",
            StopReason::LandingBlocked { .. } => "landing_blocked",
            StopReason::BudgetExceeded => "budget_exceeded",
            StopReason::Crash => "crash",
        }
    }
}

impl fmt::Display for StopReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StopReason::ChecksFailed { check } | StopReason::JudgeFailed { check } => {
                write!(f, "{}{{{check}}}", self.kind())
            }
            StopReason::LandingBlocked { reason } => write!(f, "{}{{{reason}}}", self.kind()),
            _ => f.write_str(self.kind()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleTransitionError {
    #[error("illegal transition {from} -> {to}")]
    IllegalEdge { from: Status, to: Status },
    #[error("transition to {to} requires a non-empty error")]
    MissingError { to: Status },
}

pub fn default_run_id() -> String {
    format!("run-{}", uuid::Uuid::new_v4().simple())
}

pub const COST_BASIS: &str = "cost_basis";
pub const COST_ESTIMATED: &str = "estimated";

pub fn estimate_mark(estimated: bool, usd: f64) -> &'static str {
    if estimated && usd > 0.0 { "~" } else { "" }
}

pub const CONTEXT_TOKENS: &str = "context_tokens";
pub const CONTEXT_WINDOW: &str = "context_window";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUse {
    pub tokens: u64,
    pub window: Option<u64>,
}

impl ContextUse {
    pub fn percent(&self) -> Option<u64> {
        let window = self.window.filter(|window| *window > 0)?;
        Some((self.tokens as f64 / window as f64 * 100.0).round() as u64)
    }
}

impl fmt::Display for ContextUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.tokens)?;
        match (self.window, self.percent()) {
            (Some(window), Some(percent)) => write!(f, "/{window} ({percent}%)"),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Attempt {
    pub number: u32,
    pub started_at: DateTime<Utc>,
    pub run_id: String,
    pub ended_at: Option<DateTime<Utc>>,
    pub outcome: Option<Outcome>,
    pub agent_output: String,
    pub error: String,
    pub agent_context: BTreeMap<String, String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub iterations_completed: u64,
    pub turns: u64,
    pub total_cost_usd: f64,
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

impl Attempt {
    pub fn new(number: u32, started_at: DateTime<Utc>, run_id: impl Into<String>) -> Self {
        Self {
            number,
            started_at,
            run_id: run_id.into(),
            ended_at: None,
            outcome: None,
            agent_output: String::new(),
            error: String::new(),
            agent_context: BTreeMap::new(),
            input_tokens: 0,
            output_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_read_input_tokens: 0,
            iterations_completed: 0,
            turns: 0,
            total_cost_usd: 0.0,
            last_activity_at: None,
            stop_reason: None,
        }
    }

    pub fn cost_estimated(&self) -> bool {
        self.agent_context.get(COST_BASIS).map(String::as_str) == Some(COST_ESTIMATED)
    }

    pub fn add_cost(&mut self, usd: f64, estimated: bool) {
        self.total_cost_usd += usd;
        if estimated {
            self.agent_context
                .insert(COST_BASIS.to_owned(), COST_ESTIMATED.to_owned());
        }
    }

    pub fn context_use(&self) -> Option<ContextUse> {
        let count = |key: &str| self.agent_context.get(key)?.parse::<u64>().ok();
        Some(ContextUse {
            tokens: count(CONTEXT_TOKENS)?,
            window: count(CONTEXT_WINDOW),
        })
    }

    pub fn set_context_use(&mut self, context: ContextUse) {
        self.agent_context
            .insert(CONTEXT_TOKENS.to_owned(), context.tokens.to_string());
        match context.window {
            Some(window) => self
                .agent_context
                .insert(CONTEXT_WINDOW.to_owned(), window.to_string()),
            None => self.agent_context.remove(CONTEXT_WINDOW),
        };
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            + self.output_tokens
            + self.cache_creation_input_tokens
            + self.cache_read_input_tokens
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lifecycle {
    pub task_id: String,
    pub run_id: String,
    pub worker_id: String,
    pub status: Status,
    pub timestamps: BTreeMap<Status, DateTime<Utc>>,
    pub version: u64,
    pub retries: u32,
    pub error: String,
    pub agent_output: String,
    pub attempts: Vec<Attempt>,
    pub session_id: String,
    pub artifacts_dir: String,
    pub blocked_requires_json: Option<String>,
    pub awaiting_manual_ordinal: Option<u32>,
    pub task_content_hash: String,
    pub source: String,
}

impl Lifecycle {
    pub fn new(task_id: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            run_id: default_run_id(),
            worker_id: String::new(),
            status: Status::Pending,
            timestamps: BTreeMap::new(),
            version: 1,
            retries: 0,
            error: String::new(),
            agent_output: String::new(),
            attempts: Vec::new(),
            session_id: String::new(),
            artifacts_dir: String::new(),
            blocked_requires_json: None,
            awaiting_manual_ordinal: None,
            task_content_hash: String::new(),
            source: String::new(),
        }
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = run_id.into();
        self
    }

    pub fn apply_transition(
        &mut self,
        target: Status,
        error: &str,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), LifecycleTransitionError> {
        if !self.status.can_transition_to(target) {
            return Err(LifecycleTransitionError::IllegalEdge {
                from: self.status,
                to: target,
            });
        }
        if target.requires_error() && error.is_empty() {
            return Err(LifecycleTransitionError::MissingError { to: target });
        }
        let is_retry_edge = self.status.is_retry_source() && target == Status::Ready;
        self.status = target;
        self.timestamps.insert(target, now.unwrap_or_else(Utc::now));
        if is_retry_edge {
            self.retries += 1;
            self.error.clear();
        } else if !error.is_empty() {
            self.error = error.to_owned();
        }
        if target == Status::Ready {
            self.blocked_requires_json = None;
        }
        if matches!(
            target,
            Status::Ready | Status::Done | Status::FailedValidation
        ) {
            self.awaiting_manual_ordinal = None;
        }
        Ok(())
    }

    pub fn transition_to(
        &mut self,
        target: Status,
        error: &str,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), LifecycleTransitionError> {
        self.apply_transition(target, error, now)?;
        self.version += 1;
        Ok(())
    }

    pub fn replace_from(&mut self, persisted: &Lifecycle) {
        self.status = persisted.status;
        self.version = persisted.version;
        self.retries = persisted.retries;
        self.error = persisted.error.clone();
        self.timestamps = persisted.timestamps.clone();
        self.blocked_requires_json = persisted.blocked_requires_json.clone();
        self.awaiting_manual_ordinal = persisted.awaiting_manual_ordinal;
        self.agent_output = persisted.agent_output.clone();
        self.session_id = persisted.session_id.clone();
        self.artifacts_dir = persisted.artifacts_dir.clone();
        self.worker_id = persisted.worker_id.clone();
    }

    pub fn is_retry_eligible(&self, max_retries: u32) -> bool {
        self.status.is_retry_source() && self.retries < max_retries
    }

    pub fn consecutive_limit_refusals(&self) -> usize {
        self.attempts
            .iter()
            .rev()
            .skip_while(|attempt| attempt.ended_at.is_none())
            .take_while(|attempt| {
                attempt.stop_reason == Some(StopReason::ProviderRateLimited)
                    && attempt.output_tokens == 0
            })
            .count()
    }

    pub fn consecutive_failed_runs(&self) -> usize {
        let Some(tail) = self.attempts.last() else {
            return 0;
        };
        if !tail.outcome.is_some_and(Outcome::is_failed) {
            return 0;
        }
        self.attempts
            .iter()
            .rev()
            .take_while(|a| a.run_id == tail.run_id && a.outcome.is_some_and(Outcome::is_failed))
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn edges_match_spec() {
        let spec: &[(Status, &[Status])] = &[
            (Status::Pending, &[Status::Ready, Status::Interrupted]),
            (Status::Ready, &[Status::Running]),
            (
                Status::Running,
                &[
                    Status::Validating,
                    Status::Failed,
                    Status::Interrupted,
                    Status::InternalError,
                ],
            ),
            (
                Status::Validating,
                &[
                    Status::Done,
                    Status::AwaitingApproval,
                    Status::FailedValidation,
                    Status::Interrupted,
                    Status::InternalError,
                ],
            ),
            (
                Status::AwaitingApproval,
                &[Status::Done, Status::FailedValidation],
            ),
            (Status::FailedValidation, &[Status::Ready, Status::Failed]),
            (Status::InternalError, &[Status::Ready, Status::Failed]),
            (Status::Interrupted, &[Status::Ready]),
            (Status::Done, &[]),
            (Status::Failed, &[]),
        ];
        for (from, targets) in spec {
            for to in Status::ALL {
                assert_eq!(
                    from.can_transition_to(to),
                    targets.contains(&to),
                    "{from} -> {to}"
                );
            }
        }
    }

    #[test]
    fn transition_bumps_version_and_records_timestamp() {
        let mut lc = Lifecycle::new("t");
        lc.transition_to(Status::Ready, "", Some(at(10))).unwrap();
        assert_eq!(lc.version, 2);
        assert_eq!(lc.timestamps[&Status::Ready], at(10));
        assert_eq!(
            lc.transition_to(Status::Done, "", None).unwrap_err(),
            LifecycleTransitionError::IllegalEdge {
                from: Status::Ready,
                to: Status::Done
            }
        );
    }

    #[test]
    fn error_required_on_failure_edges() {
        let mut lc = Lifecycle::new("t");
        lc.transition_to(Status::Ready, "", None).unwrap();
        lc.transition_to(Status::Running, "", None).unwrap();
        assert_eq!(
            lc.transition_to(Status::Failed, "", None).unwrap_err(),
            LifecycleTransitionError::MissingError { to: Status::Failed }
        );
        lc.transition_to(Status::InternalError, "boom", None)
            .unwrap();
        assert_eq!(lc.error, "boom");
    }

    #[test]
    fn retry_edge_increments_retries_and_clears() {
        let mut lc = Lifecycle::new("t");
        for (s, e) in [
            (Status::Ready, ""),
            (Status::Running, ""),
            (Status::Validating, ""),
            (Status::FailedValidation, "grader failed"),
        ] {
            lc.transition_to(s, e, None).unwrap();
        }
        lc.blocked_requires_json = Some("[]".into());
        lc.awaiting_manual_ordinal = Some(1);
        assert!(lc.is_retry_eligible(1));
        assert!(!lc.is_retry_eligible(0));
        lc.transition_to(Status::Ready, "", None).unwrap();
        assert_eq!(lc.retries, 1);
        assert_eq!(lc.error, "");
        assert_eq!(lc.blocked_requires_json, None);
        assert_eq!(lc.awaiting_manual_ordinal, None);
    }

    #[test]
    fn interrupted_resume_does_not_consume_budget() {
        let mut lc = Lifecycle::new("t");
        lc.transition_to(Status::Ready, "", None).unwrap();
        lc.transition_to(Status::Running, "", None).unwrap();
        lc.transition_to(Status::Interrupted, "", None).unwrap();
        lc.blocked_requires_json = Some("[{}]".into());
        lc.transition_to(Status::Ready, "", None).unwrap();
        assert_eq!(lc.retries, 0);
        assert_eq!(lc.blocked_requires_json, None);
    }

    #[test]
    fn replace_from_skips_identity_fields() {
        let mut live = Lifecycle::new("t").with_run_id("r1");
        live.task_content_hash = "h1".into();
        let mut persisted = Lifecycle::new("other").with_run_id("r2");
        persisted.status = Status::Interrupted;
        persisted.version = 9;
        persisted.retries = 2;
        persisted.worker_id = "w".into();
        persisted.task_content_hash = "h2".into();
        live.replace_from(&persisted);
        assert_eq!(live.status, Status::Interrupted);
        assert_eq!(live.version, 9);
        assert_eq!(live.retries, 2);
        assert_eq!(live.worker_id, "w");
        assert_eq!(live.run_id, "r1");
        assert_eq!(live.task_id, "t");
        assert_eq!(live.task_content_hash, "h1");
    }

    #[test]
    fn consecutive_failed_runs_groups_by_run_id() {
        let mut lc = Lifecycle::new("t");
        let a = |n, run, outcome| {
            let mut att = Attempt::new(n, at(0), run);
            att.outcome = outcome;
            att
        };
        assert_eq!(lc.consecutive_failed_runs(), 0);
        lc.attempts = vec![
            a(1, "r1", Some(Outcome::ValidationFailed)),
            a(2, "r2", Some(Outcome::AgentError)),
            a(3, "r2", Some(Outcome::InternalError)),
        ];
        assert_eq!(lc.consecutive_failed_runs(), 2);
        lc.attempts.push(a(4, "r2", Some(Outcome::Succeeded)));
        assert_eq!(lc.consecutive_failed_runs(), 0);
        lc.attempts.push(a(5, "r2", Some(Outcome::Cancelled)));
        assert_eq!(lc.consecutive_failed_runs(), 0);
    }

    #[test]
    fn terminal_statuses_are_exactly_the_ones_without_outgoing_edges() {
        for s in Status::ALL {
            assert_eq!(s.is_terminal(), s.valid_targets().is_empty(), "{s}");
        }
        assert!(Status::Done.is_terminal());
        assert!(Status::Failed.is_terminal());
    }

    #[test]
    fn a_rejected_transition_leaves_the_lifecycle_untouched() {
        let mut lc = Lifecycle::new("t");
        lc.transition_to(Status::Ready, "", Some(at(1))).unwrap();
        let before = lc.clone();
        assert!(lc.transition_to(Status::Done, "", Some(at(2))).is_err());
        assert!(lc.transition_to(Status::Failed, "x", Some(at(3))).is_err());
        lc.transition_to(Status::Running, "", Some(at(4))).unwrap();
        let running = lc.clone();
        assert!(lc.transition_to(Status::Failed, "", Some(at(5))).is_err());
        assert_eq!(lc, running);
        assert_eq!(before.version + 1, running.version);
    }

    #[test]
    fn an_edge_without_an_error_keeps_the_current_error() {
        let mut lc = Lifecycle::new("t");
        for s in [Status::Ready, Status::Running, Status::Validating] {
            lc.transition_to(s, "", None).unwrap();
        }
        lc.transition_to(Status::Interrupted, "rubric r0 failed", None)
            .unwrap();
        assert_eq!(lc.error, "rubric r0 failed");
        lc.transition_to(Status::Ready, "", None).unwrap();
        assert_eq!(lc.error, "rubric r0 failed");
        assert_eq!(lc.retries, 0);
        lc.transition_to(Status::Running, "", None).unwrap();
        assert_eq!(lc.error, "rubric r0 failed");
    }

    #[test]
    fn replace_from_copies_every_mutable_field() {
        let mut live = Lifecycle::new("t").with_run_id("r1");
        let mut persisted = Lifecycle::new("t").with_run_id("r1");
        persisted.status = Status::AwaitingApproval;
        persisted.version = 7;
        persisted.retries = 1;
        persisted.error = "e".into();
        persisted.timestamps.insert(Status::Ready, at(5));
        persisted.blocked_requires_json = Some("[]".into());
        persisted.awaiting_manual_ordinal = Some(2);
        persisted.agent_output = "out".into();
        persisted.session_id = "sess".into();
        persisted.artifacts_dir = "/a".into();
        persisted.worker_id = "w".into();
        live.replace_from(&persisted);
        assert_eq!(live, persisted);
    }

    #[test]
    fn only_retry_source_statuses_are_retry_eligible() {
        for s in Status::ALL {
            let mut lc = Lifecycle::new("t");
            lc.status = s;
            assert_eq!(lc.is_retry_eligible(3), s.is_retry_source(), "{s}");
        }
    }

    #[test]
    fn status_strings_round_trip() {
        for s in Status::ALL {
            assert_eq!(s.as_str().parse::<Status>().unwrap(), s);
            let json = serde_json::to_string(&s).unwrap();
            assert_eq!(json, format!("\"{}\"", s.as_str()));
        }
        for o in Outcome::ALL {
            assert_eq!(o.as_str().parse::<Outcome>().unwrap(), o);
        }
    }

    #[test]
    fn stop_reason_kind_matches_the_serialized_tag() {
        let reasons = [
            StopReason::Verified,
            StopReason::ChecksFailed { check: "c".into() },
            StopReason::JudgeFailed { check: "j".into() },
            StopReason::AgentGaveUp,
            StopReason::AgentClaimedAlreadyDone,
            StopReason::TransientExhausted,
            StopReason::ProviderRateLimited,
            StopReason::DeadlineExceeded,
            StopReason::Hang,
            StopReason::ProtocolFailure,
            StopReason::DidNotConverge,
            StopReason::OperatorInterrupted,
            StopReason::WorkerInterrupted,
            StopReason::LandingBlocked { reason: "r".into() },
            StopReason::BudgetExceeded,
            StopReason::Crash,
        ];
        for reason in reasons {
            let value = serde_json::to_value(&reason).unwrap();
            assert_eq!(value["kind"], reason.kind(), "{reason}");
            let back: StopReason = serde_json::from_value(value).unwrap();
            assert_eq!(back, reason);
        }
        assert_eq!(
            serde_json::to_value(StopReason::JudgeFailed { check: "j".into() }).unwrap(),
            serde_json::json!({"kind": "judge_failed", "check": "j"})
        );
        assert_eq!(
            StopReason::ChecksFailed {
                check: "unit".into()
            }
            .to_string(),
            "checks_failed{unit}"
        );
        assert!(serde_json::from_value::<StopReason>(serde_json::json!({"kind": "nope"})).is_err());
    }

    #[test]
    fn stop_reason_absent_is_omitted_from_attempt_json_and_defaults_on_read() {
        let attempt = Attempt::new(1, at(0), "run-1");
        let value = serde_json::to_value(&attempt).unwrap();
        assert!(value.get("stop_reason").is_none());
        let back: Attempt = serde_json::from_value(value).unwrap();
        assert_eq!(back.stop_reason, None);

        let mut stopped = attempt.clone();
        stopped.stop_reason = Some(StopReason::OperatorInterrupted);
        let value = serde_json::to_value(&stopped).unwrap();
        assert_eq!(
            value["stop_reason"],
            serde_json::json!({"kind": "operator_interrupted"})
        );
        assert_eq!(serde_json::from_value::<Attempt>(value).unwrap(), stopped);
    }
}
