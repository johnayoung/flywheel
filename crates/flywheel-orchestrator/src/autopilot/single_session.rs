use super::{
    DEFAULT_AGENT_ID, DEFAULT_DISCOVERY_MAX_TURNS, DiscoverySessionRunner, InvokeError,
    RUNTIME_TIMEOUT, SessionFuture, Tier, TierVerdict, agent_deadline, extract_json_object,
    parse_tier_verdict, tier_description, tier_prompt, verdict_from_data,
};
use crate::autopilot_context::prompt_with_digest;
use flywheel_agents::{
    AgentConfiguration, AgentRuntime, ExecutionHost, PermissionPolicy, RunOptions, RunRequest,
};
use flywheel_core::agents_invoke::{AgentCredential, completed_run_to_iteration_result};
use flywheel_core::deadline_config::DEFAULT_AUTOPILOT_AGENT_SECONDS;
use flywheel_core::invoker::{IterationResult, ToolResultContent, ToolResultObservation};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const SUBAGENT_TOOL_NAMES: [&str; 2] = ["Agent", "Task"];

pub const SUBAGENT_READONLY_TOOLS: [&str; 3] = ["Read", "Grep", "Glob"];

pub const DEFAULT_DISCOVERY_SUBAGENT_MAX_TURNS: u32 = 8;
pub const DEFAULT_DISCOVERY_SUBAGENT_EFFORT: DiscoveryEffort = DiscoveryEffort::Low;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscoveryEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl DiscoveryEffort {
    pub const fn as_str(self) -> &'static str {
        match self {
            DiscoveryEffort::Low => "low",
            DiscoveryEffort::Medium => "medium",
            DiscoveryEffort::High => "high",
            DiscoveryEffort::Xhigh => "xhigh",
            DiscoveryEffort::Max => "max",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TierAgentDefinition {
    pub description: String,
    pub prompt: String,
    pub tools: Vec<String>,
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub max_turns: u32,
    pub effort: DiscoveryEffort,
    pub permission_mode: String,
}

pub fn tier_agent_key(tier: Tier) -> String {
    format!("tier-{}", tier.value())
}

fn tier_from_agent_key(key: Option<&Value>) -> Option<Tier> {
    let key = key?.as_str()?;
    let value = key.strip_prefix("tier-")?.parse::<i64>().ok()?;
    Tier::from_value(value)
}

pub fn build_tier_agents(
    repo_root: &Path,
    model: Option<&str>,
    max_turns: u32,
    effort: DiscoveryEffort,
) -> BTreeMap<String, TierAgentDefinition> {
    build_tier_agents_for(repo_root, &Tier::ALL, None, model, max_turns, effort)
}

pub fn build_tier_agents_for(
    repo_root: &Path,
    tiers: &[Tier],
    digest: Option<&str>,
    model: Option<&str>,
    max_turns: u32,
    effort: DiscoveryEffort,
) -> BTreeMap<String, TierAgentDefinition> {
    tiers
        .iter()
        .map(|tier| {
            (
                tier_agent_key(*tier),
                TierAgentDefinition {
                    description: format!(
                        "Autopilot relevance triage for tier {} ({}).",
                        tier.value(),
                        tier.name()
                    ),
                    prompt: prompt_with_digest(tier_prompt(*tier, repo_root), digest),
                    tools: SUBAGENT_READONLY_TOOLS
                        .iter()
                        .map(|t| (*t).to_owned())
                        .collect(),
                    mcp_servers: Vec::new(),
                    model: model.map(str::to_owned),
                    max_turns,
                    effort,
                    permission_mode: "bypassPermissions".to_owned(),
                },
            )
        })
        .collect()
}

pub fn orchestrator_prompt(repo_root: &Path) -> String {
    orchestrator_prompt_for(repo_root, &Tier::ALL)
}

fn count_word(n: usize) -> String {
    const WORDS: [&str; 11] = [
        "One", "Two", "Three", "Four", "Five", "Six", "Seven", "Eight", "Nine", "Ten", "Eleven",
    ];
    n.checked_sub(1)
        .and_then(|i| WORDS.get(i))
        .map_or_else(|| n.to_string(), |w| (*w).to_owned())
}

pub fn orchestrator_prompt_for(repo_root: &Path, tiers: &[Tier]) -> String {
    let keys = tiers
        .iter()
        .map(|tier| tier_agent_key(*tier))
        .collect::<Vec<_>>()
        .join(", ");
    let n = tiers.len();
    let word = count_word(n);
    format!(
        "You are autopilot's discovery dispatcher for the repository at {}.\n\n\
         {word} tier-relevance subagents are registered: {keys}.\n\n\
         Use the Agent tool (a.k.a. Task) to dispatch EVERY one of these {n} subagents \
         exactly once, each with subagent_type set to its key. Tell each subagent to \
         read the repository, judge whether its tier is relevant to THIS codebase, and \
         return its verdict as the fenced JSON block its own instructions define. \
         Dispatch all {n} regardless of your own opinion -- do not skip, merge, or \
         pre-judge any tier. The per-tier tool-results are read directly, so you need \
         not restate them.\n\n\
         After all {n} subagents return, emit exactly one final fenced JSON block \
         aggregating every verdict as a safety net:\n\
         ```json\n\
         {{\"verdicts\": [{{\"tier\": 1, \"relevant\": false, \"reason\": \"...\", \
         \"findings\": []}}]}}\n\
         ```",
        repo_root.display(),
    )
}

pub fn dispatches_subagents(agent_id: &str) -> bool {
    flywheel_agents::default_registry()
        .get(agent_id)
        .is_ok_and(|adapter| adapter.descriptor().capabilities.subagents)
}

pub fn direct_prompt_for(repo_root: &Path, tiers: &[Tier], digest: Option<&str>) -> String {
    let remits = tiers
        .iter()
        .map(|tier| {
            let (name, description) = tier_description(*tier);
            format!("- tier {} ({name}): {description}", tier.value())
        })
        .collect::<Vec<_>>()
        .join("\n");
    let n = tiers.len();
    let prompt = format!(
        "You are autopilot's discovery agent for the repository at {}.\n\n\
         Judge each of these {n} tiers for THIS codebase, in order:\n{remits}\n\n\
         Read the repository, but change nothing in it. Relevance is per-codebase: if a tier \
         does not apply, say so -- do not invent work to fill it. For a relevant tier surface \
         zero or more concrete findings, each backed by evidence you actually observed in the \
         repo, and estimate on a 0-10 scale: urgency (how fast cost grows if untouched), \
         importance (value/risk-reduction if done), blocks (how many other efforts it \
         unblocks), effort (cost to do). Set ready=true when the work can start now.\n\n\
         Finish with exactly one fenced JSON block holding one verdict per tier, all {n} of \
         them; a not-relevant verdict carries relevant=false, a reason, and an empty findings \
         list:\n\
         ```json\n\
         {{\"verdicts\": [{{\"tier\": 1, \"relevant\": true, \"reason\": \"one sentence\", \
         \"findings\": [{{\"id\": \"short-slug\", \"title\": \"...\", \"detail\": \"...\", \
         \"evidence\": [\"path:line or observation\"], \"urgency\": 0, \"importance\": 0, \
         \"blocks\": 0, \"effort\": 0, \"ready\": true}}]}}]}}\n\
         ```",
        repo_root.display(),
    );
    prompt_with_digest(prompt, digest)
}

#[derive(Debug, Clone, PartialEq)]
pub struct SingleSessionOptions {
    pub agent_id: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub max_turns: u32,
    pub subagent_max_turns: u32,
    pub subagent_effort: DiscoveryEffort,
    pub deadline_seconds: Option<f64>,
    pub command_override: Option<Vec<String>>,
    pub tiers: Vec<Tier>,
    pub digest: Option<String>,
    pub credential: Option<AgentCredential>,
}

impl Default for SingleSessionOptions {
    fn default() -> Self {
        Self {
            agent_id: DEFAULT_AGENT_ID.to_owned(),
            model: None,
            effort: None,
            max_turns: DEFAULT_DISCOVERY_MAX_TURNS,
            subagent_max_turns: DEFAULT_DISCOVERY_SUBAGENT_MAX_TURNS,
            subagent_effort: DEFAULT_DISCOVERY_SUBAGENT_EFFORT,
            deadline_seconds: Some(DEFAULT_AUTOPILOT_AGENT_SECONDS),
            command_override: None,
            tiers: Tier::ALL.to_vec(),
            digest: None,
            credential: None,
        }
    }
}

pub fn single_session_allowed_tools() -> Vec<String> {
    let mut dispatch: Vec<&str> = SUBAGENT_TOOL_NAMES.to_vec();
    dispatch.sort_unstable();
    dispatch
        .into_iter()
        .chain(SUBAGENT_READONLY_TOOLS)
        .map(str::to_owned)
        .collect()
}

pub fn build_single_session_configuration(
    repo_root: &Path,
    options: &SingleSessionOptions,
) -> AgentConfiguration {
    let mut configuration = AgentConfiguration::new(options.agent_id.as_str());
    configuration.model_id = options.model.clone();
    configuration.reasoning_id = options.effort.clone();
    configuration.max_turns = Some(options.max_turns);
    configuration.permission_policy = PermissionPolicy::Auto;
    configuration.command_override = options.command_override.clone();
    if !dispatches_subagents(&options.agent_id) {
        return configuration;
    }
    let agents = build_tier_agents_for(
        repo_root,
        &options.tiers,
        options.digest.as_deref(),
        options.model.as_deref(),
        options.subagent_max_turns,
        options.subagent_effort,
    );
    configuration.adapter_options.insert(
        "agents".into(),
        serde_json::to_value(&agents).expect("tier agent definitions serialize"),
    );
    configuration.adapter_options.insert(
        "allowed_tools".into(),
        json!(single_session_allowed_tools()),
    );
    configuration
}

pub struct AgentsSingleSessionRunner {
    runtime: Arc<AgentRuntime>,
    host: Option<Arc<dyn ExecutionHost>>,
    configuration: AgentConfiguration,
    credential: Option<AgentCredential>,
    repo_root: PathBuf,
    deadline_seconds: Option<f64>,
}

impl fmt::Debug for AgentsSingleSessionRunner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentsSingleSessionRunner")
            .field("agent_id", &self.configuration.agent_id)
            .field("model_id", &self.configuration.model_id)
            .field("max_turns", &self.configuration.max_turns)
            .field("repo_root", &self.repo_root)
            .field("deadline_seconds", &self.deadline_seconds)
            .finish_non_exhaustive()
    }
}

