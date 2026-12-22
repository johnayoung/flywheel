mod authoring;
mod scoring;
mod single_session;

pub use authoring::{
    AuthoringResult, COMMIT_BEFORE_DONE_CONSTRAINT, DEFAULT_AUTHORING_MAX_TURNS, DroppedFinding,
    EmittedTask, GRADER_SOURCE_HELD_OUT, GRADER_SOURCE_REPO_COMMAND, GraderSource, author_finding,
    author_finding_with, author_findings, authoring_prompt,
};
pub use scoring::{
    Finding, INTERRUPT_BASE, PREEMPTIVE_MAX_TIER, ScoreBreakdown, ScoreWeights, ScoredFinding,
    Tier, W_EFFORT, W_IMPORTANCE, W_TIER, W_UNBLOCK, W_URGENCY, default_weights, recompute_final,
    score_finding, select_findings, sequence_findings, tier_description, tier_weight,
};
pub use single_session::{
    AgentsSingleSessionRunner, COLLECT_SOURCE_AGGREGATED, COLLECT_SOURCE_ERROR,
    COLLECT_SOURCE_MIXED, COLLECT_SOURCE_TOOL_RESULT, CollectSource,
    DEFAULT_DISCOVERY_SUBAGENT_EFFORT, DEFAULT_DISCOVERY_SUBAGENT_MAX_TURNS, DiscoveryCollection,
    DiscoveryEffort, SUBAGENT_READONLY_TOOLS, SUBAGENT_TOOL_NAMES, SingleSessionOptions,
    TierAgentDefinition, build_single_session_configuration, build_single_session_runner,
    build_tier_agents, build_tier_agents_for, collect_tier_verdicts, collect_tier_verdicts_for,
    direct_prompt_for, dispatches_subagents, orchestrator_prompt, orchestrator_prompt_for,
    run_single_session_discovery, single_session_allowed_tools, tier_agent_key,
};

use crate::autopilot_context::{
    DiscoveryCache, DiscoveryCacheEntry, DiscoveryCacheStatus, RepoInventory, RepoState,
    TierPrefilterSkip, build_repo_digest, prompt_with_digest, sha256_hex, structural_prefilter,
};
use crate::claims::{ClaimStore, ClaimStoreError, STOP_NO_OP_CYCLE};
use crate::policy::{
    DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY, DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS,
    DEFAULT_AUTOPILOT_LANDING, DEFAULT_AUTOPILOT_TARGET_DEPTH,
};
use crate::sources::{
    DirectoryWorkSource, WorkSource, WorkSourceError, load_active_tasks, task_id_defined,
};
use crate::surface_lint::conflict_key_for_path;
use chrono::{DateTime, Utc};
use flywheel_agents::hosts::DEFAULT_KILL_GRACE;
use flywheel_agents::{
    AgentConfiguration, AgentError, AgentRuntime, ExecutionHost, PermissionPolicy,
};
use flywheel_core::agents_invoke::{AgentCredential, ColdSession, ColdSessionError};
use flywheel_core::deadline::{DeadlineExceeded, run_with_deadline};
use flywheel_core::deadline_config::{
    DEFAULT_AUTOPILOT_AGENT_SECONDS, DeadlineClass, DeadlineConfig,
};
use flywheel_core::invoker::IterationResult;
use flywheel_core::lifecycle::Status;
use flywheel_core::loaders::serialize_task;
use flywheel_core::store::{LifecycleFilter, LifecycleStore};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierVerdict {
    pub tier: Tier,
    pub relevant: bool,
    pub reason: String,
    #[serde(default)]
    pub findings: Vec<Finding>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub errored: bool,
}

impl TierVerdict {
    pub(crate) fn not_relevant(tier: Tier, reason: impl Into<String>) -> Self {
        Self {
            tier,
            relevant: false,
            reason: reason.into(),
            findings: Vec::new(),
            errored: false,
        }
    }

    fn errored(tier: Tier, reason: impl Into<String>) -> Self {
        Self {
            errored: true,
            ..Self::not_relevant(tier, reason)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvokeError {
    #[error("DeadlineExceeded: {0}")]
    DeadlineExceeded(DeadlineExceeded),
    #[error("AgentError: {0}")]
    Start(AgentError),
    #[error("AgentRunFailure: {error_type}: {message}")]
    Run {
        error_type: String,
        message: String,
        exit_code: Option<i32>,
        stderr: Option<String>,
    },
    #[error("{0}")]
    Other(String),
}

impl From<DeadlineExceeded> for InvokeError {
    fn from(err: DeadlineExceeded) -> Self {
        InvokeError::DeadlineExceeded(err)
    }
}

impl From<AgentError> for InvokeError {
    fn from(err: AgentError) -> Self {
        InvokeError::Start(err)
    }
}

impl From<ColdSessionError> for InvokeError {
    fn from(err: ColdSessionError) -> Self {
        match err {
            ColdSessionError::Start(err) => InvokeError::Start(err),
            ColdSessionError::Run {
                error_type,
                message,
                exit_code,
                stderr,
            } => InvokeError::Run {
                error_type,
                message,
                exit_code,
                stderr,
            },
        }
    }
}

impl From<String> for InvokeError {
    fn from(message: String) -> Self {
        InvokeError::Other(message)
    }
}

impl From<&str> for InvokeError {
    fn from(message: &str) -> Self {
        InvokeError::Other(message.to_owned())
    }
}

pub type AutopilotInvokeFuture<'a> =
    Pin<Box<dyn Future<Output = Result<String, InvokeError>> + Send + 'a>>;

pub trait AutopilotInvoker: Send + Sync {
    fn invoke<'a>(&'a self, prompt: &'a str) -> AutopilotInvokeFuture<'a>;
}

impl<F, Fut> AutopilotInvoker for F
where
    F: Fn(String) -> Fut + Send + Sync,
    Fut: Future<Output = Result<String, InvokeError>> + Send + 'static,
{
    fn invoke<'a>(&'a self, prompt: &'a str) -> AutopilotInvokeFuture<'a> {
        Box::pin(self(prompt.to_owned()))
    }
}

pub type SessionFuture<'a> =
    Pin<Box<dyn Future<Output = Result<IterationResult, InvokeError>> + Send + 'a>>;

pub trait DiscoverySessionRunner: Send + Sync {
    fn run<'a>(&'a self, prompt: &'a str) -> SessionFuture<'a>;
}

impl<F, Fut> DiscoverySessionRunner for F
where
    F: Fn(String) -> Fut + Send + Sync,
    Fut: Future<Output = Result<IterationResult, InvokeError>> + Send + 'static,
{
    fn run<'a>(&'a self, prompt: &'a str) -> SessionFuture<'a> {
        Box::pin(self(prompt.to_owned()))
    }
}

async fn bounded<F: Future>(
    future: F,
    deadline_seconds: Option<f64>,
) -> Result<F::Output, DeadlineExceeded> {
    match deadline_seconds {
        None => Ok(future.await),
        Some(seconds) => {
            let ceiling = Duration::from_secs_f64(seconds.max(0.0));
            run_with_deadline(future, ceiling).await
        }
    }
}

const RUNTIME_TIMEOUT: &str = "timeout";

const AGENT_TEARDOWN_SLACK: Duration = DEFAULT_KILL_GRACE.saturating_mul(2);

async fn agent_deadline<F, T>(
    call: F,
    deadline_seconds: Option<f64>,
    timed_out: impl FnOnce(&T) -> bool,
) -> Result<T, DeadlineExceeded>
where
    F: Future<Output = T>,
{
    let started = tokio::time::Instant::now();
    let backstop =
        deadline_seconds.map(|seconds| seconds.max(0.0) + AGENT_TEARDOWN_SLACK.as_secs_f64());
    let output = bounded(call, backstop)
        .await
        .map_err(|exceeded| DeadlineExceeded {
            ceiling: Duration::from_secs_f64(deadline_seconds.unwrap_or_default().max(0.0)),
            elapsed: exceeded.elapsed,
        })?;
    match deadline_seconds {
        Some(seconds) if timed_out(&output) => Err(DeadlineExceeded {
            ceiling: Duration::from_secs_f64(seconds.max(0.0)),
            elapsed: started.elapsed(),
        }),
        _ => Ok(output),
    }
}

pub const DEFAULT_DISCOVERY_MAX_TURNS: u32 = 60;

pub const DEFAULT_AGENT_ID: &str = "claude-code";

#[derive(Debug, Clone, PartialEq)]
pub struct RepoInvokerOptions {
    pub agent_id: String,
    pub agent_transport: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub max_turns: u32,
    pub deadline_seconds: Option<f64>,
    pub command_override: Option<Vec<String>>,
    pub credential: Option<AgentCredential>,
}

impl Default for RepoInvokerOptions {
    fn default() -> Self {
        Self {
            agent_id: DEFAULT_AGENT_ID.to_owned(),
            agent_transport: None,
            model: None,
            effort: None,
            max_turns: DEFAULT_DISCOVERY_MAX_TURNS,
            deadline_seconds: Some(DEFAULT_AUTOPILOT_AGENT_SECONDS),
            command_override: None,
            credential: None,
        }
    }
}

impl RepoInvokerOptions {
    pub fn from_policy(agent_id: Option<&str>, agent_transport: Option<&str>) -> Self {
        Self {
            agent_id: agent_id.unwrap_or(DEFAULT_AGENT_ID).to_owned(),
            agent_transport: agent_transport.map(str::to_owned),
            ..Self::default()
        }
    }
}

fn repo_invoker_configuration(options: &RepoInvokerOptions) -> AgentConfiguration {
    let mut configuration = AgentConfiguration::new(options.agent_id.as_str());
    configuration.model_id = options.model.clone();
    configuration.reasoning_id = options.effort.clone();
    configuration.max_turns = Some(options.max_turns);
    configuration.permission_policy = PermissionPolicy::Auto;
    configuration.command_override = options.command_override.clone();
    if let Some(transport) = &options.agent_transport {
        configuration
            .adapter_options
            .insert("transport".into(), json!(transport));
    }
    configuration
}

pub struct AgentsRepoInvoker {
    session: ColdSession,
    repo_root: PathBuf,
    deadline_seconds: Option<f64>,
}

impl fmt::Debug for AgentsRepoInvoker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentsRepoInvoker")
            .field("session", &self.session)
            .field("repo_root", &self.repo_root)
            .field("deadline_seconds", &self.deadline_seconds)
            .finish()
    }
}

impl AgentsRepoInvoker {
    pub fn with_runtime(mut self, runtime: Arc<AgentRuntime>) -> Self {
        self.session = self.session.with_runtime(runtime);
        self
    }

    pub fn with_host(mut self, host: Arc<dyn ExecutionHost>) -> Self {
        self.session = self.session.with_host(host);
        self
    }

    pub fn configuration(&self) -> &AgentConfiguration {
        self.session.configuration()
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn deadline_seconds(&self) -> Option<f64> {
        self.deadline_seconds
    }
}

impl AutopilotInvoker for AgentsRepoInvoker {
    fn invoke<'a>(&'a self, prompt: &'a str) -> AutopilotInvokeFuture<'a> {
        Box::pin(async move {
            let output = agent_deadline(
                self.session.run(prompt, &self.repo_root, None),
                self.deadline_seconds,
                |outcome| {
                    matches!(
                        outcome,
                        Err(ColdSessionError::Run { error_type, .. }) if error_type == RUNTIME_TIMEOUT
                    )
                },
            )
            .await??;
            Ok(output.text)
        })
    }
}

pub fn build_repo_invoker(
    repo_root: impl Into<PathBuf>,
    options: RepoInvokerOptions,
) -> AgentsRepoInvoker {
    AgentsRepoInvoker {
        session: ColdSession::with_configuration(repo_invoker_configuration(&options))
            .with_timeout_seconds(options.deadline_seconds)
            .with_credential(options.credential),
        repo_root: repo_root.into(),
        deadline_seconds: options.deadline_seconds,
    }
}

pub fn tier_prompt(tier: Tier, repo_root: &Path) -> String {
    let (name, description) = tier_description(tier);
    format!(
        "You are the relevance agent for autopilot TIER: {} ({name}).\n\n\
         Tier remit: {description}\n\n\
         Read the repository at {} and decide whether THIS tier is relevant to THIS \
         codebase. Relevance is per-codebase: e.g. \"production down\" is meaningless \
         for a pure library. If the tier does not apply, say so -- do not invent work \
         to fill it.\n\n\
         If the tier is relevant, surface zero or more concrete findings, each backed \
         by evidence you actually observed in the repo. For each finding estimate, on \
         a 0-10 scale: urgency (how fast cost grows if untouched), importance \
         (value/risk-reduction if done), blocks (how many other efforts it unblocks), \
         effort (cost to do). Set ready=true when the work can start now.\n\n\
         Respond with exactly one fenced JSON block:\n\
         ```json\n\
         {{\n\
         \x20 \"relevant\": true,\n\
         \x20 \"reason\": \"one sentence on why this tier does or does not apply\",\n\
         \x20 \"findings\": [\n\
         \x20   {{\"id\": \"short-slug\", \"title\": \"...\", \"detail\": \"...\", \
         \"evidence\": [\"path:line or observation\"], \"urgency\": 0, \"importance\": 0, \
         \"blocks\": 0, \"effort\": 0, \"ready\": true}}\n\
         \x20 ]\n\
         }}\n\
         ```\n\
         A not-relevant verdict carries relevant=false, a reason, and an empty findings \
         list.",
        tier.value(),
        repo_root.display(),
    )
}

pub fn extract_json_object(text: &str) -> Result<Map<String, Value>, String> {
    const FENCE: &str = "```json";
    if let Some(start) = text.find(FENCE) {
        let body_start = start + FENCE.len();
        if let Some(end) = text[body_start..].find("```") {
            let candidate = text[body_start..body_start + end].trim();
            let data: Value = serde_json::from_str(candidate).map_err(|e| e.to_string())?;
            return match data {
                Value::Object(map) => Ok(map),
                _ => Err("fenced JSON is not an object".to_owned()),
            };
        }
    }
    let first = text.find('{');
    let last = text.rfind('}');
    let (Some(first), Some(last)) = (first, last) else {
        return Err("no JSON object found in agent response".to_owned());
    };
    if last <= first {
        return Err("no JSON object found in agent response".to_owned());
    }
    let data: Value = serde_json::from_str(&text[first..=last]).map_err(|e| e.to_string())?;
    match data {
        Value::Object(map) => Ok(map),
        _ => Err("response JSON is not an object".to_owned()),
    }
}

fn coerce_axis(value: Option<&Value>) -> u32 {
    match value {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                u32::try_from(i.max(0)).unwrap_or(u32::MAX)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f > 0.0 {
                    u32::try_from(f.trunc() as i64).unwrap_or(u32::MAX)
                } else {
                    0
                }
            } else {
                0
            }
        }
        _ => 0,
    }
}

fn non_blank_str<'m>(map: &'m Map<String, Value>, key: &str) -> Option<&'m str> {
    map.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn trimmed_str(map: &Map<String, Value>, key: &str) -> Option<String> {
    non_blank_str(map, key).map(|s| s.trim().to_owned())
}

