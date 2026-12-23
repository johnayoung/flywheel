use crate::policy::Skills;
use flywheel_core::agents_invoke::InvokeFn;
use flywheel_core::harness::ShutdownSignal;
use flywheel_core::harness::{HarnessConfig, HarnessError, HarnessOutcome, SharedSink};
use flywheel_core::invoker_client::Clock;
use flywheel_core::lifecycle::Lifecycle;
use flywheel_core::store::{HarnessStore, StoreConflictError, StoreError};
use flywheel_core::task::Task;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use crate::sources::LogSink;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunMode {
    Fresh,
    Resume,
}

impl RunMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            RunMode::Fresh => "fresh",
            RunMode::Resume => "resume",
        }
    }
}

impl fmt::Display for RunMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentPrimitives {
    pub agent_id: Option<String>,
    pub agent_transport: Option<String>,
    pub permission_mode: String,
    pub skills: Skills,
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,
    pub setting_sources: Option<Vec<String>>,
    pub mcp_servers: Vec<String>,
    pub mcp_strict: bool,
    pub exec_enabled: bool,
    pub exec_auto_allow: bool,
    pub agent_env: BTreeMap<String, String>,
    pub grader_env: Option<BTreeMap<String, String>>,
    pub credential: Option<flywheel_core::agents_invoke::AgentCredential>,
    pub append_system_prompt: Option<String>,
    pub effort: Option<String>,
    pub harness: Option<String>,
    pub commit_branch: Option<String>,
}

#[derive(Clone)]
pub struct RunTaskRequest {
    pub task: Task,
    pub lifecycle: Lifecycle,
    pub mode: RunMode,
    pub store: Arc<dyn HarnessStore>,
    pub sandbox: PathBuf,
    pub agent: AgentPrimitives,
    pub invoke: Option<InvokeFn>,
    pub config: HarnessConfig,
    pub model: Option<String>,
    pub max_turns: u32,
    pub max_retries: u32,
    pub worker_id: String,
    pub source_ref: String,
    pub telemetry_root: Option<PathBuf>,
    pub sink: Option<SharedSink>,
    pub now: Clock,
    pub shutdown: Option<ShutdownSignal>,
    pub log: Option<LogSink>,
}

impl fmt::Debug for RunTaskRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunTaskRequest")
            .field("task_id", &self.task.id)
            .field("run_id", &self.lifecycle.run_id)
            .field("mode", &self.mode)
            .field("sandbox", &self.sandbox)
            .field("agent", &self.agent)
            .field("invoke", &self.invoke.is_some())
            .field("model", &self.model)
            .field("max_turns", &self.max_turns)
            .field("max_retries", &self.max_retries)
            .field("worker_id", &self.worker_id)
            .field("source_ref", &self.source_ref)
            .field("telemetry_root", &self.telemetry_root)
            .finish_non_exhaustive()
    }
}

impl RunTaskRequest {
    pub fn run_id(&self) -> &str {
        &self.lifecycle.run_id
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunTaskError {
    #[error("operator interrupted the run")]
    Interrupted,
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Harness(HarnessError),
    #[error("{0}")]
    Other(String),
}

impl From<HarnessError> for RunTaskError {
    fn from(err: HarnessError) -> Self {
        match err {
            HarnessError::Interrupted => RunTaskError::Interrupted,
            HarnessError::Store(err) => RunTaskError::Store(err),
            other => RunTaskError::Harness(other),
        }
    }
}

impl RunTaskError {
    pub fn is_optimistic_concurrency(&self) -> bool {
        let store_err = match self {
            RunTaskError::Store(err) => err,
            RunTaskError::Harness(HarnessError::Store(err)) => err,
            RunTaskError::Harness(HarnessError::CommandGrader(
                flywheel_core::grader_command::CommandGraderError::Store(err),
            )) => err,
            _ => return false,
        };
        matches!(
            store_err,
            StoreError::Conflict(StoreConflictError::OptimisticConcurrency { .. })
        )
    }
}

pub type RunTaskFuture = Pin<Box<dyn Future<Output = Result<HarnessOutcome, RunTaskError>> + Send>>;

pub trait RunTask: Send + Sync {
    fn run(&self, request: RunTaskRequest) -> RunTaskFuture;
}

impl<F> RunTask for F
where
    F: Fn(RunTaskRequest) -> RunTaskFuture + Send + Sync,
{
    fn run(&self, request: RunTaskRequest) -> RunTaskFuture {
        self(request)
    }
}

pub type SharedRunTask = Arc<dyn RunTask>;