impl AgentsSingleSessionRunner {
    pub fn with_runtime(mut self, runtime: Arc<AgentRuntime>) -> Self {
        self.runtime = runtime;
        self
    }

    pub fn with_host(mut self, host: Arc<dyn ExecutionHost>) -> Self {
        self.host = Some(host);
        self
    }

    pub fn configuration(&self) -> &AgentConfiguration {
        &self.configuration
    }

    pub fn deadline_seconds(&self) -> Option<f64> {
        self.deadline_seconds
    }
}

impl DiscoverySessionRunner for AgentsSingleSessionRunner {
    fn run<'a>(&'a self, prompt: &'a str) -> SessionFuture<'a> {
        Box::pin(async move {
            let mut configuration = self.configuration.clone();
            if let Some(credential) = &self.credential {
                credential.apply(&mut configuration)?;
            }
            let request = RunRequest {
                prompt: prompt.to_owned(),
                working_directory: self.repo_root.clone(),
                configuration,
                timeout_seconds: self.deadline_seconds,
            };
            let options = RunOptions {
                sink: None,
                host: self.host.clone(),
                approval_resolver: None,
            };
            let completed = agent_deadline(
                self.runtime.run(request, options),
                self.deadline_seconds,
                |outcome| {
                    matches!(
                        outcome,
                        Ok(run) if run.failure.as_ref().is_some_and(|f| f.error_type == RUNTIME_TIMEOUT)
                    )
                },
            )
            .await??;
            Ok(completed_run_to_iteration_result(&completed, Vec::new()))
        })
    }
}