fn parse_findings(tier: Tier, raw: Option<&Value>) -> Vec<Finding> {
    let Some(Value::Array(entries)) = raw else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        let Value::Object(entry) = entry else {
            continue;
        };
        let Some(title) = trimmed_str(entry, "title") else {
            continue;
        };
        let slug = non_blank_str(entry, "id")
            .map(str::to_owned)
            .unwrap_or_else(|| idx.to_string());
        let evidence = match entry.get("evidence") {
            Some(Value::Array(items)) => items.iter().map(value_as_text).collect(),
            _ => Vec::new(),
        };
        findings.push(Finding {
            id: format!("t{}-{slug}", tier.value()),
            tier,
            title,
            detail: entry
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            evidence,
            urgency: coerce_axis(entry.get("urgency")),
            importance: coerce_axis(entry.get("importance")),
            blocks: coerce_axis(entry.get("blocks")),
            effort: coerce_axis(entry.get("effort")),
            ready: entry.get("ready").and_then(Value::as_bool).unwrap_or(true),
        });
    }
    findings
}

fn value_as_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn parse_tier_verdict(tier: Tier, text: &str) -> TierVerdict {
    match extract_json_object(text) {
        Ok(data) => verdict_from_data(tier, &data),
        Err(err) => TierVerdict::errored(tier, format!("unparseable discovery response: {err}")),
    }
}

fn verdict_from_data(tier: Tier, data: &Map<String, Value>) -> TierVerdict {
    let relevant = data.get("relevant").is_some_and(json_truthy);
    let reason = trimmed_str(data, "reason");
    if !relevant {
        return TierVerdict::not_relevant(
            tier,
            reason.unwrap_or_else(|| "tier judged not relevant to this codebase".to_owned()),
        );
    }
    TierVerdict {
        tier,
        relevant: true,
        reason: reason.unwrap_or_else(|| "tier judged relevant to this codebase".to_owned()),
        findings: parse_findings(tier, data.get("findings")),
        errored: false,
    }
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub async fn discover_tier_with(
    tier: Tier,
    repo_root: &Path,
    digest: Option<&str>,
    invoker: &dyn AutopilotInvoker,
) -> TierVerdict {
    let prompt = prompt_with_digest(tier_prompt(tier, repo_root), digest);
    match invoker.invoke(&prompt).await {
        Ok(text) => parse_tier_verdict(tier, &text),
        Err(err) => TierVerdict::errored(tier, format!("discovery agent error: {err}")),
    }
}

async fn join_all<F: Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut pending: Vec<Option<Pin<Box<F>>>> =
        futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    let mut outputs: Vec<Option<F::Output>> = (0..pending.len()).map(|_| None).collect();
    std::future::poll_fn(|cx: &mut TaskContext<'_>| {
        let mut all_done = true;
        for (slot, output) in pending.iter_mut().zip(outputs.iter_mut()) {
            if let Some(future) = slot.as_mut() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => {
                        *output = Some(value);
                        *slot = None;
                    }
                    Poll::Pending => all_done = false,
                }
            }
        }
        if all_done {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    outputs
        .into_iter()
        .map(|o| o.expect("joined future produced output"))
        .collect()
}

pub enum DiscoveryDriver<'a> {
    PerTier(&'a dyn AutopilotInvoker),
    SingleSession(&'a dyn DiscoverySessionRunner),
    Production(Box<SingleSessionOptions>),
}

pub async fn run_discovery(
    repo_root: &Path,
    driver: DiscoveryDriver<'_>,
) -> Result<Vec<TierVerdict>, InvokeError> {
    run_discovery_for(repo_root, driver, &Tier::ALL, None).await
}

pub async fn run_discovery_for(
    repo_root: &Path,
    driver: DiscoveryDriver<'_>,
    tiers: &[Tier],
    digest: Option<&str>,
) -> Result<Vec<TierVerdict>, InvokeError> {
    let tiers: Vec<Tier> = Tier::ALL
        .into_iter()
        .filter(|tier| tiers.contains(tier))
        .collect();
    if tiers.is_empty() {
        return Ok(Vec::new());
    }
    match driver {
        DiscoveryDriver::PerTier(invoker) => Ok(join_all(
            tiers
                .iter()
                .map(|tier| discover_tier_with(*tier, repo_root, digest, invoker))
                .collect(),
        )
        .await),
        DiscoveryDriver::SingleSession(runner) => {
            let options = SingleSessionOptions {
                tiers,
                digest: digest.map(str::to_owned),
                ..SingleSessionOptions::default()
            };
            run_single_session_discovery(repo_root, Some(runner), &options).await
        }
        DiscoveryDriver::Production(options) => {
            let options = SingleSessionOptions {
                tiers,
                digest: digest.map(str::to_owned),
                ..*options
            };
            run_single_session_discovery(repo_root, None, &options).await
        }
    }
}

pub const DEFAULT_TARGET_DEPTH: i64 = DEFAULT_AUTOPILOT_TARGET_DEPTH;
pub const DEFAULT_LANDING: &str = DEFAULT_AUTOPILOT_LANDING;
pub const AUTOPILOT_PHASE: &str = "autopilot";

#[derive(Debug, Clone, PartialEq)]
pub struct AutopilotPassResult {
    pub emitted_paths: Vec<PathBuf>,
    pub emitted: Vec<EmittedTask>,
    pub dropped: Vec<DroppedFinding>,
    pub queue_depth_before: usize,
    pub target_depth: i64,
    pub relevant_tiers: Vec<Tier>,
    pub not_relevant_tiers: Vec<Tier>,
    pub landing: String,
    pub reason: String,
    pub prefiltered: Vec<TierPrefilterSkip>,
    pub discovery_cache: DiscoveryCacheStatus,
    pub already_authored: Vec<String>,
    pub notes: Vec<String>,
}

impl Default for AutopilotPassResult {
    fn default() -> Self {
        Self {
            emitted_paths: Vec::new(),
            emitted: Vec::new(),
            dropped: Vec::new(),
            queue_depth_before: 0,
            target_depth: 0,
            relevant_tiers: Vec::new(),
            not_relevant_tiers: Vec::new(),
            landing: DEFAULT_LANDING.to_owned(),
            reason: String::new(),
            prefiltered: Vec::new(),
            discovery_cache: DiscoveryCacheStatus::NotConsulted,
            already_authored: Vec::new(),
            notes: Vec::new(),
        }
    }
}

impl AutopilotPassResult {
    pub fn emitted_count(&self) -> usize {
        self.emitted_paths.len()
    }
}

pub fn conflict_keys_for(emitted: &EmittedTask) -> Vec<String> {
    let mut keys = BTreeSet::new();
    if let Some(key) = conflict_key_for_path(&emitted.grader_target) {
        keys.insert(key);
    }
    for created in &emitted.creates_files {
        if let Some(key) = conflict_key_for_path(created) {
            keys.insert(key);
        }
    }
    keys.into_iter().collect()
}

pub fn emitted_task_file(emitted: &EmittedTask, breakdown: &ScoreBreakdown) -> Value {
    let mut body = match serialize_task(&emitted.task) {
        Value::Object(map) => map,
        other => {
            let mut map = Map::new();
            map.insert("task".into(), other);
            map
        }
    };
    body.insert(
        "priority".into(),
        json!(breakdown.final_score.round() as i64),
    );
    if !emitted.prerequisites.is_empty() {
        body.insert("prerequisites".into(), json!(emitted.prerequisites));
    }
    let conflict_keys = conflict_keys_for(emitted);
    if !conflict_keys.is_empty() {
        body.insert("conflict_keys".into(), json!(conflict_keys));
    }
    body.insert(
        "autopilot".into(),
        json!({
            "finding_id": emitted.finding.id,
            "tier": breakdown.tier.value(),
            "tier_weight": breakdown.tier_weight,
            "urgency": breakdown.urgency,
            "importance": breakdown.importance,
            "blocks": breakdown.blocks,
            "effort": breakdown.effort,
            "final": breakdown.final_score,
            "preemptive": breakdown.preemptive,
            "authoritative_grader": emitted.authoritative_grader,
            "grader_source": emitted.grader_source.as_str(),
            "grader_target": emitted.grader_target,
            "assumptions": emitted.assumptions,
        }),
    );
    Value::Object(body)
}

pub fn emit_emitted_task(
    emitted: &EmittedTask,
    breakdown: &ScoreBreakdown,
    tasks_dir: &Path,
    phase: &str,
) -> std::io::Result<Option<PathBuf>> {
    if task_id_defined(tasks_dir, &emitted.task.id).map_err(std::io::Error::other)? {
        return Ok(None);
    }
    let phase_dir = tasks_dir.join("active").join(phase);
    std::fs::create_dir_all(&phase_dir)?;
    let target = phase_dir.join(format!("{}.json", emitted.task.id));
    if target.exists() {
        return Ok(None);
    }
    let body = serde_json::to_string_pretty(&emitted_task_file(emitted, breakdown))
        .map_err(std::io::Error::other)?;
    std::fs::write(&target, format!("{body}\n"))?;
    Ok(Some(target))
}

pub type QueueDepthFn<'a> = dyn Fn(&Path) -> Result<usize, WorkSourceError> + Send + Sync + 'a;

pub type ClockFn<'a> = dyn Fn() -> DateTime<Utc> + Send + Sync + 'a;

pub struct RefillPassOptions<'a> {
    pub tasks_dir: PathBuf,
    pub repo_root: PathBuf,
    pub target_depth: i64,
    pub discovery_invoker: Option<&'a dyn AutopilotInvoker>,
    pub discovery_session_runner: Option<&'a dyn DiscoverySessionRunner>,
    pub authoring_invoker: Option<&'a dyn AutopilotInvoker>,
    pub weights: ScoreWeights,
    pub landing: String,
    pub model: Option<String>,
    pub queue_depth: Option<&'a QueueDepthFn<'a>>,
    pub deadlines: Option<DeadlineConfig>,
    pub control: Option<&'a dyn ClaimStore>,
    pub now: Option<&'a ClockFn<'a>>,
    pub agent_id: Option<String>,
    pub effort: Option<String>,
    pub agent_transport: Option<String>,
    pub credential: Option<AgentCredential>,
    pub authoring_concurrency: usize,
    pub discovery_cache: Option<PathBuf>,
    pub discovery_cache_ttl_seconds: f64,
}

