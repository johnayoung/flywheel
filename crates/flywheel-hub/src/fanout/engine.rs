use super::facts::TreeState;
use super::{FanoutView, GraderRunner, GradingControl};
use crate::agent::SessionKind;
use crate::hub::{Hub, HubError, SessionView};
use crate::review::{ActionReport, Plan, Tools};
use crate::state::{SessionState, StateError};
use crate::transcript::PasteOutcome;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use super::{
    CandidateView, MAX_FANOUTS, Promotion, default_name, finished_payload, hidden_error,
    pin_graders, pins_broken, sent_prompt, unique_name,
};

mod actions;
mod create;
mod grading;
mod views;

const IDLE_WAIT: Duration = Duration::from_secs(1);
const TREE_CACHE: Duration = Duration::from_secs(2);
const LIST_TREE_CACHE: Duration = Duration::from_secs(30);

pub struct Fanouts {
    hub: Weak<Hub>,
    runner: Option<Arc<dyn GraderRunner>>,
    tools: Tools,
    control: Arc<GradingControl>,
    inner: Mutex<Inner>,
    wake: Condvar,
}

impl std::fmt::Debug for Fanouts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fanouts")
            .field("runner", &self.runner.as_ref().map(|r| r.name()))
            .finish_non_exhaustive()
    }
}

type Job = (String, String);

#[derive(Default)]
struct Inner {
    queue: VecDeque<Job>,
    spells: HashMap<String, u64>,
    again: HashSet<String>,
    trees: HashMap<PathBuf, (Instant, Result<TreeState, String>)>,
    retiring: HashSet<String>,
    announced: HashMap<String, Vec<(String, u32)>>,
}

enum JobEnd {
    Graded,
    Cancelled,
    Dropped,
}

#[derive(Debug, Clone, Serialize)]
pub struct FixPlan {
    pub candidate: String,
    pub session_id: String,
    pub session: String,
    pub prompt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste: Option<PasteOutcome>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PickPlan {
    pub fanout: String,
    pub candidate: String,
    pub session_id: String,
    pub refusal: Option<String>,
    pub needs_rebase: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge: Option<Plan>,
    pub losers: Vec<CleanupItem>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PickReport {
    pub merge: ActionReport,
    pub fanout: FanoutView,
    pub losers: Vec<CleanupItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RebaseReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebase: Option<ActionReport>,
    pub fanout: FanoutView,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CleanupRequest {
    #[serde(default)]
    pub candidates: Option<Vec<String>>,
    #[serde(default = "super::default_true")]
    pub remove_worktrees: bool,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupItem {
    pub candidate: String,
    pub session: Option<String>,
    pub path: PathBuf,
    pub branch: String,
    pub action: &'static str,
    pub done: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_deleted: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CleanupReport {
    pub items: Vec<CleanupItem>,
    pub fanout: FanoutView,
}

fn invalid(message: impl Into<String>) -> HubError {
    StateError::Invalid(message.into()).into()
}

fn conflict(message: impl Into<String>) -> HubError {
    StateError::Conflict(message.into()).into()
}

fn session_state(state: &SessionState) -> &'static str {
    match state {
        SessionState::Running => "running",
        SessionState::Exited { .. } => "exited",
        SessionState::Stopped { .. } => "stopped",
    }
}

impl Fanouts {
    pub fn new(hub: &Arc<Hub>, runner: Option<Arc<dyn GraderRunner>>, tools: Tools) -> Arc<Self> {
        Arc::new(Self {
            hub: Arc::downgrade(hub),
            runner,
            tools,
            control: Arc::clone(hub.grading()),
            inner: Mutex::new(Inner::default()),
            wake: Condvar::new(),
        })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hub(&self) -> Result<Arc<Hub>, HubError> {
        self.hub
            .upgrade()
            .ok_or_else(|| HubError::Internal("the hub is shutting down".into()))
    }

    pub fn promotion_refusal(&self, fanout: &super::Fanout) -> Option<String> {
        let winner = fanout.winner.as_ref()?;
        if !super::facts::on_branch(&self.tools, &fanout.repo, &winner.head, &winner.base) {
            return None;
        }
        Some(format!(
            "{label} was picked: its commit {sha} is on {base} already, so a flywheel task for \
             this work has nothing left to do (its worker stops: the work is already on the \
             base). Promote a fan-out instead of picking it (--reference a passing candidate) \
             to land the work through `fw worker`",
            label = winner.label,
            sha = short_sha(&winner.head),
            base = winner.base,
        ))
    }

    pub fn runner_name(&self) -> Option<String> {
        self.runner.as_ref().map(|r| r.name())
    }
}

fn short_sha(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
}

fn planned_merge(plan: &Plan) -> Option<&str> {
    plan.commands
        .iter()
        .find(|c| c.args.first().is_some_and(|a| a == "merge"))
        .and_then(|c| c.args.last())
        .map(String::as_str)
        .filter(|sha| !sha.is_empty() && !sha.starts_with('-'))
}

fn session_map(hub: &Hub) -> HashMap<String, SessionView> {
    hub.sessions(None)
        .into_iter()
        .filter(|v| v.record.kind != SessionKind::Shell)
        .map(|v| (v.record.id.clone(), v))
        .collect()
}