pub fn build_single_session_runner(
    repo_root: impl Into<PathBuf>,
    options: &SingleSessionOptions,
) -> AgentsSingleSessionRunner {
    let repo_root = repo_root.into();
    AgentsSingleSessionRunner {
        runtime: Arc::new(AgentRuntime::new()),
        host: None,
        configuration: build_single_session_configuration(&repo_root, options),
        credential: options.credential.clone(),
        repo_root,
        deadline_seconds: options.deadline_seconds,
    }
}

fn tool_result_text(observation: Option<&ToolResultObservation>) -> Option<String> {
    let observation = observation?;
    if observation.is_error == Some(true) {
        return None;
    }
    match observation.content.as_ref()? {
        ToolResultContent::Text(text) => (!text.is_empty()).then(|| text.clone()),
        ToolResultContent::Blocks(blocks) => {
            let text: String = blocks
                .iter()
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect();
            (!text.is_empty()).then_some(text)
        }
    }
}

fn parse_aggregated_verdicts(text: &str) -> BTreeMap<Tier, TierVerdict> {
    let mut out = BTreeMap::new();
    let Ok(data) = extract_json_object(text) else {
        return out;
    };
    let Some(Value::Array(entries)) = data.get("verdicts") else {
        return out;
    };
    for entry in entries {
        let Value::Object(entry) = entry else {
            continue;
        };
        let Some(tier) = entry
            .get("tier")
            .and_then(Value::as_i64)
            .and_then(Tier::from_value)
        else {
            continue;
        };
        out.insert(tier, verdict_from_data(tier, entry));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectSource {
    ToolResult,
    Aggregated,
    Mixed,
    ErrorFallback,
}

impl CollectSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            CollectSource::ToolResult => COLLECT_SOURCE_TOOL_RESULT,
            CollectSource::Aggregated => COLLECT_SOURCE_AGGREGATED,
            CollectSource::Mixed => COLLECT_SOURCE_MIXED,
            CollectSource::ErrorFallback => COLLECT_SOURCE_ERROR,
        }
    }
}