impl<'a> RefillPassOptions<'a> {
    pub fn new(tasks_dir: impl Into<PathBuf>, repo_root: impl Into<PathBuf>) -> Self {
        Self {
            tasks_dir: tasks_dir.into(),
            repo_root: repo_root.into(),
            target_depth: DEFAULT_TARGET_DEPTH,
            discovery_invoker: None,
            discovery_session_runner: None,
            authoring_invoker: None,
            weights: ScoreWeights::default(),
            landing: DEFAULT_LANDING.to_owned(),
            model: None,
            queue_depth: None,
            deadlines: None,
            control: None,
            now: None,
            agent_id: None,
            effort: None,
            agent_transport: None,
            credential: None,
            authoring_concurrency: usize::try_from(DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY)
                .unwrap_or(1),
            discovery_cache: None,
            discovery_cache_ttl_seconds: DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RefillError {
    #[error("queue depth: {0}")]
    QueueDepth(#[from] WorkSourceError),
    #[error("discovery: {0}")]
    Discovery(#[from] InvokeError),
    #[error("emit {}: {source}", path.display())]
    Emit {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("stop ledger: {0}")]
    StopLedger(#[from] ClaimStoreError),
}

pub async fn run_refill_pass(
    options: RefillPassOptions<'_>,
) -> Result<AutopilotPassResult, RefillError> {
    let resolved_deadlines = options.deadlines.clone().unwrap_or_default();
    let autopilot_ceiling = resolved_deadlines.for_class(DeadlineClass::AutopilotAgent);

    let current = match options.queue_depth {
        Some(probe) => probe(&options.tasks_dir)?,
        None => directory_queue_depth(&options.tasks_dir)?,
    };
    let target_depth = options.target_depth;
    let slots = target_depth - i64::try_from(current).unwrap_or(i64::MAX);

    let record_no_op = |reason: &str| -> Result<(), ClaimStoreError> {
        let Some(control) = options.control else {
            return Ok(());
        };
        let occurred_at = options.now.map_or_else(Utc::now, |clock| clock());
        control.record_stop_event(
            STOP_NO_OP_CYCLE,
            &options.tasks_dir.to_string_lossy(),
            &format!("{reason} (observed queue depth {current}, target {target_depth})"),
            occurred_at,
            "",
        )
    };

    if slots <= 0 {
        return Ok(AutopilotPassResult {
            queue_depth_before: current,
            target_depth,
            landing: options.landing.clone(),
            reason: format!(
                "queue depth {current} already at or above target {target_depth}; nothing \
                 emitted"
            ),
            ..AutopilotPassResult::default()
        });
    }

    let default_author;
    let author: &dyn AutopilotInvoker = match options.authoring_invoker {
        Some(invoker) => invoker,
        None => {
            default_author = build_repo_invoker(
                &options.repo_root,
                RepoInvokerOptions {
                    model: options.model.clone(),
                    effort: options.effort.clone(),
                    max_turns: DEFAULT_AUTHORING_MAX_TURNS,
                    deadline_seconds: autopilot_ceiling,
                    credential: options.credential.clone(),
                    ..RepoInvokerOptions::from_policy(
                        options.agent_id.as_deref(),
                        options.agent_transport.as_deref(),
                    )
                },
            );
            &default_author
        }
    };

    let (driver, driver_label) = match (options.discovery_invoker, options.discovery_session_runner)
    {
        (Some(invoker), _) => (DiscoveryDriver::PerTier(invoker), "per_tier"),
        (None, Some(runner)) => (DiscoveryDriver::SingleSession(runner), "single_session"),
        (None, None) => (
            DiscoveryDriver::Production(Box::new(SingleSessionOptions {
                agent_id: options
                    .agent_id
                    .clone()
                    .unwrap_or_else(|| DEFAULT_AGENT_ID.to_owned()),
                model: options.model.clone(),
                effort: options.effort.clone(),
                deadline_seconds: autopilot_ceiling,
                credential: options.credential.clone(),
                ..SingleSessionOptions::default()
            })),
            "single_session",
        ),
    };

    let now_epoch = epoch_seconds(options.now.map_or_else(Utc::now, |clock| clock()));
    let mut notes = Vec::new();
    let state = RepoState::probe(&options.repo_root);
    let mut cache: Result<DiscoveryCache, String> = match (&options.discovery_cache, &state) {
        (None, _) => Err("no cache path configured".to_owned()),
        (Some(_), _) if options.discovery_cache_ttl_seconds <= 0.0 => {
            Err("discovery_cache_ttl_seconds is 0".to_owned())
        }
        (Some(_), Err(reason)) => Err(reason.clone()),
        (Some(path), Ok(_)) => Ok(DiscoveryCache::load(
            path,
            options.discovery_cache_ttl_seconds,
            now_epoch,
        )),
    };
    let state_key = state.as_ref().map(RepoState::state_key).unwrap_or_default();
    let mut entry = match cache.as_ref().ok().and_then(|c| c.entry(&state_key)) {
        Some(entry) => entry.clone(),
        None => {
            let inventory = RepoInventory::scan(&options.repo_root);
            let head = state.as_ref().ok().map(|s| s.head.clone());
            DiscoveryCacheEntry {
                state_key: state_key.clone(),
                head: head.clone().unwrap_or_default(),
                created_at: now_epoch,
                digest: build_repo_digest(&options.repo_root, &inventory, head.as_deref()),
                prefiltered: structural_prefilter(&inventory),
                verdicts: Vec::new(),
                consumed: BTreeSet::new(),
            }
        }
    };
    let digest = entry.digest.clone();
    let prefiltered = entry.prefiltered.clone();
    let dispatch: Vec<Tier> = Tier::ALL
        .into_iter()
        .filter(|tier| !prefiltered.iter().any(|skip| skip.tier == *tier))
        .collect();
    let config = discovery_config_fingerprint(&options, driver_label);
    let keys: BTreeMap<Tier, String> = dispatch
        .iter()
        .map(|tier| {
            let prompt = prompt_with_digest(tier_prompt(*tier, &options.repo_root), Some(&digest));
            (
                *tier,
                sha256_hex(&format!("{state_key}\n{config}\n{prompt}")),
            )
        })
        .collect();
    let reused: BTreeMap<Tier, TierVerdict> = if cache.is_ok() {
        keys.iter()
            .filter_map(|(tier, key)| entry.verdict_for(*tier, key).map(|v| (*tier, v.clone())))
            .collect()
    } else {
        BTreeMap::new()
    };
    let to_discover: Vec<Tier> = dispatch
        .iter()
        .copied()
        .filter(|tier| !reused.contains_key(tier))
        .collect();
    let fresh = run_discovery_for(&options.repo_root, driver, &to_discover, Some(&digest)).await?;
    for verdict in fresh.iter().filter(|v| !v.errored) {
        if let Some(key) = keys.get(&verdict.tier) {
            entry.put_verdict(key.clone(), verdict.clone());
        }
    }
    let discovery_cache = match &cache {
        Err(reason) => DiscoveryCacheStatus::Disabled(reason.clone()),
        Ok(_) if to_discover.is_empty() => DiscoveryCacheStatus::Hit,
        Ok(_) if reused.is_empty() => DiscoveryCacheStatus::Miss,
        Ok(_) => DiscoveryCacheStatus::Partial {
            reused: reused.keys().copied().collect(),
        },
    };
    persist_cache(&mut cache, &entry, &mut notes);

    let mut fresh_by_tier: BTreeMap<Tier, TierVerdict> =
        fresh.into_iter().map(|v| (v.tier, v)).collect();
    let verdicts: Vec<TierVerdict> = Tier::ALL
        .iter()
        .map(|tier| {
            if let Some(skip) = prefiltered.iter().find(|skip| skip.tier == *tier) {
                TierVerdict::not_relevant(*tier, skip.reason.clone())
            } else if let Some(verdict) = reused.get(tier) {
                verdict.clone()
            } else {
                fresh_by_tier.remove(tier).unwrap_or_else(|| {
                    TierVerdict::errored(*tier, "no discovery result for this tier")
                })
            }
        })
        .collect();
    let relevant_tiers: Vec<Tier> = verdicts
        .iter()
        .filter(|v| v.relevant)
        .map(|v| v.tier)
        .collect();
    let not_relevant_tiers: Vec<Tier> = verdicts
        .iter()
        .filter(|v| !v.relevant)
        .map(|v| v.tier)
        .collect();
    let mut already_authored = Vec::new();
    let mut findings: Vec<Finding> = Vec::new();
    for finding in verdicts
        .iter()
        .filter(|v| v.relevant)
        .flat_map(|v| v.findings.iter())
    {
        if entry.consumed.contains(&finding.id) {
            already_authored.push(finding.id.clone());
        } else {
            findings.push(finding.clone());
        }
    }
    let base = AutopilotPassResult {
        queue_depth_before: current,
        target_depth,
        relevant_tiers,
        not_relevant_tiers,
        landing: options.landing.clone(),
        prefiltered,
        discovery_cache,
        already_authored,
        ..AutopilotPassResult::default()
    };

    let sequenced = sequence_findings(&findings, &options.weights);
    if sequenced.is_empty() {
        let reason = if base.already_authored.is_empty() {
            "no actionable findings this cycle; idling without emitting".to_owned()
        } else {
            format!(
                "no actionable findings this cycle ({} already authored at this repo state); \
                 idling without emitting",
                base.already_authored.len()
            )
        };
        record_no_op(&reason)?;
        return Ok(AutopilotPassResult {
            reason,
            notes,
            ..base
        });
    }

    let mut emitted = Vec::new();
    let mut emitted_paths: Vec<PathBuf> = Vec::new();
    let mut dropped = Vec::new();
    let slots = usize::try_from(slots).unwrap_or(usize::MAX);
    let limit = options.authoring_concurrency.max(1);

    {
        let mut window: VecDeque<InFlight<_>> = VecDeque::new();
        let mut next = 0usize;
        loop {
            while window.len() < limit
                && next < sequenced.len()
                && emitted_paths.len() + window.len() < slots
            {
                window.push_back(InFlight::new(
                    next,
                    author_finding_with(
                        &sequenced[next].finding,
                        &options.repo_root,
                        Some(&digest),
                        author,
                    ),
                ));
                next += 1;
            }
            let Some((index, result)) = next_in_order(&mut window).await else {
                break;
            };
            let scored = &sequenced[index];
            entry.consumed.insert(scored.finding.id.clone());
            dropped.extend(result.dropped);
            for task in result.emitted {
                let path = emit_emitted_task(
                    &task,
                    &scored.breakdown,
                    &options.tasks_dir,
                    AUTOPILOT_PHASE,
                )
                .map_err(|source| RefillError::Emit {
                    path: options
                        .tasks_dir
                        .join("active")
                        .join(AUTOPILOT_PHASE)
                        .join(format!("{}.json", task.task.id)),
                    source,
                })?;
                if let Some(path) = path {
                    emitted.push(task);
                    emitted_paths.push(path);
                } else {
                    dropped.push(DroppedFinding {
                        finding: scored.finding.clone(),
                        reason: format!(
                            "authored task id {} is already defined by an active or archived \
                             task; not re-emitted",
                            task.task.id
                        ),
                    });
                }
            }
            if emitted_paths.len() >= slots {
                break;
            }
        }
    }
    persist_cache(&mut cache, &entry, &mut notes);

    let reason = if emitted_paths.is_empty() {
        let reason = "no grader-bearing task could be authored this cycle";
        record_no_op(reason)?;
        reason.to_owned()
    } else {
        format!(
            "emitted {} task(s) to fill queue from {current} toward target {target_depth}",
            emitted_paths.len()
        )
    };
    Ok(AutopilotPassResult {
        emitted_paths,
        emitted,
        dropped,
        landing: options.landing,
        reason,
        notes,
        ..base
    })
}

fn epoch_seconds(at: DateTime<Utc>) -> f64 {
    at.timestamp_millis() as f64 / 1000.0
}

fn discovery_config_fingerprint(options: &RefillPassOptions<'_>, driver: &str) -> String {
    let mut config = json!({
        "driver": driver,
        "model": options.model,
        "agent_id": options.agent_id,
        "agent_transport": options.agent_transport,
        "max_turns": DEFAULT_DISCOVERY_MAX_TURNS,
        "subagent_max_turns": DEFAULT_DISCOVERY_SUBAGENT_MAX_TURNS,
        "subagent_effort": DEFAULT_DISCOVERY_SUBAGENT_EFFORT.as_str(),
        "dispatcher": sha256_hex(&orchestrator_prompt(&options.repo_root)),
    });
    if let Some(effort) = &options.effort {
        config["effort"] = json!(effort);
    }
    config.to_string()
}

fn persist_cache(
    cache: &mut Result<DiscoveryCache, String>,
    entry: &DiscoveryCacheEntry,
    notes: &mut Vec<String>,
) {
    if let Ok(cache) = cache {
        cache.upsert(entry.clone());
        if let Err(err) = cache.save() {
            notes.push(format!(
                "discovery cache write failed ({}): {err}",
                cache.path().display()
            ));
        }
    }
}

struct InFlight<F: Future> {
    index: usize,
    future: Option<Pin<Box<F>>>,
    output: Option<F::Output>,
}

impl<F: Future> InFlight<F> {
    fn new(index: usize, future: F) -> Self {
        Self {
            index,
            future: Some(Box::pin(future)),
            output: None,
        }
    }
}

async fn next_in_order<F: Future>(
    window: &mut VecDeque<InFlight<F>>,
) -> Option<(usize, F::Output)> {
    if window.is_empty() {
        return None;
    }
    std::future::poll_fn(|cx: &mut TaskContext<'_>| {
        for slot in window.iter_mut() {
            if let Some(future) = slot.future.as_mut()
                && let Poll::Ready(output) = future.as_mut().poll(cx)
            {
                slot.output = Some(output);
                slot.future = None;
            }
        }
        if window.front().is_some_and(|slot| slot.output.is_some()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    let head = window.pop_front()?;
    Some((head.index, head.output?))
}

pub fn directory_queue_depth(tasks_dir: &Path) -> Result<usize, WorkSourceError> {
    Ok(DirectoryWorkSource::new(tasks_dir).list_work()?.len())
}

pub const TERMINAL_STATUSES: [Status; 2] = [Status::Done, Status::Failed];

pub fn actionable_queue_depth(
    tasks_dir: &Path,
    store: &dyn LifecycleStore,
) -> Result<usize, WorkSourceError> {
    let active = load_active_tasks(tasks_dir)?;
    if active.is_empty() {
        return Ok(0);
    }
    let terminal: BTreeSet<String> = store
        .list_lifecycles(
            &LifecycleFilter::default()
                .with_statuses(TERMINAL_STATUSES)
                .with_task_ids(active.iter().map(|(_, task)| task.id.clone())),
        )
        .map(|rows| rows.into_iter().map(|l| l.task_id).collect())
        .unwrap_or_default();
    Ok(active
        .iter()
        .filter(|(_, task)| !terminal.contains(&task.id))
        .count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claims::InMemoryClaimStore;
    use flywheel_core::envelope::parse_envelope;
    use flywheel_core::invoker::{
        InvocationSignals, ToolInteraction, ToolResultContent, ToolResultObservation,
    };
    use flywheel_core::lifecycle::Lifecycle;
    use flywheel_core::loaders::load_task_data;
    use flywheel_core::store::StoreError;
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_core::task::{CommandGrader, Grader, Task};
    use sha2::{Digest, Sha256};
    use std::sync::Mutex;
    use std::time::Instant;
    use tempfile::TempDir;

    fn sha256(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    fn repo() -> PathBuf {
        PathBuf::from("/repo")
    }

    fn scripted(response: impl Into<String>) -> impl AutopilotInvoker {
        let response = response.into();
        move |_prompt: String| {
            let response = response.clone();
            async move { Ok(response) }
        }
    }

    fn fenced(body: &Value) -> String {
        format!("```json\n{body}\n```")
    }

    fn tier_in_prompt(prompt: &str) -> u8 {
        let rest = &prompt[prompt.find("TIER: ").expect("prompt names its tier") + 6..];
        rest.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .unwrap()
    }

    const NOT_RELEVANT_TIERS: [u8; 4] = [1, 2, 3, 4];

    fn library_response(tier_value: u8) -> String {
        let body = if NOT_RELEVANT_TIERS.contains(&tier_value) {
            json!({
                "relevant": false,
                "reason": format!("tier {tier_value} does not apply to a pure library"),
                "findings": [],
            })
        } else {
            json!({
                "relevant": true,
                "reason": format!("tier {tier_value} applies"),
                "findings": [{
                    "id": "f1",
                    "title": format!("finding for tier {tier_value}"),
                    "detail": "detail",
                    "evidence": ["src/lib.py:10"],
                    "urgency": 3,
                    "importance": 4,
                    "blocks": 0,
                    "effort": 2,
                    "ready": true,
                }],
            })
        };
        format!("Here is my assessment.\n{}\n", fenced(&body))
    }

    fn library_invoker(seen: Arc<Mutex<Vec<u8>>>) -> impl AutopilotInvoker {
        move |prompt: String| {
            let seen = seen.clone();
            async move {
                let tier = tier_in_prompt(&prompt);
                seen.lock().unwrap().push(tier);
                Ok(library_response(tier))
            }
        }
    }

    fn by_tier(verdicts: &[TierVerdict]) -> BTreeMap<u8, &TierVerdict> {
        verdicts.iter().map(|v| (v.tier.value(), v)).collect()
    }

    fn seed_repo(tmp: &TempDir) -> PathBuf {
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("tests")).unwrap();
        std::fs::write(
            repo.join("tests/test_existing.py"),
            "def test_ok():\n    pass\n",
        )
        .unwrap();
        repo
    }

    fn coverage_finding() -> Finding {
        Finding {
            detail: "the parser module has no tests".to_owned(),
            evidence: vec!["src/parser.py:1".to_owned()],
            urgency: 3,
            importance: 5,
            effort: 2,
            ..Finding::new("f1", Tier::TestCoverage, "add coverage for the parser")
        }
    }

    fn authored_entry(id: &str, run: &str, target: &str) -> Value {
        json!({
            "task": {
                "id": id,
                "goal": "The parser module is covered by tests.",
                "graders": [{"type": "command", "run": run}],
            },
            "authoritative_grader": run,
            "grader_source": GRADER_SOURCE_REPO_COMMAND,
            "grader_target": target,
        })
    }

    fn command_task(id: &str, run: &str) -> Task {
        Task::new(
            format!("Goal for {id}."),
            vec![Grader::Command(CommandGrader::new(run).unwrap())],
        )
        .with_id(id)
    }

    fn emitted(task_id: &str, grader_target: &str, creates_files: &[&str]) -> EmittedTask {
        EmittedTask {
            creates_files: creates_files.iter().map(|s| (*s).to_owned()).collect(),
            ..EmittedTask::new(
                Finding::new(format!("find-{task_id}"), Tier::TestCoverage, task_id),
                command_task(task_id, "cargo test --workspace"),
                "cargo test --workspace",
                GraderSource::RepoCommand,
                grader_target,
            )
        }
    }

    fn breakdown() -> ScoreBreakdown {
        ScoreBreakdown {
            tier: Tier::TestCoverage,
            tier_weight: 1,
            urgency: 1,
            importance: 1,
            blocks: 0,
            effort: 1,
            final_score: 10.0,
            preemptive: false,
        }
    }

    fn subagent_interaction(
        tier_value: u8,
        tool_name: &str,
        content: Option<ToolResultContent>,
        is_error: Option<bool>,
    ) -> ToolInteraction {
        let tool_use_id = format!("tu-{tier_value}");
        let mut tool_input = Map::new();
        tool_input.insert(
            "subagent_type".into(),
            json!(tier_agent_key(
                Tier::from_value(i64::from(tier_value)).unwrap()
            )),
        );
        tool_input.insert(
            "prompt".into(),
            json!(format!("evaluate tier {tier_value}")),
        );
        ToolInteraction {
            tool_use_id: tool_use_id.clone(),
            tool_name: tool_name.to_owned(),
            tool_input,
            result: content.map(|content| ToolResultObservation {
                tool_use_id,
                is_error,
                content: Some(content),
            }),
        }
    }

    fn verdict_json(tier_value: u8, relevant: bool) -> String {
        let body = if relevant {
            json!({
                "relevant": true,
                "reason": format!("tier {tier_value} applies"),
                "findings": [{
                    "id": "f1",
                    "title": format!("finding for tier {tier_value}"),
                    "evidence": ["src/lib.py:1"],
                    "urgency": 3, "importance": 4, "blocks": 0, "effort": 2, "ready": true,
                }],
            })
        } else {
            json!({
                "relevant": false,
                "reason": format!("tier {tier_value} does not apply"),
                "findings": [],
            })
        };
        format!("Subagent summary.\n{}\n", fenced(&body))
    }

    fn agent_interaction(tier_value: u8) -> ToolInteraction {
        subagent_interaction(
            tier_value,
            "Agent",
            Some(ToolResultContent::Text(verdict_json(tier_value, true))),
            None,
        )
    }

    fn session_result(interactions: Vec<ToolInteraction>, transcript: &str) -> IterationResult {
        IterationResult {
            transcript: transcript.to_owned(),
            messages: Vec::new(),
            envelope: parse_envelope(transcript),
            signals: InvocationSignals {
                tool_interactions: interactions,
                ..InvocationSignals::default()
            },
            failure: None,
            usage: None,
        }
    }

    fn all_tiers_result() -> IterationResult {
        session_result(
            Tier::ALL
                .iter()
                .map(|t| agent_interaction(t.value()))
                .collect(),
            "",
        )
    }

    #[test]
    fn breakdown_serializes_final_under_the_final_key() {
        let value = serde_json::to_value(breakdown()).unwrap();
        assert_eq!(value["final"], json!(10.0));
        assert_eq!(value["tier"], json!(6));
    }

    const GOLDEN_TIER1_PROMPT: &str = "You are the relevance agent for autopilot TIER: 1 (Production down / active harm).\n\nTier remit: Outages, in-progress data loss, active breach, payments failing. Nothing below advances while open.\n\nRead the repository at /repo and decide whether THIS tier is relevant to THIS codebase. Relevance is per-codebase: e.g. \"production down\" is meaningless for a pure library. If the tier does not apply, say so -- do not invent work to fill it.\n\nIf the tier is relevant, surface zero or more concrete findings, each backed by evidence you actually observed in the repo. For each finding estimate, on a 0-10 scale: urgency (how fast cost grows if untouched), importance (value/risk-reduction if done), blocks (how many other efforts it unblocks), effort (cost to do). Set ready=true when the work can start now.\n\nRespond with exactly one fenced JSON block:\n```json\n{\n  \"relevant\": true,\n  \"reason\": \"one sentence on why this tier does or does not apply\",\n  \"findings\": [\n    {\"id\": \"short-slug\", \"title\": \"...\", \"detail\": \"...\", \"evidence\": [\"path:line or observation\"], \"urgency\": 0, \"importance\": 0, \"blocks\": 0, \"effort\": 0, \"ready\": true}\n  ]\n}\n```\nA not-relevant verdict carries relevant=false, a reason, and an empty findings list.";

    const GOLDEN_TIER_PROMPT_HASHES: [&str; 11] = [
        "613b11fa0086476ab46f435c2ddb4f50ce28940e2770471df0b7f19501e48eeb",
        "6ffaa4c9270c1a2f38f565dd621c71486613fe55a028dbc8745cd087a000e6ae",
        "a6c4deff9b32f7752da15cc5a3d6146ea3f3605489aea1dc1a53dffbd8547174",
        "be760d8b2e80cc878182092fdbb3e66c116acf8f38d1fb7fa8245eeb721c57df",
        "7e59df016b7208d58b6dba2aa5419b265910b85f9c1349455359b0d946e5a287",
        "50e5fd178fc018fa68b4aecde9d74969a10ba05ea6f00ba834457a349235e344",
        "b005859d812429916fd703e06c41cf764bf9686026bc2c2aae14b5c9abe08040",
        "58d0b9049409290773a0507703385f2726ab6068c9da59f4298050192b19881b",
        "148f78d3e423b041fb16fc057bf3209fb49d6f2e46ac4d08d1579e16ed6e34a3",
        "94986b3fc6629f3cdef65504364384d4aeb275c1066fcfb136122d474ea20964",
        "62f860999d5372f675f12290f00fc55423d6f95499315c224f2169aa3a5bb15a",
    ];

    const GOLDEN_ORCHESTRATOR_PROMPT: &str = "You are autopilot's discovery dispatcher for the repository at /repo.\n\nEleven tier-relevance subagents are registered: tier-1, tier-2, tier-3, tier-4, tier-5, tier-6, tier-7, tier-8, tier-9, tier-10, tier-11.\n\nUse the Agent tool (a.k.a. Task) to dispatch EVERY one of these 11 subagents exactly once, each with subagent_type set to its key. Tell each subagent to read the repository, judge whether its tier is relevant to THIS codebase, and return its verdict as the fenced JSON block its own instructions define. Dispatch all 11 regardless of your own opinion -- do not skip, merge, or pre-judge any tier. The per-tier tool-results are read directly, so you need not restate them.\n\nAfter all 11 subagents return, emit exactly one final fenced JSON block aggregating every verdict as a safety net:\n```json\n{\"verdicts\": [{\"tier\": 1, \"relevant\": false, \"reason\": \"...\", \"findings\": []}]}\n```";

    const GOLDEN_AUTHORING_PROMPT: &str = "You are autopilot's headless authoring agent. Compile the finding below into one or more flywheel tasks following the fw-spec and fw-plan contracts -- a one-sentence goal and the strongest out-of-band grader you can express.\n\nRepository: /repo\nFinding (Tier 6, Test coverage (shipped/in-flight)): add coverage for the parser\nDetail: the parser module has no tests\nEvidence:\n  - src/parser.py:1\n  - src/parser.py:40\n\nHARD INTEGRITY RULES:\n- Every emitted task must carry at least one grader.\n- The authoritative grader MUST be either (a) a command that invokes a check already committed in this repo (a test/lint/build command that exists BEFORE this task runs), or (b) a registered held-out oracle by absolute path. It must NEVER be a brand-new check this task's own diff creates -- that is self-attestation.\n- Resolve any ambiguity a human would be asked about as a recorded assumption; never emit a vaguer task to dodge a question.\n- If you cannot express an out-of-band grader for this finding, do not invent one: set \"dropped\" to a one-sentence reason and emit no task.\n\nRespond with exactly one fenced JSON block:\n```json\n{\n  \"tasks\": [\n    {\n      \"task\": {\"id\": \"kebab-id\", \"goal\": \"one sentence\", \"graders\": [{\"type\": \"command\", \"run\": \"<existing repo check>\"}], \"tags\": [], \"context\": {}},\n      \"authoritative_grader\": \"<run string matching a command grader above>\",\n      \"grader_source\": \"repo_command\",\n      \"grader_target\": \"<repo-relative path to the pre-existing check the grader runs>\",\n      \"creates_files\": [\"<paths this task's diff will create>\"],\n      \"assumptions\": [\"<ambiguity you resolved yourself>\"]\n    }\n  ],\n  \"dropped\": \"\"\n}\n```";

    #[test]
    fn tier_prompt_matches_golden() {
        assert_eq!(
            tier_prompt(Tier::ProductionDown, &repo()),
            GOLDEN_TIER1_PROMPT
        );
        for (tier, expected) in Tier::ALL.iter().zip(GOLDEN_TIER_PROMPT_HASHES) {
            assert_eq!(sha256(&tier_prompt(*tier, &repo())), expected, "{tier:?}");
        }
    }

    #[test]
    fn orchestrator_prompt_matches_golden() {
        assert_eq!(orchestrator_prompt(&repo()), GOLDEN_ORCHESTRATOR_PROMPT);
    }

    #[test]
    fn authoring_prompt_matches_golden() {
        let mut f = coverage_finding();
        f.evidence.push("src/parser.py:40".to_owned());
        assert_eq!(authoring_prompt(&f, &repo()), GOLDEN_AUTHORING_PROMPT);
        let bare = Finding::new("t11-x", Tier::Polish, "tidy");
        let prompt = authoring_prompt(&bare, &repo());
        assert_eq!(
            sha256(&prompt),
            "8bd600c9e92e75f48b0b9edacab4204b53e257540bff9b3e4606d90abce5d347"
        );
        assert!(prompt.contains("Detail: \nEvidence:\n  (none)\n"));
    }

    #[test]
    fn extract_json_object_prefers_the_fence_then_falls_back_to_braces() {
        let fenced_text = "prose {\"decoy\": 1}\n```json\n{\"a\": 1}\n```\ntrailing";
        assert_eq!(extract_json_object(fenced_text).unwrap()["a"], json!(1));
        assert_eq!(
            extract_json_object("no fence {\"b\": [1, {\"c\": 2}]} tail").unwrap()["b"][1]["c"],
            json!(2)
        );
        assert_eq!(
            extract_json_object("```json\n{\"d\": 3}").unwrap()["d"],
            json!(3)
        );
        assert!(extract_json_object("no json here at all").is_err());
        assert!(
            extract_json_object("```json\n[1, 2]\n```")
                .unwrap_err()
                .contains("not an object")
        );
        assert!(extract_json_object("} {").is_err());
        assert!(extract_json_object("```json\n{bad}\n```\n{\"ok\": 1}").is_err());
    }

    #[test]
    fn score_axes_coerce_defensively() {
        assert_eq!(coerce_axis(Some(&json!(true))), 0);
        assert_eq!(coerce_axis(Some(&json!(-4))), 0);
        assert_eq!(coerce_axis(Some(&json!(3.9))), 3);
        assert_eq!(coerce_axis(Some(&json!("7"))), 0);
        assert_eq!(coerce_axis(None), 0);
        assert_eq!(coerce_axis(Some(&json!(6))), 6);
    }

    #[tokio::test]
    async fn exactly_one_verdict_per_tier() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let invoker = library_invoker(seen.clone());
        let verdicts = run_discovery(&repo(), DiscoveryDriver::PerTier(&invoker))
            .await
            .unwrap();
        assert_eq!(
            verdicts.iter().map(|v| v.tier).collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
        let mut seen = seen.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, (1..=11).collect::<Vec<u8>>());
    }

    #[tokio::test]
    async fn not_relevant_tiers_contribute_zero_findings_with_reason() {
        let invoker = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let verdicts = run_discovery(&repo(), DiscoveryDriver::PerTier(&invoker))
            .await
            .unwrap();
        let by_tier = by_tier(&verdicts);
        for tier_value in NOT_RELEVANT_TIERS {
            let verdict = by_tier[&tier_value];
            assert!(!verdict.relevant);
            assert!(verdict.findings.is_empty());
            assert!(!verdict.reason.is_empty());
        }
        for verdict in &verdicts {
            if verdict.relevant {
                assert_eq!(verdict.findings.len(), 1);
                assert!(verdict.findings.iter().all(|f| f.tier == verdict.tier));
            }
        }
    }

    #[test]
    fn not_relevant_verdict_drops_any_findings_the_agent_lists() {
        let contradictory = json!({
            "relevant": false,
            "reason": "does not apply",
            "findings": [{"id": "x", "title": "sneaky", "urgency": 9}],
        });
        let verdict = parse_tier_verdict(Tier::ProductionDown, &fenced(&contradictory));
        assert!(!verdict.relevant);
        assert!(verdict.findings.is_empty());
        assert_eq!(verdict.reason, "does not apply");
    }

    #[test]
    fn relevant_with_no_findings_is_distinct_from_not_relevant() {
        let empty_relevant = json!({
            "relevant": true,
            "reason": "applies but nothing actionable now",
            "findings": [],
        });
        let verdict = parse_tier_verdict(Tier::CoreFeatureWork, &fenced(&empty_relevant));
        assert!(verdict.relevant);
        assert!(verdict.findings.is_empty());
    }

    #[test]
    fn verdict_reasons_default_when_absent() {
        let relevant = parse_tier_verdict(Tier::Polish, &fenced(&json!({"relevant": 1})));
        assert_eq!(relevant.reason, "tier judged relevant to this codebase");
        let not = parse_tier_verdict(Tier::Polish, &fenced(&json!({"reason": "  "})));
        assert_eq!(not.reason, "tier judged not relevant to this codebase");
    }

    #[tokio::test]
    async fn one_failing_tier_does_not_abort_the_fan_out() {
        let invoker = |prompt: String| async move {
            let tier = tier_in_prompt(&prompt);
            if tier == 5 {
                return Err(InvokeError::Other("agent exploded on tier 5".to_owned()));
            }
            Ok(library_response(tier))
        };
        let verdicts = run_discovery(&repo(), DiscoveryDriver::PerTier(&invoker))
            .await
            .unwrap();
        assert_eq!(verdicts.len(), 11);
        let by_tier = by_tier(&verdicts);
        assert!(!by_tier[&5].relevant);
        assert_eq!(
            by_tier[&5].reason,
            "discovery agent error: agent exploded on tier 5"
        );
        assert!(by_tier[&6].relevant);
    }

    #[test]
    fn unparseable_response_yields_not_relevant_error_verdict() {
        let verdict = parse_tier_verdict(Tier::TechDebt, "no json here at all");
        assert!(!verdict.relevant);
        assert!(verdict.findings.is_empty());
        assert!(verdict.reason.contains("unparseable"));
    }

    #[test]
    fn findings_carry_the_full_score_axes_and_skip_malformed_entries() {
        let body = json!({
            "relevant": true,
            "reason": "applies",
            "findings": [
                {"id": "slug", "title": "real finding", "urgency": 7, "importance": 8,
                 "blocks": 2, "effort": 1, "ready": false, "evidence": ["a", 2]},
                {"title": "   "},
                "not an object",
                {"title": "untitled slug", "detail": 5},
            ],
        });
        let verdict = parse_tier_verdict(Tier::TestCoverage, &fenced(&body));
        assert_eq!(verdict.findings.len(), 2);
        let f = &verdict.findings[0];
        assert_eq!((f.urgency, f.importance, f.blocks, f.effort), (7, 8, 2, 1));
        assert!(!f.ready);
        assert_eq!(f.id, "t6-slug");
        assert_eq!(f.evidence, vec!["a".to_owned(), "2".to_owned()]);
        assert_eq!(verdict.findings[1].id, "t6-3");
        assert_eq!(verdict.findings[1].detail, "");
    }

    #[tokio::test]
    async fn production_path_runs_one_session_and_returns_eleven() {
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let runner = {
            let sessions = sessions.clone();
            move |prompt: String| {
                let sessions = sessions.clone();
                async move {
                    sessions.lock().unwrap().push(prompt);
                    Ok(all_tiers_result())
                }
            }
        };
        let verdicts = run_discovery(&repo(), DiscoveryDriver::SingleSession(&runner))
            .await
            .unwrap();
        let sessions = sessions.lock().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0], orchestrator_prompt(&repo()));
        assert_eq!(
            verdicts.iter().map(|v| v.tier).collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
    }

    #[test]
    fn collects_eleven_verdicts_from_tool_results_in_tier_order() {
        let collection = collect_tier_verdicts(&all_tiers_result());
        assert_eq!(
            collection
                .verdicts
                .iter()
                .map(|v| v.tier)
                .collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
        assert_eq!(collection.source, CollectSource::ToolResult);
        assert_eq!(collection.source.as_str(), COLLECT_SOURCE_TOOL_RESULT);
        assert!(collection.verdicts.iter().all(|v| v.relevant));
    }

    #[test]
    fn both_task_and_agent_tool_names_parse_identically() {
        let via = |name: &str| {
            collect_tier_verdicts(&session_result(
                Tier::ALL
                    .iter()
                    .map(|t| {
                        subagent_interaction(
                            t.value(),
                            name,
                            Some(ToolResultContent::Text(verdict_json(t.value(), true))),
                            None,
                        )
                    })
                    .collect(),
                "",
            ))
        };
        assert_eq!(via("Agent"), via("Task"));
        assert!(SUBAGENT_TOOL_NAMES.contains(&"Agent") && SUBAGENT_TOOL_NAMES.contains(&"Task"));
    }

    #[test]
    fn tool_result_content_as_block_list_is_concatenated() {
        let blocks = vec![
            json!({"type": "text", "text": "intro "})
                .as_object()
                .unwrap()
                .clone(),
            json!({"type": "image"}).as_object().unwrap().clone(),
            json!({"type": "text", "text": verdict_json(5, true)})
                .as_object()
                .unwrap()
                .clone(),
        ];
        let interaction =
            subagent_interaction(5, "Agent", Some(ToolResultContent::Blocks(blocks)), None);
        let collection = collect_tier_verdicts(&session_result(vec![interaction], ""));
        let by_tier = by_tier(&collection.verdicts);
        assert!(by_tier[&5].relevant);
        assert_eq!(collection.source, CollectSource::Mixed);
    }

    #[test]
    fn verdicts_come_from_tool_results_not_the_parents_prose() {
        let interactions = Tier::ALL
            .iter()
            .map(|t| {
                subagent_interaction(
                    t.value(),
                    "Agent",
                    Some(ToolResultContent::Text(verdict_json(
                        t.value(),
                        t.value() % 2 == 0,
                    ))),
                    None,
                )
            })
            .collect();
        let lies = json!({
            "verdicts": Tier::ALL.iter().map(|t| json!({
                "tier": t.value(), "relevant": false, "reason": "lies", "findings": []
            })).collect::<Vec<_>>()
        });
        let misleading_prose = format!("All tiers are irrelevant.\n{}\n", fenced(&lies));
        let collection = collect_tier_verdicts(&session_result(interactions, &misleading_prose));
        for verdict in &collection.verdicts {
            assert_eq!(verdict.relevant, verdict.tier.value() % 2 == 0);
        }
        assert_eq!(collection.source, CollectSource::ToolResult);
    }

    #[test]
    fn missing_errored_and_malformed_tool_results_yield_error_verdicts() {
        let interactions = Tier::ALL
            .iter()
            .map(|t| match t {
                Tier::TechDebt => subagent_interaction(t.value(), "Agent", None, None),
                Tier::Polish => subagent_interaction(
                    t.value(),
                    "Agent",
                    Some(ToolResultContent::Text("boom".to_owned())),
                    Some(true),
                ),
                Tier::Documentation => subagent_interaction(
                    t.value(),
                    "Agent",
                    Some(ToolResultContent::Text("no json here at all".to_owned())),
                    None,
                ),
                Tier::NonCriticalBugs => subagent_interaction(
                    t.value(),
                    "Agent",
                    Some(ToolResultContent::Text(String::new())),
                    None,
                ),
                other => agent_interaction(other.value()),
            })
            .collect();
        let collection = collect_tier_verdicts(&session_result(interactions, ""));
        assert_eq!(collection.verdicts.len(), 11);
        let by_tier = by_tier(&collection.verdicts);
        for tier in [Tier::TechDebt, Tier::Polish, Tier::NonCriticalBugs] {
            let verdict = by_tier[&tier.value()];
            assert!(!verdict.relevant);
            assert!(verdict.findings.is_empty());
            assert_eq!(
                verdict.reason,
                "subagent tool-result missing, errored, or empty"
            );
        }
        assert!(!by_tier[&10].relevant);
        assert!(by_tier[&10].reason.contains("unparseable"));
        assert_eq!(collection.source, CollectSource::ToolResult);
    }

    #[test]
    fn each_tier_present_exactly_once_even_with_no_interactions() {
        let collection = collect_tier_verdicts(&session_result(Vec::new(), ""));
        assert_eq!(
            collection
                .verdicts
                .iter()
                .map(|v| v.tier)
                .collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
        assert!(collection.verdicts.iter().all(|v| !v.relevant));
        assert_eq!(collection.source, CollectSource::ErrorFallback);
    }

    #[test]
    fn non_subagent_and_unkeyed_tool_calls_are_ignored() {
        let mut stray_input = Map::new();
        stray_input.insert("file_path".into(), json!("/repo/README.md"));
        let stray = ToolInteraction {
            tool_use_id: "x".to_owned(),
            tool_name: "Read".to_owned(),
            tool_input: stray_input,
            result: Some(ToolResultObservation {
                tool_use_id: "x".to_owned(),
                is_error: None,
                content: Some(ToolResultContent::Text("contents".to_owned())),
            }),
        };
        let mut unkeyed = agent_interaction(3);
        unkeyed
            .tool_input
            .insert("subagent_type".into(), json!("tier-99"));
        let mut interactions = vec![stray, unkeyed];
        interactions.extend(Tier::ALL.iter().map(|t| agent_interaction(t.value())));
        let collection = collect_tier_verdicts(&session_result(interactions, ""));
        assert_eq!(collection.verdicts.len(), 11);
        assert_eq!(collection.source, CollectSource::ToolResult);
    }

    #[test]
    fn aggregated_fallback_when_no_tool_results_key_to_tiers() {
        let aggregate = json!({
            "verdicts": Tier::ALL.iter().map(|t| json!({
                "tier": t.value(),
                "relevant": t.value() >= 5,
                "reason": format!("tier {} aggregated", t.value()),
                "findings": if t.value() >= 5 {
                    json!([{"id": "g1", "title": format!("agg finding {}", t.value()), "urgency": 1}])
                } else {
                    json!([])
                },
            })).collect::<Vec<_>>()
        });
        let transcript = format!("Final summary.\n{}\n", fenced(&aggregate));
        let collection = collect_tier_verdicts(&session_result(Vec::new(), &transcript));
        assert_eq!(
            collection
                .verdicts
                .iter()
                .map(|v| v.tier)
                .collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
        assert_eq!(collection.source, CollectSource::Aggregated);
        let by_tier = by_tier(&collection.verdicts);
        assert!(!by_tier[&1].relevant);
        assert!(by_tier[&5].relevant);
        assert_eq!(by_tier[&5].findings.len(), 1);
        assert_eq!(by_tier[&5].findings[0].id, "t5-g1");
    }

    #[test]
    fn partial_tool_results_filled_from_aggregate_is_mixed() {
        let interactions = [1, 2, 3].into_iter().map(agent_interaction).collect();
        let aggregate = json!({
            "verdicts": Tier::ALL.iter().map(|t| json!({
                "tier": t.value(), "relevant": false, "reason": "agg", "findings": []
            })).chain([json!({"tier": true}), json!({"tier": 42}), json!("junk")]).collect::<Vec<_>>()
        });
        let collection = collect_tier_verdicts(&session_result(interactions, &fenced(&aggregate)));
        assert_eq!(collection.verdicts.len(), 11);
        assert_eq!(collection.source, CollectSource::Mixed);
        let by_tier = by_tier(&collection.verdicts);
        assert!(by_tier[&1].relevant);
        assert!(!by_tier[&4].relevant);
    }

    #[tokio::test]
    async fn run_single_session_discovery_returns_eleven_in_order() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let runner = {
            let captured = captured.clone();
            move |prompt: String| {
                let captured = captured.clone();
                async move {
                    captured.lock().unwrap().push(prompt);
                    Ok(all_tiers_result())
                }
            }
        };
        let verdicts =
            run_single_session_discovery(&repo(), Some(&runner), &SingleSessionOptions::default())
                .await
                .unwrap();
        assert_eq!(
            verdicts.iter().map(|v| v.tier).collect::<Vec<_>>(),
            Tier::ALL.to_vec()
        );
        assert_eq!(captured.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn single_session_runner_failure_propagates() {
        let runner = |_prompt: String| async move {
            Err::<IterationResult, _>(InvokeError::Other("session died".to_owned()))
        };
        let err =
            run_single_session_discovery(&repo(), Some(&runner), &SingleSessionOptions::default())
                .await
                .unwrap_err();
        assert_eq!(err, InvokeError::Other("session died".to_owned()));
    }

    #[test]
    fn tier_agents_declare_no_mcp_servers_and_a_turn_budget() {
        let agents = build_tier_agents(
            &repo(),
            None,
            DEFAULT_DISCOVERY_SUBAGENT_MAX_TURNS,
            DEFAULT_DISCOVERY_SUBAGENT_EFFORT,
        );
        let expected: BTreeSet<String> = Tier::ALL.iter().map(|t| tier_agent_key(*t)).collect();
        assert_eq!(agents.keys().cloned().collect::<BTreeSet<_>>(), expected);
        for (key, definition) in &agents {
            assert!(definition.mcp_servers.is_empty(), "{key}");
            assert!(definition.max_turns > 0);
            assert_eq!(definition.tools, vec!["Read", "Grep", "Glob"]);
            assert_eq!(definition.permission_mode, "bypassPermissions");
        }
        let value = serde_json::to_value(&agents["tier-3"]).unwrap();
        assert_eq!(value["mcpServers"], json!([]));
        assert_eq!(value["maxTurns"], json!(8));
        assert_eq!(value["effort"], json!("low"));
        assert_eq!(value["permissionMode"], json!("bypassPermissions"));
        assert!(value.get("model").is_none());
        assert_eq!(
            value["description"],
            json!("Autopilot relevance triage for tier 3 (Broken build / blocked pipeline).")
        );
        assert_eq!(
            value["prompt"],
            json!(tier_prompt(Tier::BrokenBuild, &repo()))
        );
    }

    #[test]
    fn single_session_configuration_carries_dispatch_tool_and_agents() {
        let options = SingleSessionOptions {
            model: Some("claude-fake-1".to_owned()),
            ..SingleSessionOptions::default()
        };
        let configuration = build_single_session_configuration(&repo(), &options);
        assert_eq!(configuration.agent_id, DEFAULT_AGENT_ID);
        assert_eq!(configuration.model_id.as_deref(), Some("claude-fake-1"));
        assert_eq!(configuration.max_turns, Some(DEFAULT_DISCOVERY_MAX_TURNS));
        assert_eq!(configuration.permission_policy, PermissionPolicy::Auto);
        let allowed = configuration.option_string_list("allowed_tools").unwrap();
        for tool in SUBAGENT_TOOL_NAMES {
            assert!(allowed.contains(&tool.to_owned()), "{tool}");
        }
        assert_eq!(allowed, vec!["Agent", "Task", "Read", "Grep", "Glob"]);
        let agents = configuration.option("agents").unwrap().as_object().unwrap();
        let expected: BTreeSet<String> = Tier::ALL.iter().map(|t| tier_agent_key(*t)).collect();
        assert_eq!(agents.keys().cloned().collect::<BTreeSet<_>>(), expected);
        assert_eq!(agents["tier-1"]["model"], json!("claude-fake-1"));
        assert!(configuration.option("transport").is_none());
    }

    #[test]
    fn an_agent_without_subagents_gets_its_model_and_effort_and_no_claude_options() {
        for agent_id in ["codex", "gemini"] {
            let options = SingleSessionOptions {
                agent_id: agent_id.to_owned(),
                model: Some("small".to_owned()),
                effort: Some("low".to_owned()),
                ..SingleSessionOptions::default()
            };
            let configuration = build_single_session_configuration(&repo(), &options);
            assert_eq!(configuration.agent_id, agent_id);
            assert_eq!(configuration.model_id.as_deref(), Some("small"));
            assert_eq!(configuration.reasoning_id.as_deref(), Some("low"));
            assert!(configuration.adapter_options.is_empty());
        }
    }

    #[tokio::test]
    async fn an_agent_without_subagents_judges_every_tier_itself() {
        for agent_id in ["codex", "gemini"] {
            let options = SingleSessionOptions {
                agent_id: agent_id.to_owned(),
                digest: Some("digest of the repository".to_owned()),
                ..SingleSessionOptions::default()
            };
            let captured = Arc::new(Mutex::new(String::new()));
            let runner =
                {
                    let captured = captured.clone();
                    move |prompt: String| {
                        let captured = captured.clone();
                        async move {
                            *captured.lock().unwrap() = prompt;
                            let verdicts = Tier::ALL.iter().map(|t| json!({
                            "tier": t.value(), "relevant": false, "reason": "no", "findings": []
                        }));
                            let answer = json!({"verdicts": verdicts.collect::<Vec<_>>()});
                            Ok(session_result(Vec::new(), &fenced(&answer)))
                        }
                    }
                };
            let verdicts = run_single_session_discovery(&repo(), Some(&runner), &options)
                .await
                .unwrap();
            assert_eq!(verdicts.len(), Tier::ALL.len());
            assert!(verdicts.iter().all(|v| v.reason == "no"), "{verdicts:?}");
            let prompt = captured.lock().unwrap().clone();
            assert!(!prompt.contains("subagent"), "{prompt}");
            assert!(prompt.contains("digest of the repository"));

            let limited = |_prompt: String| async move {
                let mut result = session_result(Vec::new(), "");
                result.signals.result_is_error = Some(true);
                result.signals.usage_limited = true;
                Ok(result)
            };
            let err = run_single_session_discovery(&repo(), Some(&limited), &options)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("usage limit reached"), "{err}");
        }
    }

    #[tokio::test]
    async fn emitted_task_loads_and_carries_grader() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["task"]["tags"] = json!(["autopilot"]);
        entry["task"]["context"] = json!({});
        entry["creates_files"] = json!(["src/parser_test_helpers.py"]);
        entry["assumptions"] = json!(["assume pytest is the runner", 7]);
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(result.emitted.len(), 1);
        assert!(result.dropped.is_empty());
        let emitted = &result.emitted[0];
        assert!(!emitted.task.graders.is_empty());
        assert_eq!(emitted.assumptions, vec!["assume pytest is the runner"]);
        assert_eq!(emitted.creates_files, vec!["src/parser_test_helpers.py"]);
        assert_eq!(emitted.grader_source, GraderSource::RepoCommand);
        assert_eq!(emitted.held_out_oracle_path, None);
        assert_eq!(emitted.task.tags, vec!["autopilot"]);

        let reloaded = load_task_data(&serialize_task(&emitted.task), "round-trip").unwrap();
        assert!(!reloaded.graders.is_empty());
        assert_eq!(reloaded.id, "test-parser");
    }

    #[tokio::test]
    async fn emitted_task_carries_commit_before_done_constraint() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["task"]["context"] = json!({});
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        let constraints = &result.emitted[0].task.context.constraints;
        assert!(constraints.contains(&COMMIT_BEFORE_DONE_CONSTRAINT.to_owned()));
        let reloaded = load_task_data(&serialize_task(&result.emitted[0].task), "rt").unwrap();
        assert!(
            reloaded
                .context
                .constraints
                .contains(&COMMIT_BEFORE_DONE_CONSTRAINT.to_owned())
        );
    }

    #[tokio::test]
    async fn existing_commit_constraint_is_not_duplicated() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let agent_constraint = "Commit each change atomically before reporting done";
        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["task"]["context"] = json!({"constraints": [agent_constraint]});
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(
            result.emitted[0].task.context.constraints,
            vec![agent_constraint]
        );
    }

    #[tokio::test]
    async fn grader_target_must_pre_exist_in_repo() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let entry = authored_entry(
            "test-parser",
            "pytest tests/test_new.py",
            "tests/test_new.py",
        );
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert_eq!(result.dropped.len(), 1);
        assert!(result.dropped[0].reason.contains("pre-exist"));
        assert_eq!(result.dropped[0].finding, coverage_finding());
    }

    #[tokio::test]
    async fn grader_naming_a_diff_created_file_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        std::fs::write(repo.join("tests/test_self.py"), "def test_x():\n    pass\n").unwrap();
        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_self.py",
            "tests/test_self.py",
        );
        entry["creates_files"] = json!(["tests/test_self.py"]);
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert!(result.dropped[0].reason.contains("self-attestation"));

        let mut entry = authored_entry("test-parser", "make check", "tests/test_self.py");
        entry["creates_files"] = json!(["tests/test_self.py"]);
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(
            result.dropped[0]
                .reason
                .contains("target is a file this task's own diff")
        );
    }

    #[tokio::test]
    async fn held_out_oracle_is_an_acceptable_authoritative_source() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let oracle = tmp.path().join("held-out").join("oracle.py");
        std::fs::create_dir_all(oracle.parent().unwrap()).unwrap();
        std::fs::write(&oracle, "import sys\nsys.exit(0)\n").unwrap();
        let run = format!("python3 {}", oracle.display());
        let mut entry = authored_entry("test-parser", &run, &oracle.to_string_lossy());
        entry["grader_source"] = json!(GRADER_SOURCE_HELD_OUT);
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(result.emitted.len(), 1);
        assert_eq!(result.emitted[0].grader_source, GraderSource::HeldOutOracle);
        assert_eq!(result.emitted[0].held_out_oracle_path, Some(oracle.clone()));

        let mut entry = authored_entry("test-parser", "python3 oracle.py", "oracle.py");
        entry["grader_source"] = json!(GRADER_SOURCE_HELD_OUT);
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.dropped[0].reason.contains("existing absolute path"));
    }

    #[tokio::test]
    async fn grader_less_and_invalid_tasks_are_dropped_not_emitted() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let graderless = json!({
            "task": {"id": "noop", "goal": "Do a thing.", "graders": []},
            "authoritative_grader": "pytest tests/test_existing.py",
            "grader_source": GRADER_SOURCE_REPO_COMMAND,
            "grader_target": "tests/test_existing.py",
        });
        let response = fenced(&json!({"tasks": [graderless], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert_eq!(result.dropped.len(), 1);
        assert!(result.dropped[0].reason.contains("no grader"));

        let invalid = json!({"task": {"id": "x"}, "authoritative_grader": "y"});
        let response = fenced(&json!({"tasks": [invalid, "junk", {"nope": 1}], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert!(result.dropped[0].reason.contains("failed validation"));
    }

    #[tokio::test]
    async fn finding_with_no_expressible_grader_is_dropped_with_reason() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let response = fenced(&json!({
            "tasks": [],
            "dropped": "no out-of-band check exists for this cosmetic finding",
        }));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert_eq!(result.dropped.len(), 1);
        assert!(result.dropped[0].reason.contains("cosmetic"));

        let response = fenced(&json!({"tasks": "not a list"}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(result.dropped[0].reason, "no grader-bearing task authored");
    }

    #[tokio::test]
    async fn authoritative_grader_must_be_a_command_grader_on_the_task() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["authoritative_grader"] = json!("pytest tests/other.py");
        let response = fenced(&json!({"tasks": [entry], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert!(result.emitted.is_empty());
        assert!(
            result.dropped[0]
                .reason
                .contains("authoritative grader is not a command grader")
        );

        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["authoritative_grader"] = json!("  ");
        let response = fenced(&json!({"tasks": [entry]}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(
            result.dropped[0].reason,
            "authored task names no authoritative grader"
        );

        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["grader_source"] = json!("vibes");
        let response = fenced(&json!({"tasks": [entry]}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(result.dropped[0].reason, "unknown grader_source 'vibes'");

        let mut entry = authored_entry(
            "test-parser",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        entry["grader_target"] = json!("");
        let response = fenced(&json!({"tasks": [entry]}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(
            result.dropped[0].reason,
            "authoritative grader names no pre-existing target"
        );
    }

    #[tokio::test]
    async fn unparseable_or_failing_authoring_drops_the_finding() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let result = author_finding(&coverage_finding(), &repo, &scripted("no json here")).await;
        assert!(result.emitted.is_empty());
        assert!(result.dropped[0].reason.contains("unparseable"));

        let failing = |_prompt: String| async move {
            Err::<String, _>(InvokeError::Other("agent exploded".to_owned()))
        };
        let result = author_finding(&coverage_finding(), &repo, &failing).await;
        assert_eq!(
            result.dropped[0].reason,
            "authoring agent error: agent exploded"
        );
    }

    #[tokio::test]
    async fn a_single_finding_may_compile_to_multiple_tasks() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        std::fs::write(
            repo.join("tests/test_other.py"),
            "def test_y():\n    pass\n",
        )
        .unwrap();
        let entry_a = authored_entry(
            "task-a",
            "pytest tests/test_existing.py",
            "tests/test_existing.py",
        );
        let mut entry_b = authored_entry(
            "task-b",
            "pytest tests/test_other.py",
            "tests/test_other.py",
        );
        entry_b["task"]["prerequisites"] = json!(["task-a"]);
        let response = fenced(&json!({"tasks": [entry_a, entry_b], "dropped": ""}));
        let result = author_finding(&coverage_finding(), &repo, &scripted(response)).await;
        assert_eq!(result.emitted.len(), 2);
        assert!(result.emitted.iter().all(|e| !e.task.graders.is_empty()));
        assert!(
            result
                .emitted
                .iter()
                .all(|e| repo.join(&e.grader_target).exists())
        );
        assert_eq!(result.emitted[1].prerequisites, vec!["task-a"]);
        assert!(result.emitted[0].prerequisites.is_empty());
    }

    #[tokio::test]
    async fn author_findings_aggregates_in_order() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let invoker = |prompt: String| async move {
            if prompt.contains("Finding (Tier 6") {
                Ok(fenced(&json!({"tasks": [authored_entry(
                    "task-6", "pytest tests/test_existing.py", "tests/test_existing.py"
                )]})))
            } else {
                Ok(fenced(&json!({"tasks": [], "dropped": "nothing to grade"})))
            }
        };
        let findings = [
            coverage_finding(),
            Finding::new("t11-x", Tier::Polish, "tidy"),
        ];
        let result = author_findings(&findings, &repo, &invoker).await;
        assert_eq!(result.emitted.len(), 1);
        assert_eq!(result.emitted[0].task.id, "task-6");
        assert_eq!(result.dropped.len(), 1);
        assert_eq!(result.dropped[0].reason, "nothing to grade");
    }

    #[test]
    fn keys_derive_from_grader_target_and_creates_files() {
        assert_eq!(
            conflict_keys_for(&emitted("t1", "crates/infrared-feed/src/tycho.rs", &[])),
            vec!["crates/infrared-feed/src/tycho.rs"]
        );
        assert_eq!(
            conflict_keys_for(&emitted(
                "t1",
                "crates/a/src/lib.rs",
                &["crates/b/src/new.rs", "crates/a/src/lib.rs", "Cargo.toml"],
            )),
            vec!["crates/a/src/lib.rs", "crates/b/src/new.rs"]
        );
        assert!(conflict_keys_for(&emitted("t1", "Cargo.toml", &[])).is_empty());
    }

    #[test]
    fn emitted_file_carries_conflict_keys_into_work_item() {
        let tmp = TempDir::new().unwrap();
        let tasks_dir = tmp.path().join("tasks");
        let e = emitted("t1", "crates/infrared-feed/src/tycho.rs", &[]);
        let path = emit_emitted_task(&e, &breakdown(), &tasks_dir, AUTOPILOT_PHASE)
            .unwrap()
            .unwrap();
        assert_eq!(
            path,
            tasks_dir
                .join("active")
                .join(AUTOPILOT_PHASE)
                .join("t1.json")
        );
        let items = DirectoryWorkSource::new(&tasks_dir).list_work().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].conflict_keys,
            BTreeSet::from(["crates/infrared-feed/src/tycho.rs".to_owned()])
        );
        assert_eq!(items[0].task.id, "t1");
    }

    #[test]
    fn coarse_target_emits_no_conflict_keys_field() {
        let tmp = TempDir::new().unwrap();
        let tasks_dir = tmp.path().join("tasks");
        let e = emitted("t1", "Cargo.toml", &[]);
        let path = emit_emitted_task(&e, &breakdown(), &tasks_dir, AUTOPILOT_PHASE)
            .unwrap()
            .unwrap();
        let raw: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(raw.get("conflict_keys").is_none());
        let items = DirectoryWorkSource::new(&tasks_dir).list_work().unwrap();
        assert!(items[0].conflict_keys.is_empty());
    }

    #[test]
    fn swarm_tasks_on_same_file_share_a_conflict_key() {
        let tmp = TempDir::new().unwrap();
        let tasks_dir = tmp.path().join("tasks");
        let target = "crates/infrared-feed/src/tycho.rs";
        for i in 0..3 {
            emit_emitted_task(
                &emitted(&format!("dedupe-{i}"), target, &[]),
                &breakdown(),
                &tasks_dir,
                AUTOPILOT_PHASE,
            )
            .unwrap();
        }
        let items = DirectoryWorkSource::new(&tasks_dir).list_work().unwrap();
        assert_eq!(items.len(), 3);
        let keysets: BTreeSet<BTreeSet<String>> =
            items.iter().map(|i| i.conflict_keys.clone()).collect();
        assert_eq!(
            keysets,
            BTreeSet::from([BTreeSet::from([target.to_owned()])])
        );
    }

    #[test]
    fn emitted_file_records_priority_provenance_and_prerequisites_idempotently() {
        let tmp = TempDir::new().unwrap();
        let tasks_dir = tmp.path().join("tasks");
        let mut e = emitted("t1", "crates/a/src/lib.rs", &[]);
        e.prerequisites = vec!["t0".to_owned()];
        e.assumptions = vec!["assume x".to_owned()];
        let bd = ScoreBreakdown {
            final_score: 42.6,
            ..breakdown()
        };
        let path = emit_emitted_task(&e, &bd, &tasks_dir, AUTOPILOT_PHASE)
            .unwrap()
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.ends_with("}\n"));
        let raw: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(raw["priority"], json!(43));
        assert_eq!(raw["prerequisites"], json!(["t0"]));
        assert_eq!(raw["autopilot"]["finding_id"], json!("find-t1"));
        assert_eq!(raw["autopilot"]["tier"], json!(6));
        assert_eq!(raw["autopilot"]["final"], json!(42.6));
        assert_eq!(raw["autopilot"]["grader_source"], json!("repo_command"));
        assert_eq!(raw["autopilot"]["assumptions"], json!(["assume x"]));
        assert_eq!(raw["autopilot"]["preemptive"], json!(false));
        assert_eq!(load_task_data(&raw, "emitted").unwrap().id, "t1");
        std::fs::write(&path, "sentinel").unwrap();
        assert_eq!(
            emit_emitted_task(&e, &bd, &tasks_dir, AUTOPILOT_PHASE).unwrap(),
            None
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "sentinel");
        let items = DirectoryWorkSource::new(&tasks_dir).list_work().unwrap();
        assert_eq!(items.len(), 0, "the sentinel is not a loadable task");
    }

    fn tier_task_author() -> impl AutopilotInvoker {
        |prompt: String| async move {
            let start = prompt.find("Finding (Tier ").unwrap() + "Finding (Tier ".len();
            let tier: String = prompt[start..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            Ok(fenced(&json!({"tasks": [authored_entry(
                &format!("task-t{tier}"), "pytest tests/test_existing.py", "tests/test_existing.py"
            )]})))
        }
    }

    fn task_ids_in(tasks_dir: &Path) -> Vec<String> {
        let mut ids: Vec<String> = DirectoryWorkSource::new(tasks_dir)
            .list_work()
            .unwrap()
            .into_iter()
            .map(|i| i.task.id)
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn refill_pass_emits_up_to_target_depth_from_actionable_findings() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let tasks_dir = tmp.path().join("tasks");
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let author = tier_task_author();
        let control = InMemoryClaimStore::new();
        let result = run_refill_pass(RefillPassOptions {
            target_depth: 3,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            control: Some(&control),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(result.emitted_count(), 3);
        assert_eq!(result.emitted.len(), 3);
        assert_eq!(result.queue_depth_before, 0);
        assert_eq!(result.target_depth, 3);
        assert_eq!(result.landing, DEFAULT_LANDING);
        assert_eq!(
            result.reason,
            "emitted 3 task(s) to fill queue from 0 toward target 3"
        );
        assert_eq!(
            result
                .relevant_tiers
                .iter()
                .map(|t| t.value())
                .collect::<Vec<_>>(),
            vec![5, 6, 7, 8, 9, 10, 11]
        );
        assert_eq!(
            result
                .not_relevant_tiers
                .iter()
                .map(|t| t.value())
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert_eq!(
            task_ids_in(&tasks_dir),
            vec!["task-t5", "task-t6", "task-t7"]
        );
        assert!(result.emitted_paths.iter().all(|p| p.is_file()));
        assert!(control.list_stop_events().unwrap().is_empty());

        let panicking = |_prompt: String| async move { panic!("must not be invoked") };
        let again = run_refill_pass(RefillPassOptions {
            target_depth: 3,
            discovery_invoker: Some(&panicking),
            authoring_invoker: Some(&panicking),
            control: Some(&control),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(again.emitted_count(), 0);
        assert_eq!(again.queue_depth_before, 3);
        assert_eq!(
            again.reason,
            "queue depth 3 already at or above target 3; nothing emitted"
        );
        assert!(control.list_stop_events().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refill_pass_idles_on_a_clean_repo_and_witnesses_the_no_op_cycle() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let tasks_dir = tmp.path().join("tasks");
        let nothing = |_prompt: String| async move {
            Ok(fenced(
                &json!({"relevant": false, "reason": "clean", "findings": []}),
            ))
        };
        let panicking = |_prompt: String| async move { panic!("nothing to author") };
        let control = InMemoryClaimStore::new();
        let at = DateTime::parse_from_rfc3339("2026-10-12T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let clock = move || at;
        let result = run_refill_pass(RefillPassOptions {
            target_depth: 5,
            discovery_invoker: Some(&nothing),
            authoring_invoker: Some(&panicking),
            control: Some(&control),
            now: Some(&clock),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(result.emitted_count(), 0);
        assert!(result.relevant_tiers.is_empty());
        assert_eq!(result.not_relevant_tiers.len(), 11);
        assert_eq!(
            result.reason,
            "no actionable findings this cycle; idling without emitting"
        );
        assert!(!tasks_dir.exists());
        let events = control.list_stop_events().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, STOP_NO_OP_CYCLE);
        assert_eq!(events[0].subject, tasks_dir.to_string_lossy());
        assert_eq!(
            events[0].detail,
            "no actionable findings this cycle; idling without emitting (observed queue depth \
             0, target 5)"
        );
        assert_eq!(events[0].occurred_at, at);
    }

    #[tokio::test]
    async fn refill_pass_records_no_op_when_nothing_is_authorable() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let tasks_dir = tmp.path().join("tasks");
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let dropper = scripted(fenced(&json!({"tasks": [], "dropped": "ungradeable"})));
        let control = InMemoryClaimStore::new();
        let depth = |_: &Path| Ok(2usize);
        let result = run_refill_pass(RefillPassOptions {
            target_depth: 4,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&dropper),
            control: Some(&control),
            queue_depth: Some(&depth),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(result.emitted_count(), 0);
        assert_eq!(result.queue_depth_before, 2);
        assert_eq!(result.dropped.len(), 7);
        assert!(result.dropped.iter().all(|d| d.reason == "ungradeable"));
        assert_eq!(
            result.reason,
            "no grader-bearing task could be authored this cycle"
        );
        let events = control.list_stop_events().unwrap();
        assert_eq!(events.len(), 1);
        assert!(
            events[0]
                .detail
                .ends_with("(observed queue depth 2, target 4)")
        );
    }

    #[tokio::test]
    async fn refill_pass_records_an_already_defined_task_id_as_a_drop() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let tasks_dir = tmp.path().join("tasks");
        let archived = tasks_dir.join("archive").join("00-old");
        std::fs::create_dir_all(&archived).unwrap();
        let old = json!({"id": "task-t5", "goal": "Old.", "graders": [{"type": "command", "run": "true"}]});
        std::fs::write(archived.join("task-t5.json"), old.to_string()).unwrap();
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let author = tier_task_author();
        let result = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(task_ids_in(&tasks_dir), vec!["task-t6"]);
        assert_eq!(result.dropped.len(), 1);
        assert_eq!(result.dropped[0].finding.tier.value(), 5);
        assert_eq!(
            result.dropped[0].reason,
            "authored task id task-t5 is already defined by an active or archived task; not \
             re-emitted"
        );
    }

    #[tokio::test]
    async fn refill_pass_propagates_a_failed_discovery_session() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let runner = |_prompt: String| async move {
            Err::<IterationResult, _>(InvokeError::DeadlineExceeded(DeadlineExceeded {
                ceiling: Duration::from_millis(50),
                elapsed: Duration::from_millis(51),
            }))
        };
        let panicking = |_prompt: String| async move { panic!("nothing to author") };
        let err = run_refill_pass(RefillPassOptions {
            discovery_session_runner: Some(&runner),
            authoring_invoker: Some(&panicking),
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            RefillError::Discovery(InvokeError::DeadlineExceeded(d)) if d.ceiling_seconds() == 0.05
        ));
    }

    fn write_task(phase: &Path, task_id: &str) {
        std::fs::create_dir_all(phase).unwrap();
        std::fs::write(
            phase.join(format!("{task_id}.json")),
            json!({
                "id": task_id,
                "goal": format!("Goal for {task_id}."),
                "graders": [{"type": "command", "run": "true"}],
            })
            .to_string(),
        )
        .unwrap();
    }

    fn seed(store: &InMemoryStore, task_id: &str, terminal: Option<Status>) {
        let mut lc = Lifecycle::new(task_id);
        lc.run_id = format!("run-{task_id}");
        lc.transition_to(Status::Ready, "", None).unwrap();
        lc.transition_to(Status::Running, "", None).unwrap();
        match terminal {
            Some(Status::Done) => {
                lc.transition_to(Status::Validating, "", None).unwrap();
                lc.transition_to(Status::Done, "", None).unwrap();
            }
            Some(Status::Failed) => lc.transition_to(Status::Failed, "boom", None).unwrap(),
            Some(status) => lc.transition_to(status, "", None).unwrap(),
            None => {}
        }
        store.create_lifecycle(&lc).unwrap();
    }

    #[test]
    fn actionable_depth_excludes_terminal_tasks() {
        let tmp = TempDir::new().unwrap();
        let phase = tmp.path().join("active").join("autopilot");
        for tid in ["fresh", "done", "failed", "running", "interrupted"] {
            write_task(&phase, tid);
        }
        let store = InMemoryStore::new();
        seed(&store, "done", Some(Status::Done));
        seed(&store, "failed", Some(Status::Failed));
        seed(&store, "running", None);
        seed(&store, "interrupted", Some(Status::Interrupted));
        assert_eq!(directory_queue_depth(tmp.path()).unwrap(), 5);
        assert_eq!(actionable_queue_depth(tmp.path(), &store).unwrap(), 3);
    }

    #[test]
    fn actionable_depth_drops_to_zero_when_all_terminal() {
        let tmp = TempDir::new().unwrap();
        let phase = tmp.path().join("active").join("autopilot");
        write_task(&phase, "landed");
        write_task(&phase, "dead");
        let store = InMemoryStore::new();
        seed(&store, "landed", Some(Status::Done));
        seed(&store, "dead", Some(Status::Failed));
        assert_eq!(directory_queue_depth(tmp.path()).unwrap(), 2);
        assert_eq!(actionable_queue_depth(tmp.path(), &store).unwrap(), 0);
    }

    struct BrokenStore;

    impl LifecycleStore for BrokenStore {
        fn create_lifecycle(&self, _lifecycle: &Lifecycle) -> Result<(), StoreError> {
            Ok(())
        }
        fn update_lifecycle(
            &self,
            _lifecycle: &Lifecycle,
            _expected: u64,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn load_lifecycle(&self, _run_id: &str) -> Result<Option<Lifecycle>, StoreError> {
            Ok(None)
        }
        fn list_lifecycles(&self, _filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError> {
            Err(StoreError::Io(std::io::Error::other("database is locked")))
        }
        fn summarize_spend(
            &self,
            _window: &flywheel_core::store::SpendWindow,
        ) -> Result<flywheel_core::store::SpendSummary, StoreError> {
            Ok(flywheel_core::store::SpendSummary::default())
        }
    }

    #[test]
    fn actionable_depth_survives_store_errors() {
        let tmp = TempDir::new().unwrap();
        let phase = tmp.path().join("active").join("autopilot");
        write_task(&phase, "a");
        write_task(&phase, "b");
        assert_eq!(actionable_queue_depth(tmp.path(), &BrokenStore).unwrap(), 2);
    }

    const FAKE_PRELUDE: &str = r#"#!/bin/sh
IFS= read -r FIRST_LINE || true
emit() { printf '%s\n' "$1"; }
init() { emit '{"type":"system","subtype":"init","session_id":"sess-auto","model":"claude-fake-1"}'; }
text() { emit '{"type":"assistant","message":{"content":[{"type":"text","text":"'"$1"'"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":2}}}'; }
result() { emit '{"type":"result","subtype":"success","is_error":false,"result":"'"$1"'","num_turns":'"$2"',"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'; }
"#;

    fn fake_agent(dir: &Path, name: &str, body: &str) -> Vec<String> {
        let path = dir.join(name);
        std::fs::write(&path, format!("{FAKE_PRELUDE}{body}\n")).unwrap();
        vec!["/bin/sh".to_owned(), path.to_string_lossy().into_owned()]
    }

    const TEXT_BODY: &str = r#"init
text "scripted agent text"
result "scripted agent text" 1"#;

    const SLEEPING_BODY: &str = r#"init
sleep 60"#;

    #[cfg(target_os = "linux")]
    const PROCESS_TREE_BODY: &str = r#"init
trap 'echo graceful > terminated.marker; exit 143' TERM
(trap '' TERM; exec sleep 300) &
echo $! > grandchild.pid
sleep 60 &
wait $!"#;

    #[cfg(target_os = "linux")]
    fn process_gone(pid: &str) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat
                .rsplit(')')
                .next()
                .is_some_and(|rest| rest.split_whitespace().next() == Some("Z")),
            Err(_) => true,
        }
    }

    #[cfg(target_os = "linux")]
    async fn assert_tree_terminated(dir: &Path) {
        assert!(
            dir.join("terminated.marker").exists(),
            "the runtime never cancelled the agent"
        );
        let pid = std::fs::read_to_string(dir.join("grandchild.pid")).unwrap();
        let pid = pid.trim();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline && !process_gone(pid) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(process_gone(pid), "grandchild {pid} outlived the deadline");
    }

    const STREAMING_BODY: &str = r#"init
while true; do text "still streaming"; sleep 0.01; done"#;

    const WALL_BUDGET: Duration = Duration::from_secs(20);

    #[test]
    fn autopilot_agent_deadline_default_ceiling_is_non_null() {
        let ceiling = DeadlineConfig::default()
            .for_class(DeadlineClass::AutopilotAgent)
            .unwrap();
        assert!(ceiling > 0.0 && ceiling.is_finite());
        assert_eq!(ceiling, DEFAULT_AUTOPILOT_AGENT_SECONDS);
        assert_eq!(
            RepoInvokerOptions::default().deadline_seconds,
            Some(DEFAULT_AUTOPILOT_AGENT_SECONDS)
        );
        assert_eq!(
            SingleSessionOptions::default().deadline_seconds,
            Some(DEFAULT_AUTOPILOT_AGENT_SECONDS)
        );
    }

    #[test]
    fn repo_invoker_configuration_mirrors_the_policy_opt_in() {
        let options = RepoInvokerOptions {
            model: Some("m".to_owned()),
            max_turns: 7,
            command_override: Some(vec!["x".to_owned()]),
            ..RepoInvokerOptions::from_policy(Some("codex"), Some("cli"))
        };
        let invoker = build_repo_invoker("/repo", options);
        let configuration = invoker.configuration();
        assert_eq!(configuration.agent_id, "codex");
        assert_eq!(configuration.model_id.as_deref(), Some("m"));
        assert_eq!(configuration.max_turns, Some(7));
        assert_eq!(configuration.permission_policy, PermissionPolicy::Auto);
        assert_eq!(configuration.option_str("transport"), Some("cli"));
        assert_eq!(configuration.command_override, Some(vec!["x".to_owned()]));
        assert_eq!(invoker.repo_root(), Path::new("/repo"));
        assert_eq!(
            invoker.deadline_seconds(),
            Some(DEFAULT_AUTOPILOT_AGENT_SECONDS)
        );
        let default = build_repo_invoker("/repo", RepoInvokerOptions::from_policy(None, None));
        assert_eq!(default.configuration().agent_id, DEFAULT_AGENT_ID);
        assert!(default.configuration().option("transport").is_none());
    }

    #[tokio::test]
    async fn agents_invoker_returns_agent_text() {
        let tmp = TempDir::new().unwrap();
        let invoker = build_repo_invoker(
            tmp.path(),
            RepoInvokerOptions {
                command_override: Some(fake_agent(tmp.path(), "text.sh", TEXT_BODY)),
                ..RepoInvokerOptions::default()
            },
        );
        assert_eq!(
            invoker.invoke("prompt").await.unwrap(),
            "scripted agent text"
        );
    }

    #[tokio::test]
    async fn agents_invoker_start_failure_is_a_typed_error() {
        let tmp = TempDir::new().unwrap();
        let invoker = build_repo_invoker(
            tmp.path(),
            RepoInvokerOptions {
                agent_id: "no-such-agent".to_owned(),
                ..RepoInvokerOptions::default()
            },
        );
        let err = invoker.invoke("prompt").await.unwrap_err();
        assert!(
            matches!(err, InvokeError::Start(AgentError::UnknownAgent(_))),
            "{err:?}"
        );
        assert!(err.to_string().starts_with("AgentError: "));
    }

    #[tokio::test]
    async fn autopilot_agent_deadline_cancels_authoring_stall() {
        let tmp = TempDir::new().unwrap();
        let invoker = build_repo_invoker(
            tmp.path(),
            RepoInvokerOptions {
                deadline_seconds: Some(0.2),
                command_override: Some(fake_agent(tmp.path(), "sleep.sh", SLEEPING_BODY)),
                ..RepoInvokerOptions::default()
            },
        );
        let started = Instant::now();
        let result = author_findings(&[coverage_finding()], tmp.path(), &invoker).await;
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(result.emitted.is_empty());
        assert_eq!(result.dropped.len(), 1);
        assert!(
            result.dropped[0]
                .reason
                .starts_with("authoring agent error: DeadlineExceeded: deadline of 0.2s exceeded"),
            "{}",
            result.dropped[0].reason
        );
    }

    #[tokio::test]
    async fn autopilot_agent_deadline_cancels_discovery_stall() {
        let tmp = TempDir::new().unwrap();
        let runner = build_single_session_runner(
            tmp.path(),
            &SingleSessionOptions {
                deadline_seconds: Some(0.2),
                command_override: Some(fake_agent(tmp.path(), "sleep.sh", SLEEPING_BODY)),
                ..SingleSessionOptions::default()
            },
        );
        let started = Instant::now();
        let err = run_single_session_discovery(
            tmp.path(),
            Some(&runner),
            &SingleSessionOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(started.elapsed() < WALL_BUDGET);
        match err {
            InvokeError::DeadlineExceeded(exceeded) => assert_eq!(exceeded.ceiling_seconds(), 0.2),
            other => panic!("expected DeadlineExceeded, got {other:?}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn autopilot_invoker_deadline_terminates_the_agent_process_tree() {
        let tmp = TempDir::new().unwrap();
        let invoker = build_repo_invoker(
            tmp.path(),
            RepoInvokerOptions {
                deadline_seconds: Some(0.5),
                command_override: Some(fake_agent(tmp.path(), "tree.sh", PROCESS_TREE_BODY)),
                ..RepoInvokerOptions::default()
            },
        );
        let err = invoker.invoke("prompt").await.unwrap_err();
        match err {
            InvokeError::DeadlineExceeded(exceeded) => assert_eq!(exceeded.ceiling_seconds(), 0.5),
            other => panic!("expected DeadlineExceeded, got {other:?}"),
        }
        assert_tree_terminated(tmp.path()).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn autopilot_discovery_deadline_terminates_the_agent_process_tree() {
        let tmp = TempDir::new().unwrap();
        let runner = build_single_session_runner(
            tmp.path(),
            &SingleSessionOptions {
                deadline_seconds: Some(0.5),
                command_override: Some(fake_agent(tmp.path(), "tree.sh", PROCESS_TREE_BODY)),
                ..SingleSessionOptions::default()
            },
        );
        let err = runner.run("prompt").await.unwrap_err();
        assert!(matches!(err, InvokeError::DeadlineExceeded(_)), "{err:?}");
        assert_tree_terminated(tmp.path()).await;
    }

    #[tokio::test]
    async fn autopilot_agent_deadline_cuts_off_a_forever_streaming_session() {
        let tmp = TempDir::new().unwrap();
        let runner = build_single_session_runner(
            tmp.path(),
            &SingleSessionOptions {
                deadline_seconds: Some(0.2),
                command_override: Some(fake_agent(tmp.path(), "stream.sh", STREAMING_BODY)),
                ..SingleSessionOptions::default()
            },
        );
        let started = Instant::now();
        let err = runner.run("prompt").await.unwrap_err();
        assert!(started.elapsed() < WALL_BUDGET);
        assert!(matches!(err, InvokeError::DeadlineExceeded(_)), "{err:?}");
    }

    #[tokio::test]
    async fn autopilot_agent_deadline_normal_completion_not_tripped() {
        let tmp = TempDir::new().unwrap();
        let script = fake_agent(tmp.path(), "text.sh", TEXT_BODY);
        let runner = build_single_session_runner(
            tmp.path(),
            &SingleSessionOptions {
                command_override: Some(script.clone()),
                ..SingleSessionOptions::default()
            },
        );
        let result = runner.run("prompt").await.unwrap();
        assert_eq!(result.transcript, "scripted agent text");
        assert_eq!(result.signals.session_id.as_deref(), Some("sess-auto"));
        let verdicts = run_single_session_discovery(
            tmp.path(),
            Some(&runner),
            &SingleSessionOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(verdicts.len(), 11);

        let invoker = build_repo_invoker(
            tmp.path(),
            RepoInvokerOptions {
                command_override: Some(script),
                ..RepoInvokerOptions::default()
            },
        );
        assert_eq!(
            invoker.invoke("prompt").await.unwrap(),
            "scripted agent text"
        );
    }

    #[tokio::test]
    async fn unbounded_deadline_is_a_plain_await() {
        let value = bounded(async { 7 }, None).await.unwrap();
        assert_eq!(value, 7);
        let value = bounded(async { 8 }, Some(1.0)).await.unwrap();
        assert_eq!(value, 8);
        let err = bounded(std::future::pending::<()>(), Some(0.01))
            .await
            .unwrap_err();
        assert_eq!(err.ceiling_seconds(), 0.01);
    }

    fn git(repo: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn git_seed_repo(tmp: &TempDir) -> PathBuf {
        let repo = seed_repo(tmp);
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "seed"]);
        repo
    }

    fn values(tiers: &[Tier]) -> Vec<u8> {
        tiers.iter().map(|t| t.value()).collect()
    }

    fn seen_sorted(seen: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
        let mut out = seen.lock().unwrap().clone();
        out.sort_unstable();
        out
    }

    const SUBSET_DISPATCHER_PROMPT: &str = "You are autopilot's discovery dispatcher for the repository at /repo.\n\nTwo tier-relevance subagents are registered: tier-5, tier-10.\n\nUse the Agent tool (a.k.a. Task) to dispatch EVERY one of these 2 subagents exactly once, each with subagent_type set to its key. Tell each subagent to read the repository, judge whether its tier is relevant to THIS codebase, and return its verdict as the fenced JSON block its own instructions define. Dispatch all 2 regardless of your own opinion -- do not skip, merge, or pre-judge any tier. The per-tier tool-results are read directly, so you need not restate them.\n\nAfter all 2 subagents return, emit exactly one final fenced JSON block aggregating every verdict as a safety net:\n```json\n{\"verdicts\": [{\"tier\": 1, \"relevant\": false, \"reason\": \"...\", \"findings\": []}]}\n```";

    #[test]
    fn dispatcher_prompt_for_a_subset_names_only_those_tiers() {
        assert_eq!(
            orchestrator_prompt_for(&repo(), &Tier::ALL),
            GOLDEN_ORCHESTRATOR_PROMPT
        );
        assert_eq!(
            orchestrator_prompt_for(&repo(), &[Tier::CoreFeatureWork, Tier::Documentation]),
            SUBSET_DISPATCHER_PROMPT
        );
    }

    #[test]
    fn digest_rides_after_the_unchanged_tier_and_authoring_prompts() {
        let tier = prompt_with_digest(tier_prompt(Tier::ProductionDown, &repo()), Some("DIGEST"));
        assert_eq!(
            tier,
            format!(
                "{GOLDEN_TIER1_PROMPT}\n\nSHARED REPOSITORY DIGEST (built once this cycle by \
                 autopilot; use it for the repo's layout, manifests, and recent history instead \
                 of re-surveying them, and open files only to confirm specific evidence):\n\
                 <repo-digest>\nDIGEST\n</repo-digest>"
            )
        );
        let mut f = coverage_finding();
        f.evidence.push("src/parser.py:40".to_owned());
        let authoring = prompt_with_digest(authoring_prompt(&f, &repo()), Some("DIGEST"));
        assert!(authoring.starts_with(GOLDEN_AUTHORING_PROMPT));
        assert!(authoring.ends_with("<repo-digest>\nDIGEST\n</repo-digest>"));
    }

    #[test]
    fn single_session_configuration_registers_only_dispatched_tiers_with_the_digest() {
        let options = SingleSessionOptions {
            tiers: vec![Tier::TestCoverage, Tier::Documentation],
            digest: Some("DIGEST".to_owned()),
            ..SingleSessionOptions::default()
        };
        let config = build_single_session_configuration(&repo(), &options);
        let agents = config.adapter_options["agents"].as_object().unwrap();
        assert_eq!(
            agents.keys().cloned().collect::<Vec<_>>(),
            vec!["tier-10", "tier-6"]
        );
        for agent in agents.values() {
            assert!(
                agent["prompt"]
                    .as_str()
                    .unwrap()
                    .ends_with("DIGEST\n</repo-digest>")
            );
        }
    }

    #[test]
    fn subset_collection_ignores_results_for_undispatched_tiers() {
        let collection =
            collect_tier_verdicts_for(&all_tiers_result(), &[Tier::BrokenBuild, Tier::Polish]);
        assert_eq!(
            collection
                .verdicts
                .iter()
                .map(|v| v.tier.value())
                .collect::<Vec<_>>(),
            vec![3, 11]
        );
        assert_eq!(collection.source, CollectSource::ToolResult);
        let missing = collect_tier_verdicts_for(&session_result(Vec::new(), ""), &[Tier::Polish]);
        assert!(missing.verdicts[0].errored);
        assert!(!collection.verdicts[0].errored);
    }

    #[tokio::test]
    async fn discovery_for_a_subset_dispatches_only_those_tiers() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let invoker = library_invoker(seen.clone());
        let verdicts = run_discovery_for(
            &repo(),
            DiscoveryDriver::PerTier(&invoker),
            &[Tier::Polish, Tier::BrokenBuild],
            Some("DIGEST"),
        )
        .await
        .unwrap();
        assert_eq!(
            verdicts.iter().map(|v| v.tier.value()).collect::<Vec<_>>(),
            vec![3, 11]
        );
        assert_eq!(seen_sorted(&seen), vec![3, 11]);
        let none = run_discovery_for(&repo(), DiscoveryDriver::PerTier(&invoker), &[], None)
            .await
            .unwrap();
        assert!(none.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn refill_pass_prefilters_structurally_absent_tiers_and_records_why() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovery = library_invoker(seen.clone());
        let author = tier_task_author();
        let result = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap();
        assert_eq!(seen_sorted(&seen), vec![2, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(
            result
                .prefiltered
                .iter()
                .map(|s| s.tier.value())
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert!(
            result
                .prefiltered
                .iter()
                .all(|s| s.reason.starts_with("structural pre-filter: "))
        );
        assert_eq!(values(&result.not_relevant_tiers), vec![1, 2, 3, 4]);
        assert_eq!(
            result.discovery_cache,
            DiscoveryCacheStatus::Disabled("no cache path configured".to_owned())
        );
        assert_eq!(result.emitted_count(), 1);
    }

    #[tokio::test]
    async fn refill_pass_injects_one_shared_digest_into_discovery_and_authoring() {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let recorded = prompts.clone();
        let discovery = move |prompt: String| {
            let recorded = recorded.clone();
            async move {
                let tier = tier_in_prompt(&prompt);
                recorded.lock().unwrap().push(prompt);
                Ok(library_response(tier))
            }
        };
        let authored = Arc::new(Mutex::new(Vec::<String>::new()));
        let author_log = authored.clone();
        let author = move |prompt: String| {
            let author_log = author_log.clone();
            async move {
                author_log.lock().unwrap().push(prompt);
                Ok(fenced(&json!({"tasks": [authored_entry(
                    "task-x", "pytest tests/test_existing.py", "tests/test_existing.py"
                )]})))
            }
        };
        run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap();
        let digest_of = |prompt: &str| -> String {
            let start = prompt.find("<repo-digest>\n").expect("digest injected");
            prompt[start..].to_owned()
        };
        let discovery_prompts = prompts.lock().unwrap();
        let authoring_prompts = authored.lock().unwrap();
        assert_eq!(discovery_prompts.len(), 9);
        assert_eq!(authoring_prompts.len(), 1);
        let shared = digest_of(&discovery_prompts[0]);
        assert!(shared.contains("tests/ (1 files)"));
        assert!(shared.contains("deployment: none found"));
        for prompt in discovery_prompts.iter().chain(authoring_prompts.iter()) {
            assert_eq!(digest_of(prompt), shared);
        }
    }

    #[tokio::test]
    async fn discovery_cache_reuses_verdicts_until_the_repo_state_changes() {
        let tmp = TempDir::new().unwrap();
        let repo = git_seed_repo(&tmp);
        let tasks_dir = tmp.path().join("tasks");
        let cache_path = tmp.path().join("state/discovery-cache.json");
        let author = tier_task_author();
        let empty_queue = |_: &Path| Ok(0usize);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovery = library_invoker(seen.clone());
        let first = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            queue_depth: Some(&empty_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(first.discovery_cache, DiscoveryCacheStatus::Miss);
        assert_eq!(seen_sorted(&seen), vec![2, 4, 5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(task_ids_in(&tasks_dir), vec!["task-t5"]);
        assert!(cache_path.is_file());

        let panicking = |_prompt: String| async move { panic!("cache hit must not rediscover") };
        let second = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&panicking),
            authoring_invoker: Some(&author),
            queue_depth: Some(&empty_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(second.discovery_cache, DiscoveryCacheStatus::Hit);
        assert_eq!(second.already_authored, vec!["t5-f1"]);
        assert_eq!(values(&second.relevant_tiers), vec![5, 6, 7, 8, 9, 10, 11]);
        assert_eq!(
            second
                .prefiltered
                .iter()
                .map(|s| s.tier.value())
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert_eq!(task_ids_in(&tasks_dir), vec!["task-t5", "task-t6"]);

        let in_repo_tasks = repo.join(".flywheel").join("tasks");
        let third = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&panicking),
            authoring_invoker: Some(&author),
            queue_depth: Some(&empty_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(&in_repo_tasks, &repo)
        })
        .await
        .unwrap();
        assert_eq!(third.discovery_cache, DiscoveryCacheStatus::Hit);
        assert_eq!(third.already_authored, vec!["t5-f1", "t6-f1"]);

        std::fs::write(
            repo.join("tests/test_more.py"),
            "def test_more():\n    pass\n",
        )
        .unwrap();
        git(&repo, &["add", "tests/test_more.py"]);
        git(&repo, &["commit", "-q", "-m", "more"]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovery = library_invoker(seen.clone());
        let moved = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            queue_depth: Some(&empty_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(&tasks_dir, &repo)
        })
        .await
        .unwrap();
        assert_eq!(moved.discovery_cache, DiscoveryCacheStatus::Miss);
        assert!(moved.already_authored.is_empty());
        assert_eq!(seen.lock().unwrap().len(), 9);
    }

    #[tokio::test]
    async fn errored_tier_verdicts_are_not_cached_and_are_rediscovered_alone() {
        let tmp = TempDir::new().unwrap();
        let repo = git_seed_repo(&tmp);
        let cache_path = tmp.path().join("discovery-cache.json");
        let full_queue = |_: &Path| Ok(0usize);
        let dropper = scripted(fenced(&json!({"tasks": [], "dropped": "ungradeable"})));
        let flaky = |prompt: String| async move {
            let tier = tier_in_prompt(&prompt);
            if tier == 5 {
                Err(InvokeError::from("tier 5 agent crashed"))
            } else {
                Ok(library_response(tier))
            }
        };
        let first = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&flaky),
            authoring_invoker: Some(&dropper),
            queue_depth: Some(&full_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap();
        assert_eq!(first.discovery_cache, DiscoveryCacheStatus::Miss);
        assert!(!first.relevant_tiers.contains(&Tier::CoreFeatureWork));

        let seen = Arc::new(Mutex::new(Vec::new()));
        let discovery = library_invoker(seen.clone());
        let second = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&dropper),
            queue_depth: Some(&full_queue),
            discovery_cache: Some(cache_path.clone()),
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap();
        assert_eq!(seen_sorted(&seen), vec![5]);
        assert_eq!(
            second.discovery_cache,
            DiscoveryCacheStatus::Partial {
                reused: vec![
                    Tier::ImminentSevereRisk,
                    Tier::CommittedDeliverables,
                    Tier::TestCoverage,
                    Tier::NonCriticalBugs,
                    Tier::TechDebt,
                    Tier::ObservabilityTooling,
                    Tier::Documentation,
                    Tier::Polish,
                ]
            }
        );
        assert!(second.relevant_tiers.contains(&Tier::CoreFeatureWork));
        assert_eq!(second.dropped.len(), 1);
        assert_eq!(second.dropped[0].finding.id, "t5-f1");
    }

    #[tokio::test]
    async fn cache_is_disabled_by_a_zero_ttl_or_outside_git() {
        let tmp = TempDir::new().unwrap();
        let git_repo = git_seed_repo(&tmp);
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let author = tier_task_author();
        let zero = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            discovery_cache: Some(tmp.path().join("c.json")),
            discovery_cache_ttl_seconds: 0.0,
            ..RefillPassOptions::new(tmp.path().join("tasks-a"), &git_repo)
        })
        .await
        .unwrap();
        assert_eq!(
            zero.discovery_cache,
            DiscoveryCacheStatus::Disabled("discovery_cache_ttl_seconds is 0".to_owned())
        );
        assert!(!tmp.path().join("c.json").exists());

        let plain = TempDir::new().unwrap();
        let plain_repo = seed_repo(&plain);
        let outside = run_refill_pass(RefillPassOptions {
            target_depth: 1,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            discovery_cache: Some(plain.path().join("c.json")),
            ..RefillPassOptions::new(plain.path().join("tasks"), &plain_repo)
        })
        .await
        .unwrap();
        assert_eq!(
            outside.discovery_cache,
            DiscoveryCacheStatus::Disabled("repository has no git HEAD".to_owned())
        );
    }

    fn timed_author(
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
        finished: Arc<Mutex<Vec<u8>>>,
    ) -> impl AutopilotInvoker {
        use std::sync::atomic::Ordering;
        move |prompt: String| {
            let (in_flight, peak, finished) = (in_flight.clone(), peak.clone(), finished.clone());
            async move {
                let start = prompt.find("Finding (Tier ").unwrap() + "Finding (Tier ".len();
                let tier: u8 = prompt[start..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect::<String>()
                    .parse()
                    .unwrap();
                let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                let delay = 30 * u64::from(12 - tier);
                tokio::time::sleep(Duration::from_millis(delay)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                finished.lock().unwrap().push(tier);
                Ok(fenced(&json!({"tasks": [authored_entry(
                    &format!("task-t{tier}"), "pytest tests/test_existing.py", "tests/test_existing.py"
                )]})))
            }
        }
    }

    async fn fan_out_pass(
        concurrency: usize,
        target_depth: i64,
    ) -> (AutopilotPassResult, usize, Vec<u8>) {
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let finished = Arc::new(Mutex::new(Vec::new()));
        let author = timed_author(
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            peak.clone(),
            finished.clone(),
        );
        let result = run_refill_pass(RefillPassOptions {
            target_depth,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            authoring_concurrency: concurrency,
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        })
        .await
        .unwrap();
        let finished = finished.lock().unwrap().clone();
        (
            result,
            peak.load(std::sync::atomic::Ordering::SeqCst),
            finished,
        )
    }

    fn emitted_ids(result: &AutopilotPassResult) -> Vec<&str> {
        result.emitted.iter().map(|e| e.task.id.as_str()).collect()
    }

    #[tokio::test]
    async fn authoring_fans_out_but_emits_in_sequence_order() {
        let (result, peak, finished) = fan_out_pass(3, 3).await;
        assert_eq!(peak, 3);
        assert_eq!(finished, vec![7, 6, 5]);
        assert_eq!(emitted_ids(&result), vec!["task-t5", "task-t6", "task-t7"]);
        assert!(result.emitted_paths[0].ends_with("task-t5.json"));
    }

    #[tokio::test]
    async fn concurrency_one_is_the_serial_loop() {
        let (result, peak, finished) = fan_out_pass(1, 3).await;
        assert_eq!(peak, 1);
        assert_eq!(finished, vec![5, 6, 7]);
        assert_eq!(emitted_ids(&result), vec!["task-t5", "task-t6", "task-t7"]);
    }

    #[tokio::test]
    async fn fan_out_never_launches_more_sessions_than_open_slots() {
        let (result, peak, finished) = fan_out_pass(5, 2).await;
        assert_eq!(peak, 2);
        assert_eq!(finished.len(), 2);
        assert_eq!(emitted_ids(&result), vec!["task-t5", "task-t6"]);
    }

    #[tokio::test]
    async fn cancelling_a_pass_drops_every_in_flight_authoring_session() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Dropped(Arc<AtomicUsize>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let tmp = TempDir::new().unwrap();
        let repo = seed_repo(&tmp);
        let discovery = library_invoker(Arc::new(Mutex::new(Vec::new())));
        let started = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let (s, d) = (started.clone(), dropped.clone());
        let author = move |_prompt: String| {
            let (s, d) = (s.clone(), d.clone());
            async move {
                let _guard = Dropped(d);
                s.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<Result<String, InvokeError>>().await
            }
        };
        let pass = run_refill_pass(RefillPassOptions {
            target_depth: 5,
            discovery_invoker: Some(&discovery),
            authoring_invoker: Some(&author),
            authoring_concurrency: 3,
            ..RefillPassOptions::new(tmp.path().join("tasks"), &repo)
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(200), pass)
                .await
                .is_err()
        );
        assert_eq!(started.load(Ordering::SeqCst), 3);
        assert_eq!(dropped.load(Ordering::SeqCst), 3);
    }
}