pub const COLLECT_SOURCE_TOOL_RESULT: &str = "tool_result";
pub const COLLECT_SOURCE_AGGREGATED: &str = "aggregated";
pub const COLLECT_SOURCE_MIXED: &str = "mixed";
pub const COLLECT_SOURCE_ERROR: &str = "error_fallback";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryCollection {
    pub verdicts: Vec<TierVerdict>,
    pub source: CollectSource,
}

pub fn collect_tier_verdicts(result: &IterationResult) -> DiscoveryCollection {
    collect_tier_verdicts_for(result, &Tier::ALL)
}

pub fn collect_tier_verdicts_for(result: &IterationResult, tiers: &[Tier]) -> DiscoveryCollection {
    let tiers: Vec<Tier> = Tier::ALL
        .into_iter()
        .filter(|tier| tiers.contains(tier))
        .collect();
    let mut from_tool: BTreeMap<Tier, TierVerdict> = BTreeMap::new();
    for interaction in &result.signals.tool_interactions {
        if !SUBAGENT_TOOL_NAMES.contains(&interaction.tool_name.as_str()) {
            continue;
        }
        let Some(tier) = tier_from_agent_key(interaction.tool_input.get("subagent_type"))
            .filter(|tier| tiers.contains(tier))
        else {
            continue;
        };
        let verdict = match tool_result_text(interaction.result.as_ref()) {
            Some(text) => parse_tier_verdict(tier, &text),
            None => TierVerdict::errored(tier, "subagent tool-result missing, errored, or empty"),
        };
        from_tool.insert(tier, verdict);
    }

    let missing = tiers.iter().any(|tier| !from_tool.contains_key(tier));
    let mut aggregated = if missing {
        parse_aggregated_verdicts(&result.transcript)
    } else {
        BTreeMap::new()
    };

    let (mut used_tool, mut used_aggregated, mut used_error) = (false, false, false);
    let verdicts = tiers
        .iter()
        .map(|tier| {
            if let Some(verdict) = from_tool.remove(tier) {
                used_tool = true;
                verdict
            } else if let Some(verdict) = aggregated.remove(tier) {
                used_aggregated = true;
                verdict
            } else {
                used_error = true;
                TierVerdict::errored(
                    *tier,
                    "no discovery result for this tier: subagent was not dispatched and no \
                     aggregated verdict was emitted",
                )
            }
        })
        .collect();

    DiscoveryCollection {
        verdicts,
        source: collect_source(used_tool, used_aggregated, used_error),
    }
}

fn collect_source(used_tool: bool, used_aggregated: bool, used_error: bool) -> CollectSource {
    if used_tool && !used_aggregated && !used_error {
        CollectSource::ToolResult
    } else if used_aggregated && !used_tool && !used_error {
        CollectSource::Aggregated
    } else if !used_tool && !used_aggregated {
        CollectSource::ErrorFallback
    } else {
        CollectSource::Mixed
    }
}

fn turn_error(result: &IterationResult) -> String {
    if result.signals.usage_limited {
        return "usage limit reached".to_owned();
    }
    result
        .signals
        .result_subtype
        .clone()
        .or_else(|| result.signals.stop_reason.clone())
        .unwrap_or_else(|| "no reason given".to_owned())
}

pub async fn run_single_session_discovery(
    repo_root: &Path,
    session_runner: Option<&dyn DiscoverySessionRunner>,
    options: &SingleSessionOptions,
) -> Result<Vec<TierVerdict>, InvokeError> {
    let subagents = dispatches_subagents(&options.agent_id);
    let prompt = if subagents {
        orchestrator_prompt_for(repo_root, &options.tiers)
    } else {
        direct_prompt_for(repo_root, &options.tiers, options.digest.as_deref())
    };
    let result = match session_runner {
        Some(runner) => runner.run(&prompt).await?,
        None => {
            build_single_session_runner(repo_root, options)
                .run(&prompt)
                .await?
        }
    };
    if !subagents {
        if let Some(failure) = &result.failure {
            return Err(InvokeError::Other(format!(
                "{}: {}",
                failure.error_type, failure.message
            )));
        }
        if result.signals.result_is_error == Some(true) {
            return Err(InvokeError::Other(format!(
                "the {} discovery turn failed: {}",
                options.agent_id,
                turn_error(&result)
            )));
        }
    }
    Ok(collect_tier_verdicts_for(&result, &options.tiers).verdicts)
}
