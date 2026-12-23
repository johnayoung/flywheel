use crate::agent::{AgentLaunch, SessionKind};
use crate::util::path_identity;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, SystemTime};

pub const CONFIG_FILE: &str = "hub.toml";
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;
pub const POLL: Duration = Duration::from_secs(1);
pub const DEFAULT_PORT: u16 = crate::cli::DEFAULT_PORT;
pub const MAX_SCROLLBACK_LINES: usize = 1_000_000;
pub const DEFAULT_PLUGIN_CONCURRENCY: usize = 4;
pub const MAX_PLUGIN_CONCURRENCY: usize = 16;
pub const MAX_AGENT_STARTS: usize = 1000;
pub const MAX_START_DEPTH: usize = 20;

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileConfig {
    #[serde(default)]
    pub server: ServerSection,
    #[serde(default)]
    pub sessions: SessionsSection,
    #[serde(default)]
    pub worktrees: WorktreesSection,
    #[serde(default)]
    pub import: ImportSection,
    #[serde(default)]
    pub flywheel: FlywheelSection,
    #[serde(default)]
    pub agents: AgentsSection,
    #[serde(default)]
    pub plugins: PluginsSection,
    #[serde(default)]
    pub recordings: RecordingsSection,
    #[serde(default)]
    pub shares: SharesSection,
    #[serde(default)]
    pub review: ReviewSection,
    #[serde(default)]
    pub queue: QueueSection,
    #[serde(default)]
    pub leases: LeasesSection,
    #[serde(default)]
    pub agent_starts: AgentStartsSection,
    #[serde(default)]
    pub handoff: HandoffSection,
    #[serde(default)]
    pub specs: SpecsSection,
    #[serde(default)]
    pub digest: crate::digest::DigestSection,
    #[serde(default)]
    pub telemetry: TelemetrySection,
    #[serde(default)]
    pub build_budget: BuildBudgetSection,
    #[serde(default)]
    pub build_sweep: BuildSweepSection,
    #[serde(default)]
    pub artifacts: ArtifactsSection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactsSection {
    pub warn_size: Option<SizeSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpecsSection {
    pub models: Option<SpecModelsSection>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SpecModelsSection {
    pub spec: Option<String>,
    pub build: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpecModels {
    pub spec: String,
    pub build: String,
}

impl Default for SpecModels {
    fn default() -> Self {
        Self {
            spec: "opus".into(),
            build: "opus".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRole {
    Worker,
    Spec,
    Build,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoleModels {
    pub worker: Option<String>,
    pub spec: Option<String>,
    pub build: Option<String>,
}

impl RoleModels {
    fn of(&self, role: ModelRole) -> Option<&str> {
        match role {
            ModelRole::Worker => self.worker.as_deref(),
            ModelRole::Spec => self.spec.as_deref(),
            ModelRole::Build => self.build.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildBudgetSection {
    pub enabled: Option<bool>,
    pub jobs: Option<usize>,
    pub test_threads: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BuildSweepSection {
    pub enabled: Option<bool>,
    pub high_watermark: Option<u8>,
    pub low_watermark: Option<u8>,
    pub merged_idle: Option<DurationSetting>,
    pub stale_idle: Option<DurationSetting>,
    pub worktree_idle: Option<DurationSetting>,
    pub roots: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetrySection {
    pub upstream: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSection {
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub public_urls: Option<Vec<String>>,
    pub allow_origins: Option<Vec<String>>,
    pub trusted_proxies: Option<Vec<String>>,
    pub tls: Option<String>,
    pub tls_names: Option<Vec<String>>,
    pub tls_public_names: Option<Vec<String>>,
    pub login_days: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SessionsSection {
    pub scrollback_lines: Option<usize>,
    pub restore: Option<bool>,
    pub agent_resume: Option<bool>,
    pub relaunch_on_upgrade: Option<String>,
    pub lead_instructions: Option<String>,
    pub worker_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreesSection {
    pub branch_prefix: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ImportSection {
    pub root: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlywheelSection {
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsSection {
    pub claude: Option<ClaudeDefaults>,
    pub codex: Option<CodexDefaults>,
    pub gemini: Option<GeminiDefaults>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClaudeDefaults {
    pub model: Option<String>,
    pub permission_mode: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexDefaults {
    pub model: Option<String>,
    pub approval: Option<String>,
    pub sandbox: Option<String>,
    pub worker_model: Option<String>,
    pub spec_model: Option<String>,
    pub build_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GeminiDefaults {
    pub model: Option<String>,
    pub permission_mode: Option<String>,
    pub worker_model: Option<String>,
    pub spec_model: Option<String>,
    pub build_model: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PluginsSection {
    pub enabled: Option<bool>,
    pub max_concurrent: Option<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingsSection {
    pub part_cap: Option<SizeSetting>,
    pub dir_cap: Option<SizeSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SharesSection {
    pub default_expiry: Option<DurationSetting>,
    pub max_expiry: Option<DurationSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewSection {
    pub reviewer: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QueueSection {
    pub typing_quiet: Option<DurationSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeasesSection {
    pub stuck_margin: Option<DurationSetting>,
    pub stuck_after: Option<DurationSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStartsSection {
    pub policy: Option<String>,
    pub max_running: Option<usize>,
    pub max_total: Option<usize>,
    pub max_depth: Option<usize>,
    pub max_hub: Option<usize>,
    pub close_idle_after: Option<DurationSetting>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffSection {
    pub auto: Option<bool>,
    pub soft_pct: Option<u32>,
    pub hard_pct: Option<u32>,
    pub soft_tokens: Option<u64>,
    pub hard_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Handoff {
    pub auto: bool,
    pub soft_pct: u32,
    pub hard_pct: u32,
    pub soft_tokens: Option<u64>,
    pub hard_tokens: Option<u64>,
}

impl Default for Handoff {
    fn default() -> Self {
        Self {
            auto: true,
            soft_pct: 85,
            hard_pct: 95,
            soft_tokens: None,
            hard_tokens: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AgentStarts {
    pub policy: crate::state::StartPolicy,
    pub max_running: usize,
    pub max_total: usize,
    pub max_depth: usize,
    pub max_hub: usize,
    pub close_idle_after: Option<Duration>,
}

impl Default for AgentStarts {
    fn default() -> Self {
        Self {
            policy: crate::state::StartPolicy::Ask,
            max_running: 10,
            max_total: 40,
            max_depth: 3,
            max_hub: 40,
            close_idle_after: Some(Duration::from_secs(3600)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReviewerChoice {
    #[default]
    Other,
    Same,
    Agent(SessionKind),
}

impl Serialize for ReviewerChoice {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl ReviewerChoice {
    pub fn all() -> impl Iterator<Item = Self> {
        [Self::Other, Self::Same]
            .into_iter()
            .chain(SessionKind::agents().map(Self::Agent))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Other => "other",
            Self::Same => "same",
            Self::Agent(kind) => kind.as_str(),
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        Self::all().find(|c| c.as_str() == raw).ok_or_else(|| {
            let known: Vec<&str> = Self::all().map(Self::as_str).collect();
            format!("{raw:?} is not one of {}", known.join(", "))
        })
    }

    pub fn preferred(self, author: SessionKind) -> SessionKind {
        match (self, author) {
            (Self::Agent(kind), _) => kind,
            (Self::Same | Self::Other, SessionKind::Shell) => SessionKind::DEFAULT_AGENT,
            (Self::Same, author) => author,
            (Self::Other, SessionKind::Claude) => SessionKind::Codex,
            (Self::Other, SessionKind::Codex | SessionKind::Gemini) => SessionKind::Claude,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum SizeSetting {
    Bytes(u64),
    Text(String),
}

impl SizeSetting {
    fn bytes(&self) -> Result<u64, String> {
        match self {
            Self::Bytes(n) => Ok(*n),
            Self::Text(text) => crate::record::parse_size(text),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum DurationSetting {
    Seconds(u64),
    Text(String),
}

impl DurationSetting {
    fn duration(&self) -> Result<Duration, String> {
        match self {
            Self::Seconds(n) => crate::share::parse_ttl(&n.to_string()),
            Self::Text(text) => crate::share::parse_ttl(text),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Flags {
    pub bind: Option<IpAddr>,
    pub port: Option<u16>,
    pub public_urls: Vec<String>,
    pub allow_origins: Vec<String>,
    pub trusted_proxies: Vec<IpAddr>,
    pub tls: Option<crate::tls::TlsMode>,
    pub tls_names: Vec<crate::tls::NameSpec>,
    pub tls_public_names: Vec<crate::tls::NameSpec>,
    pub scrollback_lines: Option<usize>,
    pub no_restore: bool,
    pub no_agent_resume: bool,
    pub no_flywheel: bool,
    pub import_root: Option<PathBuf>,
    pub worktree_branch_prefix: Option<String>,
    pub record_part_cap: Option<u64>,
    pub record_dir_cap: Option<u64>,
    pub share_default_expiry: Option<Duration>,
    pub share_max_expiry: Option<Duration>,
    pub login_days: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Flag,
    File,
    Default,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::File => "file",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Apply {
    Live,
    Restart,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AgentDefaults {
    pub claude: AgentLaunch,
    pub codex: AgentLaunch,
    pub gemini: AgentLaunch,
    pub codex_roles: RoleModels,
    pub gemini_roles: RoleModels,
}

impl AgentDefaults {
    pub fn fill(&self, kind: SessionKind, launch: &AgentLaunch) -> AgentLaunch {
        let defaults = match kind {
            SessionKind::Claude => &self.claude,
            SessionKind::Codex => &self.codex,
            SessionKind::Gemini => &self.gemini,
            SessionKind::Shell => return launch.clone(),
        };
        let pick = |given: &Option<String>, fallback: &Option<String>| {
            given
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
                .or_else(|| fallback.clone())
        };
        AgentLaunch {
            model: pick(&launch.model, &defaults.model),
            effort: pick(&launch.effort, &defaults.effort),
            permission_mode: pick(&launch.permission_mode, &defaults.permission_mode),
            approval: pick(&launch.approval, &defaults.approval),
            sandbox: pick(&launch.sandbox, &defaults.sandbox),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tunables {
    pub scrollback_lines: usize,
    pub worktree_branch_prefix: String,
    pub import_root: Option<PathBuf>,
    pub agent_defaults: AgentDefaults,
    pub record_limits: crate::record::RecordLimits,
    pub share_policy: crate::share::SharePolicy,
    pub reviewer: ReviewerChoice,
    pub queue_typing_quiet: Duration,
    pub login_days: u32,
    pub agent_starts: AgentStarts,
    pub handoff: Handoff,
    pub spec_models: SpecModels,
    pub lead_instructions: Option<String>,
    pub worker_model: Option<String>,
}

impl Tunables {
    pub fn role_model(&self, kind: SessionKind, role: ModelRole) -> Option<&str> {
        match kind {
            SessionKind::Claude => match role {
                ModelRole::Worker => self.worker_model.as_deref(),
                ModelRole::Spec => Some(&self.spec_models.spec),
                ModelRole::Build => Some(&self.spec_models.build),
            },
            SessionKind::Codex => self.agent_defaults.codex_roles.of(role),
            SessionKind::Gemini => self.agent_defaults.gemini_roles.of(role),
            SessionKind::Shell => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Effective {
    pub bind: IpAddr,
    pub port: u16,
    pub public_urls: Vec<String>,
    pub allow_origins: Vec<String>,
    pub trusted_proxies: Vec<IpAddr>,
    pub tls: crate::tls::TlsMode,
    pub tls_names: crate::tls::ExtraNames,
    pub scrollback_lines: usize,
    pub restore: bool,
    pub agent_resume: bool,
    pub relaunch_on_upgrade: crate::state::RelaunchMode,
    pub lead_instructions: Option<String>,
    pub worker_model: Option<String>,
    pub worktree_branch_prefix: String,
    pub import_root: Option<PathBuf>,
    pub flywheel: bool,
    pub agent_defaults: AgentDefaults,
    pub plugins_enabled: bool,
    pub plugins_max_concurrent: usize,
    pub record_limits: crate::record::RecordLimits,
    pub share_policy: crate::share::SharePolicy,
    pub reviewer: ReviewerChoice,
    pub queue_typing_quiet: Duration,
    pub lease_stuck: (Duration, Duration),
    pub login_days: u32,
    pub agent_starts: AgentStarts,
    pub handoff: Handoff,
    pub spec_models: SpecModels,
    pub digest: crate::digest::DigestConfig,
    pub telemetry_upstream: Option<String>,
    pub build_budget: crate::budget::BudgetConfig,
    pub build_sweep: crate::sweep::SweepConfig,
    pub build_sweep_roots: Vec<std::path::PathBuf>,
    pub artifacts_warn_bytes: u64,
    sources: Vec<(&'static str, Source)>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub key: &'static str,
    pub value: Value,
    pub source: Source,
    pub apply: Apply,
}

pub const KEYS: &[(&str, Apply)] = &[
    ("server.bind", Apply::Restart),
    ("server.port", Apply::Restart),
    ("server.public_urls", Apply::Restart),
    ("server.allow_origins", Apply::Restart),
    ("server.trusted_proxies", Apply::Restart),
    ("server.tls", Apply::Restart),
    ("server.tls_names", Apply::Restart),
    ("server.tls_public_names", Apply::Restart),
    ("server.login_days", Apply::Live),
    ("sessions.scrollback_lines", Apply::Live),
    ("sessions.restore", Apply::Restart),
    ("sessions.agent_resume", Apply::Restart),
    ("sessions.relaunch_on_upgrade", Apply::Restart),
    ("sessions.lead_instructions", Apply::Live),
    ("sessions.worker_model", Apply::Live),
    ("worktrees.branch_prefix", Apply::Live),
    ("import.root", Apply::Live),
    ("flywheel.enabled", Apply::Restart),
    ("agents.claude.model", Apply::Live),
    ("agents.claude.permission_mode", Apply::Live),
    ("agents.codex.model", Apply::Live),
    ("agents.codex.approval", Apply::Live),
    ("agents.codex.sandbox", Apply::Live),
    ("agents.codex.worker_model", Apply::Live),
    ("agents.codex.spec_model", Apply::Live),
    ("agents.codex.build_model", Apply::Live),
    ("agents.gemini.model", Apply::Live),
    ("agents.gemini.permission_mode", Apply::Live),
    ("agents.gemini.worker_model", Apply::Live),
    ("agents.gemini.spec_model", Apply::Live),
    ("agents.gemini.build_model", Apply::Live),
    ("plugins.enabled", Apply::Live),
    ("plugins.max_concurrent", Apply::Restart),
    ("recordings.part_cap", Apply::Live),
    ("recordings.dir_cap", Apply::Live),
    ("shares.default_expiry", Apply::Live),
    ("shares.max_expiry", Apply::Live),
    ("review.reviewer", Apply::Live),
    ("queue.typing_quiet", Apply::Live),
    ("leases.stuck_margin", Apply::Restart),
    ("leases.stuck_after", Apply::Restart),
    ("agent_starts.policy", Apply::Live),
    ("agent_starts.max_running", Apply::Live),
    ("agent_starts.max_total", Apply::Live),
    ("agent_starts.max_depth", Apply::Live),
    ("agent_starts.max_hub", Apply::Live),
    ("agent_starts.close_idle_after", Apply::Live),
    ("handoff.auto", Apply::Live),
    ("handoff.soft_pct", Apply::Live),
    ("handoff.hard_pct", Apply::Live),
    ("handoff.soft_tokens", Apply::Live),
    ("handoff.hard_tokens", Apply::Live),
    ("specs.models.spec", Apply::Live),
    ("specs.models.build", Apply::Live),
    ("digest.times", Apply::Live),
    ("digest.timezone", Apply::Live),
    ("digest.channels", Apply::Live),
    ("digest.quiet_if_empty", Apply::Live),
    ("telemetry.upstream", Apply::Restart),
    ("build_budget.enabled", Apply::Restart),
    ("build_budget.jobs", Apply::Restart),
    ("build_budget.test_threads", Apply::Restart),
    ("build_sweep.enabled", Apply::Restart),
    ("build_sweep.high_watermark", Apply::Restart),
    ("build_sweep.low_watermark", Apply::Restart),
    ("build_sweep.merged_idle", Apply::Restart),
    ("build_sweep.stale_idle", Apply::Restart),
    ("build_sweep.worktree_idle", Apply::Restart),
    ("build_sweep.roots", Apply::Restart),
    ("artifacts.warn_size", Apply::Restart),
];

impl Effective {
    pub fn source(&self, key: &str) -> Source {
        self.sources
            .iter()
            .find(|(k, _)| *k == key)
            .map_or(Source::Default, |(_, s)| *s)
    }

    pub fn tunables(&self) -> Tunables {
        Tunables {
            scrollback_lines: self.scrollback_lines,
            worktree_branch_prefix: self.worktree_branch_prefix.clone(),
            import_root: self.import_root.clone(),
            agent_defaults: self.agent_defaults.clone(),
            record_limits: self.record_limits,
            share_policy: self.share_policy,
            reviewer: self.reviewer,
            queue_typing_quiet: self.queue_typing_quiet,
            login_days: self.login_days,
            agent_starts: self.agent_starts,
            handoff: self.handoff,
            spec_models: self.spec_models.clone(),
            lead_instructions: self.lead_instructions.clone(),
            worker_model: self.worker_model.clone(),
        }
    }

    pub fn value(&self, key: &str) -> Value {
        let opt = |v: &Option<String>| v.clone().map_or(Value::Null, Value::String);
        match key {
            "server.bind" => json!(self.bind.to_string()),
            "server.port" => json!(self.port),
            "server.public_urls" => json!(self.public_urls),
            "server.allow_origins" => json!(self.allow_origins),
            "server.trusted_proxies" => json!(
                self.trusted_proxies
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ),
            "server.tls" => json!(self.tls.to_string()),
            "server.tls_names" => json!(
                self.tls_names
                    .names()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ),
            "server.tls_public_names" => json!(
                self.tls_names
                    .public()
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
            ),
            "server.login_days" => json!(self.login_days),
            "sessions.scrollback_lines" => json!(self.scrollback_lines),
            "sessions.restore" => json!(self.restore),
            "sessions.agent_resume" => json!(self.agent_resume),
            "sessions.relaunch_on_upgrade" => json!(self.relaunch_on_upgrade.as_str()),
            "sessions.lead_instructions" => opt(&self.lead_instructions),
            "sessions.worker_model" => opt(&self.worker_model),
            "worktrees.branch_prefix" => json!(self.worktree_branch_prefix),
            "import.root" => self
                .import_root
                .as_ref()
                .map_or(Value::Null, |p| json!(p.to_string_lossy())),
            "flywheel.enabled" => json!(self.flywheel),
            "agents.claude.model" => opt(&self.agent_defaults.claude.model),
            "agents.claude.permission_mode" => opt(&self.agent_defaults.claude.permission_mode),
            "agents.codex.model" => opt(&self.agent_defaults.codex.model),
            "agents.codex.approval" => opt(&self.agent_defaults.codex.approval),
            "agents.codex.sandbox" => opt(&self.agent_defaults.codex.sandbox),
            "agents.codex.worker_model" => opt(&self.agent_defaults.codex_roles.worker),
            "agents.codex.spec_model" => opt(&self.agent_defaults.codex_roles.spec),
            "agents.codex.build_model" => opt(&self.agent_defaults.codex_roles.build),
            "agents.gemini.model" => opt(&self.agent_defaults.gemini.model),
            "agents.gemini.permission_mode" => opt(&self.agent_defaults.gemini.permission_mode),
            "agents.gemini.worker_model" => opt(&self.agent_defaults.gemini_roles.worker),
            "agents.gemini.spec_model" => opt(&self.agent_defaults.gemini_roles.spec),
            "agents.gemini.build_model" => opt(&self.agent_defaults.gemini_roles.build),
            "plugins.enabled" => json!(self.plugins_enabled),
            "plugins.max_concurrent" => json!(self.plugins_max_concurrent),
            "recordings.part_cap" => {
                json!(crate::record::format_size(
                    self.record_limits.max_file_bytes
                ))
            }
            "recordings.dir_cap" => {
                json!(crate::record::format_size(
                    self.record_limits.max_total_bytes
                ))
            }
            "shares.default_expiry" => {
                json!(crate::share::format_ttl(self.share_policy.default_ttl))
            }
            "shares.max_expiry" => json!(crate::share::format_ttl(self.share_policy.max_ttl)),
            "review.reviewer" => json!(self.reviewer.as_str()),
            "queue.typing_quiet" => json!(crate::share::format_ttl(self.queue_typing_quiet)),
            "leases.stuck_margin" => json!(crate::share::format_ttl(self.lease_stuck.0)),
            "leases.stuck_after" => json!(crate::share::format_ttl(self.lease_stuck.1)),
            "agent_starts.policy" => json!(self.agent_starts.policy.as_str()),
            "agent_starts.max_running" => json!(self.agent_starts.max_running),
            "agent_starts.max_total" => json!(self.agent_starts.max_total),
            "agent_starts.max_depth" => json!(self.agent_starts.max_depth),
            "agent_starts.max_hub" => json!(self.agent_starts.max_hub),
            "agent_starts.close_idle_after" => json!(
                self.agent_starts
                    .close_idle_after
                    .map_or_else(|| "off".to_owned(), crate::share::format_ttl)
            ),
            "handoff.auto" => json!(self.handoff.auto),
            "handoff.soft_pct" => json!(self.handoff.soft_pct),
            "handoff.hard_pct" => json!(self.handoff.hard_pct),
            "handoff.soft_tokens" => json!(self.handoff.soft_tokens),
            "handoff.hard_tokens" => json!(self.handoff.hard_tokens),
            "specs.models.spec" => json!(self.spec_models.spec),
            "specs.models.build" => json!(self.spec_models.build),
            "digest.times" => json!(self.digest.times_text()),
            "digest.timezone" => json!(self.digest.timezone.name()),
            "digest.channels" => json!(self.digest.channels.names()),
            "digest.quiet_if_empty" => json!(self.digest.quiet_if_empty),
            "telemetry.upstream" => json!(self.telemetry_upstream),
            "build_budget.enabled" => json!(self.build_budget.enabled),
            "build_budget.jobs" => json!(self.build_budget.jobs),
            "build_budget.test_threads" => json!(self.build_budget.test_threads),
            "build_sweep.enabled" => json!(self.build_sweep.enabled),
            "build_sweep.high_watermark" => json!(self.build_sweep.high_watermark),
            "build_sweep.low_watermark" => json!(self.build_sweep.low_watermark),
            "build_sweep.merged_idle" => {
                json!(crate::share::format_ttl(self.build_sweep.merged_idle))
            }
            "build_sweep.stale_idle" => {
                json!(crate::share::format_ttl(self.build_sweep.stale_idle))
            }
            "build_sweep.worktree_idle" => {
                json!(crate::share::format_ttl(self.build_sweep.worktree_idle))
            }
            "build_sweep.roots" => json!(self.build_sweep_roots),
            "artifacts.warn_size" => json!(crate::record::format_size(self.artifacts_warn_bytes)),
            _ => Value::Null,
        }
    }

    pub fn entries(&self) -> Vec<Entry> {
        KEYS.iter()
            .map(|(key, apply)| Entry {
                key,
                value: self.value(key),
                source: self.source(key),
                apply: *apply,
            })
            .collect()
    }

    pub fn pending_restart(&self, running: &Self) -> Vec<&'static str> {
        KEYS.iter()
            .filter(|(key, apply)| {
                *apply == Apply::Restart && self.value(key) != running.value(key)
            })
            .map(|(key, _)| *key)
            .collect()
    }
}

pub fn parse(text: &str) -> Result<FileConfig, String> {
    toml::from_str::<FileConfig>(text).map_err(|e| e.to_string().trim_end().to_owned())
}

pub fn read_file(path: &Path) -> Result<Option<FileConfig>, String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "{} is {} bytes; at most {MAX_CONFIG_BYTES} are read",
            path.display(),
            meta.len()
        ));
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse(&text).map(Some)
}

fn resolve_sweep_roots(
    file: &BuildSweepSection,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> Vec<std::path::PathBuf> {
    const KEY: &str = "build_sweep.roots";
    let Some(roots) = &file.roots else {
        sources.push((KEY, Source::Default));
        return Vec::new();
    };
    sources.push((KEY, Source::File));
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let mut out = Vec::new();
    for raw in roots {
        let path = crate::state::expand_home(Path::new(raw.trim()), home.as_deref());
        if path.is_absolute() && path != Path::new("/") {
            out.push(path);
        } else {
            errors.push(format!(
                "{KEY}: {raw:?} must be an absolute directory (or ~/...), not /"
            ));
        }
    }
    out
}

fn resolve_sweep(
    file: &BuildSweepSection,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> crate::sweep::SweepConfig {
    let default = crate::sweep::SweepConfig::default();
    let source = |set: bool| if set { Source::File } else { Source::Default };
    let mut pct = |key: &'static str, value: Option<u8>, fallback: u8| match value {
        Some(n) if (1..=100).contains(&n) => {
            sources.push((key, Source::File));
            n
        }
        Some(n) => {
            errors.push(format!("{key}: {n} is outside 1..=100"));
            fallback
        }
        None => {
            sources.push((key, Source::Default));
            fallback
        }
    };
    let high = pct(
        "build_sweep.high_watermark",
        file.high_watermark,
        default.high_watermark,
    );
    let low = pct(
        "build_sweep.low_watermark",
        file.low_watermark,
        default.low_watermark,
    );
    if low > high {
        errors.push(format!(
            "build_sweep.low_watermark: {low} is above high_watermark {high}"
        ));
    }
    let mut idle = |key: &'static str, value: Option<&DurationSetting>, fallback: Duration| {
        sources.push((key, source(value.is_some())));
        let Some(value) = value else {
            return fallback;
        };
        let parsed = match value {
            DurationSetting::Seconds(n) => Ok(*n),
            DurationSetting::Text(text) => crate::util::parse_duration(text),
        };
        match parsed {
            Ok(secs) if secs > 0 => Duration::from_secs(secs),
            Ok(_) => {
                errors.push(format!("{key}: must be more than 0"));
                fallback
            }
            Err(why) => {
                errors.push(format!("{key}: {why} (e.g. 1d, 12h, 14d)"));
                fallback
            }
        }
    };
    let merged_idle = idle(
        "build_sweep.merged_idle",
        file.merged_idle.as_ref(),
        default.merged_idle,
    );
    let stale_idle = idle(
        "build_sweep.stale_idle",
        file.stale_idle.as_ref(),
        default.stale_idle,
    );
    let worktree_idle = idle(
        "build_sweep.worktree_idle",
        file.worktree_idle.as_ref(),
        default.worktree_idle,
    );
    sources.push(("build_sweep.enabled", source(file.enabled.is_some())));
    crate::sweep::SweepConfig {
        enabled: file.enabled.unwrap_or(default.enabled),
        high_watermark: high,
        low_watermark: low,
        merged_idle,
        stale_idle,
        worktree_idle,
    }
}

pub fn resolve(
    file: &FileConfig,
    flags: &Flags,
    home: Option<&Path>,
) -> Result<Effective, Vec<String>> {
    let mut errors = Vec::new();
    let mut sources: Vec<(&'static str, Source)> = Vec::new();
    macro_rules! pick {
        ($key:literal, $flag:expr, $file:expr, $default:expr) => {{
            match ($flag, $file) {
                (Some(v), _) => {
                    sources.push(($key, Source::Flag));
                    v
                }
                (None, Some(v)) => {
                    sources.push(($key, Source::File));
                    v
                }
                (None, None) => {
                    sources.push(($key, Source::Default));
                    $default
                }
            }
        }};
    }
    let file_bind =
        file.server
            .bind
            .as_deref()
            .and_then(|raw| match raw.trim().parse::<IpAddr>() {
                Ok(ip) => Some(ip),
                Err(_) => {
                    errors.push(format!(
                        "server.bind: {raw:?} is not an IP address (e.g. 127.0.0.1, ::, 0.0.0.0)"
                    ));
                    None
                }
            });
    let bind = pick!(
        "server.bind",
        flags.bind,
        file_bind,
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    );
    let port = pick!("server.port", flags.port, file.server.port, DEFAULT_PORT);
    let origins = |key: &str, list: &[String], errors: &mut Vec<String>| -> Vec<String> {
        list.iter()
            .filter_map(|raw| match crate::remote::normalize_public_url(raw) {
                Ok(origin) => Some(origin),
                Err(message) => {
                    errors.push(format!("{key}: {message}"));
                    None
                }
            })
            .collect()
    };
    let file_public = file
        .server
        .public_urls
        .as_ref()
        .map(|list| origins("server.public_urls", list, &mut errors));
    let flag_public = (!flags.public_urls.is_empty())
        .then(|| origins("--public-url", &flags.public_urls, &mut errors));
    let public_urls = pick!("server.public_urls", flag_public, file_public, Vec::new());
    let file_origins = file
        .server
        .allow_origins
        .as_ref()
        .map(|list| origins("server.allow_origins", list, &mut errors));
    let flag_origins = (!flags.allow_origins.is_empty()).then(|| flags.allow_origins.clone());
    let allow_origins = pick!(
        "server.allow_origins",
        flag_origins,
        file_origins,
        Vec::new()
    );
    let file_proxies = file.server.trusted_proxies.as_ref().map(|list| {
        list.iter()
            .filter_map(|raw| match raw.trim().parse::<IpAddr>() {
                Ok(ip) => Some(ip),
                Err(_) => {
                    errors.push(format!(
                        "server.trusted_proxies: {raw:?} is not an IP address"
                    ));
                    None
                }
            })
            .collect::<Vec<_>>()
    });
    let flag_proxies = (!flags.trusted_proxies.is_empty()).then(|| flags.trusted_proxies.clone());
    let trusted_proxies = pick!(
        "server.trusted_proxies",
        flag_proxies,
        file_proxies,
        Vec::new()
    );
    let file_tls = file.server.tls.as_deref().and_then(|raw| {
        match crate::tls::parse_mode(raw) {
            Ok(crate::tls::TlsMode::Files { cert, key }) => {
                let fix = |p: PathBuf| {
                    let p = crate::state::expand_home(&p, home);
                    p.is_absolute().then_some(p)
                };
                match (fix(cert), fix(key)) {
                    (Some(cert), Some(key)) => Some(crate::tls::TlsMode::Files { cert, key }),
                    _ => {
                        errors.push(format!(
                            "server.tls: {raw:?}: the certificate and key paths must be absolute (or ~/...)"
                        ));
                        None
                    }
                }
            }
            Ok(mode) => Some(mode),
            Err(message) => {
                errors.push(format!("server.tls: {message}"));
                None
            }
        }
    });
    let tls = pick!(
        "server.tls",
        flags.tls.clone(),
        file_tls,
        crate::tls::TlsMode::Off
    );
    let names_in = |key: &str, list: &[String], errors: &mut Vec<String>| {
        list.iter()
            .filter_map(|raw| match crate::tls::parse_name(raw) {
                Ok(name) => Some(name),
                Err(message) => {
                    errors.push(format!("{key}: {message}"));
                    None
                }
            })
            .collect::<Vec<_>>()
    };
    let file_tls_names = file
        .server
        .tls_names
        .as_ref()
        .map(|list| names_in("server.tls_names", list, &mut errors));
    let flag_tls_names = (!flags.tls_names.is_empty()).then(|| flags.tls_names.clone());
    let tls_names = pick!(
        "server.tls_names",
        flag_tls_names,
        file_tls_names,
        Vec::new()
    );
    let file_public_names = file
        .server
        .tls_public_names
        .as_ref()
        .map(|list| names_in("server.tls_public_names", list, &mut errors));
    let flag_public_names =
        (!flags.tls_public_names.is_empty()).then(|| flags.tls_public_names.clone());
    let tls_public_names = pick!(
        "server.tls_public_names",
        flag_public_names,
        file_public_names,
        Vec::new()
    );
    let tls_key = if flags.tls_names.is_empty() && flags.tls_public_names.is_empty() {
        "server.tls_names"
    } else {
        "--tls-name"
    };
    let tls_names = crate::tls::ExtraNames::new(tls_names, tls_public_names).unwrap_or_else(|e| {
        errors.extend(e.into_iter().map(|m| format!("{tls_key}: {m}")));
        crate::tls::ExtraNames::default()
    });
    let file_scrollback = file.sessions.scrollback_lines.and_then(|n| {
        if (1..=MAX_SCROLLBACK_LINES).contains(&n) {
            Some(n)
        } else {
            errors.push(format!(
                "sessions.scrollback_lines: {n} is outside 1..={MAX_SCROLLBACK_LINES}"
            ));
            None
        }
    });
    let scrollback_lines = pick!(
        "sessions.scrollback_lines",
        flags.scrollback_lines,
        file_scrollback,
        crate::vt::DEFAULT_SCROLLBACK_LINES
    );
    let restore = pick!(
        "sessions.restore",
        flags.no_restore.then_some(false),
        file.sessions.restore,
        true
    );
    let agent_resume = pick!(
        "sessions.agent_resume",
        flags.no_agent_resume.then_some(false),
        file.sessions.agent_resume,
        true
    );
    let file_relaunch = file
        .sessions
        .relaunch_on_upgrade
        .as_deref()
        .and_then(|raw| {
            crate::state::RelaunchMode::parse(raw)
                .map_err(|message| errors.push(format!("sessions.relaunch_on_upgrade: {message}")))
                .ok()
        });
    let relaunch_on_upgrade = pick!(
        "sessions.relaunch_on_upgrade",
        None::<crate::state::RelaunchMode>,
        file_relaunch,
        crate::state::RelaunchMode::default()
    );
    let nonblank = |v: &Option<String>| {
        v.as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(|t| Some(t.to_owned()))
    };
    let lead_instructions = pick!(
        "sessions.lead_instructions",
        None::<Option<String>>,
        nonblank(&file.sessions.lead_instructions),
        None
    );
    let worker_model = pick!(
        "sessions.worker_model",
        None::<Option<String>>,
        nonblank(&file.sessions.worker_model),
        None
    );
    let file_prefix = file.worktrees.branch_prefix.as_deref().and_then(|raw| {
        match crate::git::validate_prefix(raw) {
            Ok(prefix) => Some(prefix),
            Err(message) => {
                errors.push(format!("worktrees.branch_prefix: {message}"));
                None
            }
        }
    });
    let worktree_branch_prefix = pick!(
        "worktrees.branch_prefix",
        flags.worktree_branch_prefix.clone(),
        file_prefix,
        String::new()
    );
    let absolute = |path: PathBuf| std::path::absolute(&path).unwrap_or(path);
    let file_root = file.import.root.as_deref().and_then(|raw| {
        let raw = raw.trim();
        let path = crate::state::expand_home(Path::new(raw), home);
        if raw.is_empty() || !path.is_absolute() {
            errors.push(format!(
                "import.root: {raw:?} must be an absolute path or start with ~/"
            ));
            None
        } else {
            Some(Some(path))
        }
    });
    let flag_root = flags
        .import_root
        .as_ref()
        .map(|root| Some(absolute(crate::state::expand_home(root, home))));
    let import_root = pick!(
        "import.root",
        flag_root,
        file_root,
        home.map(|h| h.join("code"))
    );
    let flywheel = pick!(
        "flywheel.enabled",
        flags.no_flywheel.then_some(false),
        file.flywheel.enabled,
        true
    );
    let claude_file = file.agents.claude.clone().unwrap_or_default();
    let claude = launch_defaults(
        SessionKind::Claude,
        AgentLaunch {
            model: claude_file.model,
            permission_mode: claude_file.permission_mode,
            ..AgentLaunch::default()
        },
        &mut errors,
    );
    let codex_file = file.agents.codex.clone().unwrap_or_default();
    let codex = launch_defaults(
        SessionKind::Codex,
        AgentLaunch {
            model: codex_file.model,
            approval: codex_file.approval,
            sandbox: codex_file.sandbox,
            ..AgentLaunch::default()
        },
        &mut errors,
    );
    let gemini_file = file.agents.gemini.clone().unwrap_or_default();
    let gemini = launch_defaults(
        SessionKind::Gemini,
        AgentLaunch {
            model: gemini_file.model,
            permission_mode: gemini_file.permission_mode,
            ..AgentLaunch::default()
        },
        &mut errors,
    );
    let codex_roles = role_models(
        SessionKind::Codex,
        [
            ("agents.codex.worker_model", codex_file.worker_model),
            ("agents.codex.spec_model", codex_file.spec_model),
            ("agents.codex.build_model", codex_file.build_model),
        ],
        &mut sources,
        &mut errors,
    );
    let gemini_roles = role_models(
        SessionKind::Gemini,
        [
            ("agents.gemini.worker_model", gemini_file.worker_model),
            ("agents.gemini.spec_model", gemini_file.spec_model),
            ("agents.gemini.build_model", gemini_file.build_model),
        ],
        &mut sources,
        &mut errors,
    );
    let field_source = |set: bool| if set { Source::File } else { Source::Default };
    sources.extend([
        ("agents.claude.model", field_source(claude.model.is_some())),
        (
            "agents.claude.permission_mode",
            field_source(claude.permission_mode.is_some()),
        ),
        ("agents.codex.model", field_source(codex.model.is_some())),
        (
            "agents.codex.approval",
            field_source(codex.approval.is_some()),
        ),
        (
            "agents.codex.sandbox",
            field_source(codex.sandbox.is_some()),
        ),
        ("agents.gemini.model", field_source(gemini.model.is_some())),
        (
            "agents.gemini.permission_mode",
            field_source(gemini.permission_mode.is_some()),
        ),
    ]);
    let plugins_enabled = pick!("plugins.enabled", None::<bool>, file.plugins.enabled, true);
    let file_concurrency = file.plugins.max_concurrent.and_then(|n| {
        if (1..=MAX_PLUGIN_CONCURRENCY).contains(&n) {
            Some(n)
        } else {
            errors.push(format!(
                "plugins.max_concurrent: {n} is outside 1..={MAX_PLUGIN_CONCURRENCY}"
            ));
            None
        }
    });
    let plugins_max_concurrent = pick!(
        "plugins.max_concurrent",
        None::<usize>,
        file_concurrency,
        DEFAULT_PLUGIN_CONCURRENCY
    );
    let (record_limits, share_policy) =
        resolve_recordings_and_shares(file, flags, &mut sources, &mut errors);
    let file_reviewer = file.review.reviewer.as_deref().and_then(|raw| {
        ReviewerChoice::parse(raw)
            .map_err(|message| errors.push(format!("review.reviewer: {message}")))
            .ok()
    });
    let reviewer = pick!(
        "review.reviewer",
        None::<ReviewerChoice>,
        file_reviewer,
        ReviewerChoice::Other
    );
    let file_quiet = file.queue.typing_quiet.as_ref().and_then(|setting| {
        let raw = match setting {
            DurationSetting::Seconds(n) => n.to_string(),
            DurationSetting::Text(text) => text.clone(),
        };
        crate::queue::parse_quiet(&raw)
            .map_err(|message| errors.push(format!("queue.typing_quiet: {message}")))
            .ok()
    });
    let queue_typing_quiet = pick!(
        "queue.typing_quiet",
        None::<Duration>,
        file_quiet,
        crate::queue::DEFAULT_TYPING_QUIET
    );
    let lease_span = |key: &str, setting: &Option<DurationSetting>, errors: &mut Vec<String>| {
        let raw = match setting.as_ref()? {
            DurationSetting::Seconds(n) => n.to_string(),
            DurationSetting::Text(text) => text.clone(),
        };
        match crate::lease_cli::parse_span(&raw) {
            Ok(secs) if (1..=86_400).contains(&secs) => Some(Duration::from_secs(u64::from(secs))),
            Ok(_) => {
                errors.push(format!("{key}: {raw:?} is out of range (1s-24h)"));
                None
            }
            Err(message) => {
                errors.push(format!("{key}: {message}"));
                None
            }
        }
    };
    let file_margin = lease_span(
        "leases.stuck_margin",
        &file.leases.stuck_margin,
        &mut errors,
    );
    let file_after = lease_span("leases.stuck_after", &file.leases.stuck_after, &mut errors);
    let lease_stuck = (
        pick!(
            "leases.stuck_margin",
            None::<Duration>,
            file_margin,
            Duration::from_millis(crate::leases::STUCK_MARGIN_MS.unsigned_abs())
        ),
        pick!(
            "leases.stuck_after",
            None::<Duration>,
            file_after,
            Duration::from_millis(crate::leases::DEFAULT_STUCK_MS.unsigned_abs())
        ),
    );
    let agent_starts = resolve_agent_starts(&file.agent_starts, &mut sources, &mut errors);
    let handoff = resolve_handoff(&file.handoff, &mut sources, &mut errors);
    let spec_models = resolve_spec_models(file.specs.models.as_ref(), &mut sources, &mut errors);
    let days_in = |key: &str, days: u32, errors: &mut Vec<String>| {
        use crate::auth::{MAX_LOGIN_DAYS, MIN_LOGIN_DAYS};
        if (MIN_LOGIN_DAYS..=MAX_LOGIN_DAYS).contains(&days) {
            Some(days)
        } else {
            errors.push(format!(
                "{key}: {days} days is out of range ({MIN_LOGIN_DAYS}-{MAX_LOGIN_DAYS})"
            ));
            None
        }
    };
    let file_login_days = file
        .server
        .login_days
        .and_then(|days| days_in("server.login_days", days, &mut errors));
    let flag_login_days = flags
        .login_days
        .and_then(|days| days_in("--login-days", days, &mut errors));
    let login_days = pick!(
        "server.login_days",
        flag_login_days,
        file_login_days,
        crate::auth::DEFAULT_LOGIN_DAYS
    );
    let digest = match crate::digest::DigestConfig::resolve(&file.digest) {
        Ok(digest) => digest,
        Err(found) => {
            errors.extend(found);
            crate::digest::DigestConfig::default()
        }
    };
    let section = &file.digest;
    for (key, set) in [
        ("digest.times", section.times.is_some()),
        ("digest.timezone", section.timezone.is_some()),
        ("digest.channels", section.channels.is_some()),
        ("digest.quiet_if_empty", section.quiet_if_empty.is_some()),
    ] {
        sources.push((key, if set { Source::File } else { Source::Default }));
    }
    let file_upstream = file.telemetry.upstream.as_deref().and_then(|raw| {
        match crate::machines::validate_machine_name(raw) {
            Ok(name) => Some(Some(name)),
            Err(e) => {
                errors.push(format!("telemetry.upstream: {e}"));
                None
            }
        }
    });
    let telemetry_upstream = pick!(
        "telemetry.upstream",
        None::<Option<String>>,
        file_upstream,
        None
    );
    let machine = crate::budget::BudgetConfig::for_threads(crate::budget::threads());
    let budget_count = |key: &str, value: Option<usize>, errors: &mut Vec<String>| {
        value.and_then(|n| {
            if (1..=crate::budget::MAX_JOBS).contains(&n) {
                Some(n)
            } else {
                errors.push(format!(
                    "{key}: {n} is outside 1..={}",
                    crate::budget::MAX_JOBS
                ));
                None
            }
        })
    };
    let file_jobs = budget_count("build_budget.jobs", file.build_budget.jobs, &mut errors);
    let file_test_threads = budget_count(
        "build_budget.test_threads",
        file.build_budget.test_threads,
        &mut errors,
    );
    let build_budget = crate::budget::BudgetConfig {
        enabled: pick!(
            "build_budget.enabled",
            None::<bool>,
            file.build_budget.enabled,
            true
        ),
        jobs: pick!("build_budget.jobs", None::<usize>, file_jobs, machine.jobs),
        test_threads: pick!(
            "build_budget.test_threads",
            None::<usize>,
            file_test_threads,
            machine.test_threads
        ),
    };
    let build_sweep = resolve_sweep(&file.build_sweep, &mut sources, &mut errors);
    let build_sweep_roots = resolve_sweep_roots(&file.build_sweep, &mut sources, &mut errors);
    let file_warn = file
        .artifacts
        .warn_size
        .as_ref()
        .and_then(|s| match s.bytes() {
            Ok(0) => {
                errors.push("artifacts.warn_size: must be more than 0".to_owned());
                None
            }
            Ok(n) => Some(n),
            Err(message) => {
                errors.push(format!("artifacts.warn_size: {message}"));
                None
            }
        });
    let artifacts_warn_bytes = pick!(
        "artifacts.warn_size",
        None::<u64>,
        file_warn,
        crate::artifacts::DEFAULT_WARN_BYTES
    );
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(Effective {
        telemetry_upstream,
        build_budget,
        build_sweep,
        build_sweep_roots,
        artifacts_warn_bytes,
        bind,
        port,
        public_urls,
        allow_origins,
        trusted_proxies,
        tls,
        tls_names,
        scrollback_lines,
        restore,
        agent_resume,
        relaunch_on_upgrade,
        lead_instructions,
        worker_model,
        worktree_branch_prefix,
        import_root,
        flywheel,
        agent_defaults: AgentDefaults {
            claude,
            codex,
            gemini,
            codex_roles,
            gemini_roles,
        },
        plugins_enabled,
        plugins_max_concurrent,
        record_limits,
        share_policy,
        reviewer,
        queue_typing_quiet,
        lease_stuck,
        login_days,
        agent_starts,
        handoff,
        spec_models,
        digest,
        sources,
    })
}

fn role_models(
    kind: SessionKind,
    given: [(&'static str, Option<String>); 3],
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> RoleModels {
    let [worker, spec, build] = given.map(|(key, raw)| {
        let model = raw.map(|m| m.trim().to_owned()).filter(|m| !m.is_empty());
        if let Some(Err(message)) = model
            .as_deref()
            .map(|m| crate::agent::crossing::check_model(kind, m))
        {
            errors.push(format!("{key}: {message}"));
        }
        let source = match &model {
            Some(_) => Source::File,
            None => Source::Default,
        };
        sources.push((key, source));
        model
    });
    RoleModels {
        worker,
        spec,
        build,
    }
}

fn resolve_spec_models(
    section: Option<&SpecModelsSection>,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> SpecModels {
    let given = section.cloned().unwrap_or_default();
    let defaults = SpecModels::default();
    let mut one = |key: &'static str, file: Option<String>, default: String| match file {
        Some(raw) if raw.trim().is_empty() => {
            errors.push(format!("{key}: must not be empty"));
            sources.push((key, Source::File));
            default
        }
        Some(raw) => {
            sources.push((key, Source::File));
            raw.trim().to_owned()
        }
        None => {
            sources.push((key, Source::Default));
            default
        }
    };
    SpecModels {
        spec: one("specs.models.spec", given.spec, defaults.spec),
        build: one("specs.models.build", given.build, defaults.build),
    }
}

const HANDOFF_TOKENS_MIN: u64 = 1_000;
const HANDOFF_TOKENS_MAX: u64 = 100_000_000;

fn resolve_handoff(
    section: &HandoffSection,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> Handoff {
    let defaults = Handoff::default();
    let mut source = |key: &'static str, set: bool| {
        sources.push((key, if set { Source::File } else { Source::Default }));
    };
    source("handoff.auto", section.auto.is_some());
    let mut pct = |key: &'static str, value: Option<u32>, default: u32| {
        source(key, value.is_some());
        match value {
            None => default,
            Some(n) if (1..=100).contains(&n) => n,
            Some(n) => {
                errors.push(format!("{key}: {n} is outside 1..=100"));
                default
            }
        }
    };
    let soft_pct = pct("handoff.soft_pct", section.soft_pct, defaults.soft_pct);
    let hard_pct = pct("handoff.hard_pct", section.hard_pct, defaults.hard_pct);
    let (soft_pct, hard_pct) = if soft_pct > hard_pct {
        errors.push(format!(
            "handoff.soft_pct: {soft_pct} is above handoff.hard_pct {hard_pct}"
        ));
        (defaults.soft_pct, defaults.hard_pct)
    } else {
        (soft_pct, hard_pct)
    };
    let mut tokens = |key: &'static str, value: Option<u64>| {
        source(key, value.is_some());
        match value {
            Some(n) if !(HANDOFF_TOKENS_MIN..=HANDOFF_TOKENS_MAX).contains(&n) => {
                errors.push(format!(
                    "{key}: {n} is outside {HANDOFF_TOKENS_MIN}..={HANDOFF_TOKENS_MAX}"
                ));
                None
            }
            value => value,
        }
    };
    let soft_tokens = tokens("handoff.soft_tokens", section.soft_tokens);
    let hard_tokens = tokens("handoff.hard_tokens", section.hard_tokens);
    let (soft_tokens, hard_tokens) = match (soft_tokens, hard_tokens) {
        (Some(soft), Some(hard)) if soft > hard => {
            errors.push(format!(
                "handoff.soft_tokens: {soft} is above handoff.hard_tokens {hard}"
            ));
            (defaults.soft_tokens, defaults.hard_tokens)
        }
        pair => pair,
    };
    Handoff {
        auto: section.auto.unwrap_or(defaults.auto),
        soft_pct,
        hard_pct,
        soft_tokens,
        hard_tokens,
    }
}

fn resolve_agent_starts(
    section: &AgentStartsSection,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> AgentStarts {
    let defaults = AgentStarts::default();
    let mut source = |key: &'static str, set: bool| {
        sources.push((key, if set { Source::File } else { Source::Default }));
    };
    let policy = match section.policy.as_deref() {
        None => defaults.policy,
        Some(raw) => crate::state::StartPolicy::parse(raw).unwrap_or_else(|message| {
            errors.push(format!("agent_starts.policy: {message}"));
            defaults.policy
        }),
    };
    source("agent_starts.policy", section.policy.is_some());
    let mut bounded = |key: &'static str, value: Option<usize>, max: usize, default: usize| {
        source(key, value.is_some());
        match value {
            None => default,
            Some(n) if (1..=max).contains(&n) => n,
            Some(n) => {
                errors.push(format!("{key}: {n} is outside 1..={max}"));
                default
            }
        }
    };
    AgentStarts {
        policy,
        max_running: bounded(
            "agent_starts.max_running",
            section.max_running,
            MAX_AGENT_STARTS,
            defaults.max_running,
        ),
        max_total: bounded(
            "agent_starts.max_total",
            section.max_total,
            MAX_AGENT_STARTS,
            defaults.max_total,
        ),
        max_depth: bounded(
            "agent_starts.max_depth",
            section.max_depth,
            MAX_START_DEPTH,
            defaults.max_depth,
        ),
        max_hub: bounded(
            "agent_starts.max_hub",
            section.max_hub,
            MAX_AGENT_STARTS,
            defaults.max_hub,
        ),
        close_idle_after: {
            source(
                "agent_starts.close_idle_after",
                section.close_idle_after.is_some(),
            );
            let parsed = match &section.close_idle_after {
                None => Ok(defaults.close_idle_after.map(|d| d.as_secs())),
                Some(DurationSetting::Text(t)) if t.trim().eq_ignore_ascii_case("off") => Ok(None),
                Some(DurationSetting::Seconds(n)) => Ok(Some(*n)),
                Some(DurationSetting::Text(t)) => crate::util::parse_duration(t).map(Some),
            };
            match parsed {
                Ok(None) => None,
                Ok(Some(secs)) if secs > 0 => Some(Duration::from_secs(secs)),
                Ok(Some(_)) => {
                    errors.push(
                        "agent_starts.close_idle_after: must be more than 0 (or \"off\")".into(),
                    );
                    defaults.close_idle_after
                }
                Err(why) => {
                    errors.push(format!(
                        "agent_starts.close_idle_after: {why} (e.g. 30m, 1h, or \"off\")"
                    ));
                    defaults.close_idle_after
                }
            }
        },
    }
}

fn resolve_recordings_and_shares(
    file: &FileConfig,
    flags: &Flags,
    sources: &mut Vec<(&'static str, Source)>,
    errors: &mut Vec<String>,
) -> (crate::record::RecordLimits, crate::share::SharePolicy) {
    use crate::record::{
        DEFAULT_MAX_FILE_BYTES, DEFAULT_MAX_TOTAL_BYTES, MAX_DIR_BYTES, MAX_PART_BYTES,
        MIN_PART_BYTES, RecordLimits, format_size,
    };
    use crate::share::{DEFAULT_TTL, MAX_TTL, SharePolicy, format_ttl};
    let mut pick = |key: &'static str, flag: Option<u64>, file: Option<u64>, default: u64| {
        let (value, source) = match (flag, file) {
            (Some(v), _) => (v, Source::Flag),
            (None, Some(v)) => (v, Source::File),
            (None, None) => (default, Source::Default),
        };
        sources.push((key, source));
        value
    };
    let mut size = |key: &str, setting: &Option<SizeSetting>| {
        setting.as_ref().and_then(|s| match s.bytes() {
            Ok(n) => Some(n),
            Err(message) => {
                errors.push(format!("{key}: {message}"));
                None
            }
        })
    };
    let file_part = size("recordings.part_cap", &file.recordings.part_cap);
    let file_dir = size("recordings.dir_cap", &file.recordings.dir_cap);
    let mut duration = |key: &str, setting: &Option<DurationSetting>| {
        setting.as_ref().and_then(|s| match s.duration() {
            Ok(d) => Some(d.as_secs()),
            Err(message) => {
                errors.push(format!("{key}: {message}"));
                None
            }
        })
    };
    let file_default = duration("shares.default_expiry", &file.shares.default_expiry);
    let file_max = duration("shares.max_expiry", &file.shares.max_expiry);
    let part = pick(
        "recordings.part_cap",
        flags.record_part_cap,
        file_part,
        DEFAULT_MAX_FILE_BYTES,
    );
    let dir = pick(
        "recordings.dir_cap",
        flags.record_dir_cap,
        file_dir,
        DEFAULT_MAX_TOTAL_BYTES,
    );
    let default_ttl = pick(
        "shares.default_expiry",
        flags.share_default_expiry.map(|d| d.as_secs()),
        file_default,
        DEFAULT_TTL.as_secs(),
    );
    let max_ttl = pick(
        "shares.max_expiry",
        flags.share_max_expiry.map(|d| d.as_secs()),
        file_max,
        MAX_TTL.as_secs(),
    );
    if !(MIN_PART_BYTES..=MAX_PART_BYTES).contains(&part) {
        errors.push(format!(
            "recordings.part_cap: {} is outside {}..={}",
            format_size(part),
            format_size(MIN_PART_BYTES),
            format_size(MAX_PART_BYTES)
        ));
    } else if dir < part || dir > MAX_DIR_BYTES {
        errors.push(format!(
            "recordings.dir_cap: {} is outside {}..={} (at least recordings.part_cap)",
            format_size(dir),
            format_size(part),
            format_size(MAX_DIR_BYTES)
        ));
    }
    if default_ttl > max_ttl {
        errors.push(format!(
            "shares.default_expiry: {} is longer than shares.max_expiry ({})",
            format_ttl(Duration::from_secs(default_ttl)),
            format_ttl(Duration::from_secs(max_ttl))
        ));
    }
    (
        RecordLimits {
            max_file_bytes: part,
            max_total_bytes: dir,
        },
        SharePolicy {
            default_ttl: Duration::from_secs(default_ttl),
            max_ttl: Duration::from_secs(max_ttl),
        },
    )
}

fn launch_defaults(
    kind: SessionKind,
    launch: AgentLaunch,
    errors: &mut Vec<String>,
) -> AgentLaunch {
    match launch.validated(kind) {
        Ok(launch) => launch,
        Err(message) => {
            errors.push(format!("agents.{}: {message}", kind.as_str()));
            AgentLaunch::default()
        }
    }
}

pub fn load(state_dir: &Path, flags: &Flags, home: Option<&Path>) -> Result<Effective, String> {
    let path = state_dir.join(CONFIG_FILE);
    let file = read_file(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .unwrap_or_default();
    resolve(&file, flags, home).map_err(|errors| {
        format!(
            "{}: {}",
            path.display(),
            errors.join(&format!("\n{}: ", path.display()))
        )
    })
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}

type Fingerprint = Option<((u64, u64), u64, Option<SystemTime>)>;

fn fingerprint(path: &Path) -> Fingerprint {
    let meta = std::fs::metadata(path).ok()?;
    Some((path_identity(path)?, meta.len(), meta.modified().ok()))
}

#[derive(Debug)]
struct WatchState {
    fingerprint: Fingerprint,
    current: Effective,
    exists: bool,
    error: Option<String>,
    rev: u64,
    loaded_at: chrono::DateTime<chrono::Utc>,
}

pub type ApplyFn = Box<dyn Fn(&Effective) + Send + Sync>;

pub struct ConfigWatch {
    path: PathBuf,
    flags: Flags,
    home: Option<PathBuf>,
    started: Effective,
    state: Mutex<WatchState>,
    appliers: Mutex<Vec<ApplyFn>>,
}

impl std::fmt::Debug for ConfigWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigWatch")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    Invalid(Vec<String>),
    Conflict(String),
    Stale(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reload {
    Unchanged,
    Applied,
    Invalid(String),
}

impl ConfigWatch {
    pub fn open(state_dir: &Path, flags: Flags, home: Option<PathBuf>) -> Result<Self, String> {
        let path = state_dir.join(CONFIG_FILE);
        let print = fingerprint(&path);
        let started = load(state_dir, &flags, home.as_deref())?;
        Ok(Self {
            state: Mutex::new(WatchState {
                fingerprint: print,
                current: started.clone(),
                exists: print.is_some(),
                error: None,
                rev: 1,
                loaded_at: chrono::Utc::now(),
            }),
            path,
            flags,
            home,
            started,
            appliers: Mutex::new(Vec::new()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn started(&self) -> &Effective {
        &self.started
    }

    pub fn current(&self) -> Effective {
        self.lock().current.clone()
    }

    pub fn rev(&self) -> u64 {
        self.lock().rev
    }

    pub fn error(&self) -> Option<String> {
        self.lock().error.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn on_apply(&self, apply: ApplyFn) {
        self.appliers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(apply);
    }

    pub fn reload(&self) -> Reload {
        let print = fingerprint(&self.path);
        {
            let state = self.lock();
            if state.fingerprint == print {
                return Reload::Unchanged;
            }
        }
        let loaded = read_file(&self.path).and_then(|file| {
            resolve(&file.unwrap_or_default(), &self.flags, self.home.as_deref())
                .map_err(|errors| errors.join("; "))
        });
        let mut state = self.lock();
        state.fingerprint = print;
        state.exists = print.is_some();
        state.loaded_at = chrono::Utc::now();
        match loaded {
            Ok(effective) => {
                let changed = effective != state.current || state.error.is_some();
                state.error = None;
                if !changed {
                    return Reload::Unchanged;
                }
                state.current = effective.clone();
                state.rev += 1;
                drop(state);
                for apply in self
                    .appliers
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                {
                    apply(&effective);
                }
                Reload::Applied
            }
            Err(message) => {
                if state.error.as_deref() != Some(&message) {
                    state.error = Some(message.clone());
                    state.rev += 1;
                }
                Reload::Invalid(message)
            }
        }
    }

    pub fn spawn<T: Send + Sync + 'static>(
        self: &Arc<Self>,
        alive: Weak<T>,
        changed: impl Fn(&T, &Reload) + Send + 'static,
    ) -> std::io::Result<()> {
        let watch = Arc::clone(self);
        std::thread::Builder::new()
            .name("hub-config".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(POLL);
                    let Some(owner) = alive.upgrade() else { return };
                    let before = watch.rev();
                    let reload = watch.reload();
                    match &reload {
                        Reload::Unchanged => {}
                        Reload::Applied => {
                            eprintln!("fw hub: reloaded {}", watch.path.display());
                        }
                        Reload::Invalid(message) => {
                            eprintln!(
                                "fw hub: {} is invalid, the last good settings stay: {message}",
                                watch.path.display()
                            );
                        }
                    }
                    if watch.rev() != before {
                        changed(&owner, &reload);
                    }
                }
            })
            .map(|_| ())
    }

    pub fn attach(
        self: &Arc<Self>,
        hub: &Arc<crate::hub::Hub>,
        plugins: Option<Arc<crate::plugins::PluginHost>>,
    ) -> std::io::Result<()> {
        let weak = Arc::downgrade(hub);
        self.on_apply(Box::new(move |effective| {
            if let Some(hub) = weak.upgrade() {
                hub.set_tunables(effective.tunables());
            }
        }));
        if let Some(host) = plugins {
            self.on_apply(Box::new(move |effective| {
                host.set_master(effective.plugins_enabled);
            }));
        }
        let watching = Arc::clone(self);
        self.spawn(Arc::downgrade(hub), move |hub: &crate::hub::Hub, _| {
            hub.emit(crate::hub::HubEvent::Config {
                rev: watching.rev(),
            });
        })
    }

    pub fn write_digest(
        &self,
        rev: Option<u64>,
        change: impl FnOnce(&crate::digest::DigestSection) -> crate::digest::DigestSection,
    ) -> Result<(), WriteError> {
        let _ = self.reload();
        if let Some(rev) = rev
            && rev != self.rev()
        {
            return Err(WriteError::Stale(self.rev()));
        }
        if let Some(error) = self.error() {
            return Err(WriteError::Conflict(format!(
                "{} is invalid; fix it first: {error}",
                self.path.display()
            )));
        }
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => {
                return Err(WriteError::Conflict(format!(
                    "cannot read {}: {e}",
                    self.path.display()
                )));
            }
        };
        let by_hand = |why: String| {
            WriteError::Conflict(format!(
                "cannot rewrite [digest] in {} ({why}); edit it by hand",
                self.path.display()
            ))
        };
        let on_disk = parse(&text).map_err(&by_hand)?;
        let section = &change(&on_disk.digest);
        crate::digest::DigestConfig::resolve(section).map_err(WriteError::Invalid)?;
        let spliced = crate::digest::splice_section(&text, section).map_err(&by_hand)?;
        let file = parse(&spliced).map_err(&by_hand)?;
        if file.digest != *section {
            return Err(by_hand(
                "it sets digest keys outside a [digest] table".to_owned(),
            ));
        }
        resolve(&file, &self.flags, self.home.as_deref())
            .map_err(|errors| by_hand(errors.join("; ")))?;
        crate::util::write_atomic(
            &self.path,
            spliced.as_bytes(),
            crate::util::FileMode::KeepOr(0o600),
        )
        .map_err(|e| WriteError::Conflict(format!("cannot write {}: {e}", self.path.display())))?;
        let _ = self.reload();
        Ok(())
    }

    pub fn view(&self) -> Value {
        let state = self.lock();
        let current = &state.current;
        json!({
            "file": {
                "path": self.path.to_string_lossy(),
                "exists": state.exists,
                "error": state.error,
                "loaded_at": state.loaded_at,
            },
            "rev": state.rev,
            "values": current.entries(),
            "pending_restart": current.pending_restart(&self.started),
            "running": true,
        })
    }
}

pub fn offline_view(state_dir: &Path, home: Option<&Path>) -> Result<Value, String> {
    let path = state_dir.join(CONFIG_FILE);
    let exists = path.exists();
    let effective = load(state_dir, &Flags::default(), home)?;
    Ok(json!({
        "file": {"path": path.to_string_lossy(), "exists": exists, "error": null},
        "values": effective.entries(),
        "pending_restart": [],
        "running": false,
    }))
}

pub const EXAMPLE: &str = r#"[server]
bind = "127.0.0.1"
port = 7420
public_urls = ["https://box.tailnet.ts.net"]
allow_origins = []
trusted_proxies = []
tls = "off"                # "auto", or "/path/cert.pem,/path/key.pem"
tls_names = []             # e.g. ["192.168.0.0/16"]
tls_public_names = []
login_days = 30            # a login lasts this long after its last use

[sessions]
scrollback_lines = 5000
restore = true
agent_resume = true
relaunch_on_upgrade = "safe-points"
lead_instructions = ""
worker_model = ""          # Claude's, e.g. "sonnet"

[worktrees]
branch_prefix = "agent/"

[import]
root = "~/code"

[flywheel]
enabled = true

[agents.claude]            # a launch naming none gets these
model = "opus"
permission_mode = "acceptEdits"
[agents.codex]
model = "gpt-5-codex"
approval = "on-request"
sandbox = "workspace-write"
worker_model = ""          # per role, else model: agent-started workers,
spec_model = ""            # spec authors,
build_model = ""           # and spec builds
[agents.gemini]            # takes the three roles too
model = "gemini-4-carbon-high"

[plugins]
enabled = true
max_concurrent = 4

[recordings]
part_cap = "64MiB"
dir_cap = "1GiB"

[shares]
default_expiry = "1h"
max_expiry = "30d"

[review]
reviewer = "other"         # other | same | claude | codex | gemini

[queue]
typing_quiet = "8s"        # no typing this long before a queue delivers

[leases]                   # stuck: held past max(3x p90, p90 + margin) while one waits
stuck_margin = "10m"
stuck_after = "1h"         # with no history (under 5 released holds)

[agent_starts]             # agents starting agent sessions
policy = "ask"             # ask | allowed | off
max_running = 10           # per starter; max_total: ever
max_total = 40
max_depth = 3              # opened-by chain length
max_hub = 40               # agent-started, hub-wide
close_idle_after = "1h"    # or "off"

[handoff]                  # the hub hands a session to a fresh one at a boundary
auto = true
soft_pct = 85              # context %: warn, then hand off after a finished step
hard_pct = 95              # context %: hand off at any rest
# soft_tokens = 200000     # optional cap: this many tokens if lower than the %
# hard_tokens = 350000

[specs.models]             # Claude's model per role
spec = "opus"
build = "opus"

[digest]                   # scheduled summaries; off until times are set
times = ["08:00", "18:00"] # local times in timezone
timezone = "Europe/Berlin" # IANA name; default the system's
channels = ["push", "browser", "plugin"]
quiet_if_empty = true      # skip a scheduled one with nothing in it

[telemetry]
upstream = "collector"     # the machine that takes this hub's session events

[build_budget]             # one compile-job pool for every session
enabled = true
jobs = 30                  # pool size; default threads - 2
test_threads = 8           # per session; default max(2, threads / 4)

[build_sweep]
enabled = true             # automatic; `fw hub sweep` always works
high_watermark = 90        # % used: sweep down to low_watermark
low_watermark = 85
merged_idle = "1d"
stale_idle = "14d"
worktree_idle = "1d"       # clean, merged worktrees nobody uses go after this
roots = ["~/scratch"]      # also Cargo caches, targets under these

[artifacts]
warn_size = "5GiB"         # flag a session's dir past this
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn home() -> Option<&'static Path> {
        Some(Path::new("/home/u"))
    }

    #[cfg(unix)]
    #[test]
    fn the_example_parses_and_resolves() {
        let file = parse(EXAMPLE).unwrap();
        let effective = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(effective.port, 7420);
        assert_eq!(effective.worktree_branch_prefix, "agent/");
        assert_eq!(effective.import_root, Some(PathBuf::from("/home/u/code")));
        assert_eq!(
            effective.agent_defaults.claude.permission_mode.as_deref(),
            Some("acceptEdits")
        );
        assert_eq!(effective.source("server.port"), Source::File);
        assert_eq!(effective.agent_starts, AgentStarts::default());
        assert_eq!(effective.source("agent_starts.max_hub"), Source::File);
        for (key, _) in KEYS {
            let leaf = key.rsplit('.').next().unwrap();
            assert!(EXAMPLE.contains(&format!("{leaf} =")), "{key}");
        }
    }

    #[test]
    fn handoff_token_caps_are_optional_and_ordered_when_both_set() {
        let e = resolve(&FileConfig::default(), &Flags::default(), home()).unwrap();
        assert_eq!(e.handoff, Handoff::default());
        assert_eq!(e.value("handoff.soft_tokens"), Value::Null);
        assert_eq!(e.value("handoff.hard_pct"), json!(95));
        let e = resolve(
            &parse("[handoff]\nhard_tokens = 300000\n").unwrap(),
            &Flags::default(),
            home(),
        )
        .unwrap();
        assert_eq!(
            (e.handoff.soft_tokens, e.handoff.hard_tokens),
            (None, Some(300_000))
        );
        assert_eq!(e.source("handoff.hard_tokens"), Source::File);
        let file = parse("[handoff]\nsoft_tokens = 400000\nhard_tokens = 300000\n").unwrap();
        let errors = resolve(&file, &Flags::default(), home()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("is above handoff.hard_tokens")),
            "{errors:?}"
        );
        let file = parse("[handoff]\nsoft_tokens = 10\n").unwrap();
        let errors = resolve(&file, &Flags::default(), home()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.contains("handoff.soft_tokens: 10 is outside"))
        );
    }

    #[test]
    fn lead_instructions_and_worker_model_are_unset_when_blank() {
        let e = resolve(&FileConfig::default(), &Flags::default(), home()).unwrap();
        assert_eq!((e.lead_instructions, e.worker_model), (None, None));
        let file = parse(
            "[sessions]\nlead_instructions = \"\"\"\nRun the gate.\n\"\"\"\nworker_model = \"  \"\n",
        )
        .unwrap();
        let e = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(e.lead_instructions.as_deref(), Some("Run the gate."));
        assert_eq!(e.worker_model, None);
        assert_eq!(e.source("sessions.worker_model"), Source::Default);
        let t = e.tunables();
        assert_eq!(t.lead_instructions.as_deref(), Some("Run the gate."));
        assert_eq!(t.worker_model, None);
    }

    #[test]
    fn role_models_are_each_agents_own_and_unset_by_default() {
        let roles = [ModelRole::Worker, ModelRole::Spec, ModelRole::Build];
        let all = |t: &Tunables, kind| roles.map(|r| t.role_model(kind, r).map(str::to_owned));
        let t = resolve(&FileConfig::default(), &Flags::default(), home())
            .unwrap()
            .tunables();
        let opus = Some("opus".to_owned());
        assert_eq!(all(&t, SessionKind::Claude), [None, opus.clone(), opus]);
        for kind in [SessionKind::Codex, SessionKind::Gemini, SessionKind::Shell] {
            assert_eq!(all(&t, kind), [None, None, None]);
        }
        let file = parse(
            "[agents.codex]\nmodel = \"gpt-6-luna\"\nworker_model = \" gpt-6.1-terra \"\nspec_model = \"\"\n\
             [agents.gemini]\nbuild_model = \"gemini-4-carbon-high\"\n",
        )
        .unwrap();
        let e = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(e.value("agents.codex.worker_model"), json!("gpt-6.1-terra"));
        assert_eq!(e.source("agents.codex.worker_model"), Source::File);
        assert_eq!(e.source("agents.codex.spec_model"), Source::Default);
        let t = e.tunables();
        assert_eq!(
            all(&t, SessionKind::Codex),
            [Some("gpt-6.1-terra".into()), None, None]
        );
        assert_eq!(
            all(&t, SessionKind::Gemini),
            [None, None, Some("gemini-4-carbon-high".into())]
        );
        let file = parse("[agents.gemini]\nworker_model = \"sonnet\"\n").unwrap();
        let errors = resolve(&file, &Flags::default(), home()).unwrap_err();
        assert!(
            errors[0].starts_with("agents.gemini.worker_model: "),
            "{errors:?}"
        );
    }

    #[test]
    fn tls_names_take_public_names_only_by_name() {
        let spec = |raw: &str| crate::tls::parse_name(raw).unwrap();
        let file = parse("[server]\ntls_names = [\"hub.lan\", \"192.168.0.0/16\"]\n").unwrap();
        let e = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(
            e.tls_names.names(),
            [spec("hub.lan"), spec("192.168.0.0/16")]
        );
        assert!(e.tls_names.public().is_empty());
        for (file, flags) in [
            (
                parse("[server]\ntls_names = [\"hub.lan\", \"google.com\"]\n").unwrap(),
                Flags::default(),
            ),
            (
                FileConfig::default(),
                Flags {
                    tls_names: vec![spec("example.co.uk")],
                    ..Flags::default()
                },
            ),
        ] {
            let errors = resolve(&file, &flags, home()).unwrap_err();
            assert_eq!(errors.len(), 1, "{errors:?}");
            let key = if flags.tls_names.is_empty() {
                "server.tls_names: "
            } else {
                "--tls-name: "
            };
            assert!(errors[0].starts_with(key), "{errors:?}");
            assert!(
                errors[0].contains("public name") && errors[0].contains(".ts.net"),
                "{errors:?}"
            );
            assert!(errors[0].contains("--tls-allow-public-name"), "{errors:?}");
        }
        let file = parse(
            "[server]\ntls_names = [\"hub.example.com\"]\ntls_public_names = [\"hub.example.com\"]\n",
        )
        .unwrap();
        let e = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(e.tls_names.public(), [spec("hub.example.com")]);
        assert_eq!(
            e.value("server.tls_public_names"),
            json!(["hub.example.com"])
        );
        assert_eq!(e.source("server.tls_public_names"), Source::File);
        let flags = Flags {
            tls_names: vec![spec("8.8.8.8")],
            tls_public_names: vec![spec("8.8.8.8")],
            ..Flags::default()
        };
        let e = resolve(&FileConfig::default(), &flags, home()).unwrap();
        assert_eq!(e.tls_names.public(), [spec("8.8.8.8")]);
        let flags = Flags {
            tls_public_names: vec![spec("google.com")],
            ..Flags::default()
        };
        let errors = resolve(&FileConfig::default(), &flags, home()).unwrap_err();
        assert!(errors[0].contains("not a --tls-name"), "{errors:?}");
    }

    #[test]
    fn flag_beats_file_beats_default() {
        let file = parse("[server]\nport = 7601\nbind = \"0.0.0.0\"\n[sessions]\nscrollback_lines = 900\nrestore = true\n").unwrap();
        let flags = Flags {
            port: Some(7602),
            no_restore: true,
            ..Flags::default()
        };
        let e = resolve(&file, &flags, home()).unwrap();
        assert_eq!((e.port, e.source("server.port")), (7602, Source::Flag));
        assert_eq!(
            (e.bind.to_string(), e.source("server.bind")),
            ("0.0.0.0".to_owned(), Source::File)
        );
        assert_eq!(
            (e.scrollback_lines, e.source("sessions.scrollback_lines")),
            (900, Source::File)
        );
        assert_eq!(
            (e.restore, e.source("sessions.restore")),
            (false, Source::Flag)
        );
        assert_eq!(
            (e.agent_resume, e.source("sessions.agent_resume")),
            (true, Source::Default)
        );
        assert_eq!(e.source("worktrees.branch_prefix"), Source::Default);
        let file =
            parse("[server]\npublic_urls = [\"https://a.example\", \"https://b.example\"]\n")
                .unwrap();
        let flags = Flags {
            public_urls: vec!["https://C.example/".into()],
            ..Flags::default()
        };
        let e = resolve(&file, &flags, home()).unwrap();
        assert_eq!(e.public_urls, vec!["https://c.example".to_owned()]);
    }

    #[test]
    fn the_stuck_lease_thresholds_come_from_the_file_within_bounds() {
        let file = parse("[leases]\nstuck_margin = \"5s\"\nstuck_after = 3\n").unwrap();
        let e = resolve(&file, &Flags::default(), home()).unwrap();
        assert_eq!(
            e.lease_stuck,
            (Duration::from_secs(5), Duration::from_secs(3))
        );
        assert_eq!(e.source("leases.stuck_after"), Source::File);
        let e = resolve(&parse("").unwrap(), &Flags::default(), home()).unwrap();
        assert_eq!(
            e.lease_stuck,
            (Duration::from_secs(600), Duration::from_secs(3600))
        );
        let bad = parse("[leases]\nstuck_margin = \"2d\"\nstuck_after = \"x\"\n").unwrap();
        let errors = resolve(&bad, &Flags::default(), home()).unwrap_err();
        for key in ["leases.stuck_margin", "leases.stuck_after"] {
            assert!(
                errors.iter().any(|e| e.starts_with(key)),
                "{key}: {errors:?}"
            );
        }
    }

    #[test]
    fn every_bad_value_is_reported_with_its_key() {
        let file = parse(
            r#"
[server]
bind = "localhost"
public_urls = ["https://box/path"]
trusted_proxies = ["proxy"]
login_days = 0
[sessions]
scrollback_lines = 0
[worktrees]
branch_prefix = "-x"
[import]
root = "relative/dir"
[agents.claude]
permission_mode = "yolo"
[agents.codex]
approval = "sometimes"
[plugins]
max_concurrent = 99
[agent_starts]
policy = "sometimes"
max_depth = 0
max_hub = 5000
"#,
        )
        .unwrap();
        let errors = resolve(&file, &Flags::default(), home()).unwrap_err();
        for key in [
            "server.bind",
            "server.public_urls",
            "server.trusted_proxies",
            "server.login_days",
            "sessions.scrollback_lines",
            "worktrees.branch_prefix",
            "import.root",
            "agents.claude",
            "agents.codex",
            "plugins.max_concurrent",
            "agent_starts.policy",
            "agent_starts.max_depth",
            "agent_starts.max_hub",
        ] {
            assert!(
                errors.iter().any(|e| e.starts_with(key)),
                "{key} not in {errors:?}"
            );
        }
    }

    #[test]
    fn login_days_is_bounded_and_flag_beats_file() {
        let resolved = |text: &str, flag: Option<u32>| {
            let flags = Flags {
                login_days: flag,
                ..Flags::default()
            };
            resolve(&parse(text).unwrap(), &flags, home())
        };
        let e = resolved("", None).unwrap();
        assert_eq!(e.login_days, crate::auth::DEFAULT_LOGIN_DAYS);
        assert_eq!(e.source("server.login_days"), Source::Default);
        let e = resolved("[server]\nlogin_days = 365\n", None).unwrap();
        assert_eq!(
            (e.login_days, e.source("server.login_days")),
            (365, Source::File)
        );
        assert_eq!(e.value("server.login_days"), json!(365));
        assert_eq!(e.tunables().login_days, 365);
        let e = resolved("[server]\nlogin_days = 365\n", Some(1)).unwrap();
        assert_eq!(
            (e.login_days, e.source("server.login_days")),
            (1, Source::Flag)
        );
        for bad in ["0", "366"] {
            let errors = resolved(&format!("[server]\nlogin_days = {bad}\n"), None).unwrap_err();
            assert!(
                errors.iter().any(|m| m.starts_with("server.login_days:")),
                "{errors:?}"
            );
        }
        assert!(resolved("", Some(0)).is_err());
        assert!(parse("[server]\nlogin_days = -1\n").is_err());
        assert!(parse("[server]\nlogin_days = \"30d\"\n").is_err());
    }

    #[test]
    fn unknown_keys_and_wrong_types_are_refused() {
        let e = parse("[server]\nprot = 1\n").unwrap_err();
        assert!(e.contains("prot"), "{e}");
        let e = parse("[nope]\n").unwrap_err();
        assert!(e.contains("nope"), "{e}");
        let e = parse("[server]\nport = \"x\"\n").unwrap_err();
        assert!(e.contains("port"), "{e}");
        let e = parse("[server]\nport = 70000\n").unwrap_err();
        assert!(e.contains("port"), "{e}");
    }

    #[test]
    fn agent_defaults_fill_only_what_a_launch_leaves_unset() {
        let defaults = AgentDefaults {
            claude: AgentLaunch {
                model: Some("opus".into()),
                permission_mode: Some("plan".into()),
                ..AgentLaunch::default()
            },
            ..AgentDefaults::default()
        };
        let given = AgentLaunch {
            model: Some("sonnet".into()),
            permission_mode: Some("  ".into()),
            ..AgentLaunch::default()
        };
        let filled = defaults.fill(SessionKind::Claude, &given);
        assert_eq!(filled.model.as_deref(), Some("sonnet"));
        assert_eq!(filled.permission_mode.as_deref(), Some("plan"));
        assert_eq!(
            defaults.fill(SessionKind::Shell, &AgentLaunch::default()),
            AgentLaunch::default()
        );
    }

    #[test]
    fn reload_applies_good_edits_and_keeps_the_last_good_on_bad_ones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE);
        std::fs::write(&path, "[worktrees]\nbranch_prefix = \"a/\"\n").unwrap();
        let watch = Arc::new(
            ConfigWatch::open(dir.path(), Flags::default(), Some("/home/u".into())).unwrap(),
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        watch.on_apply(Box::new(move |e| {
            sink.lock().unwrap().push(e.worktree_branch_prefix.clone());
        }));
        assert_eq!(watch.reload(), Reload::Unchanged);
        std::fs::write(
            &path,
            "[worktrees]\nbranch_prefix = \"bb/\"\n[server]\nport = 7690\n",
        )
        .unwrap();
        assert_eq!(watch.reload(), Reload::Applied);
        assert_eq!(watch.current().worktree_branch_prefix, "bb/");
        let view = watch.view();
        assert_eq!(view["pending_restart"], json!(["server.port"]));
        std::fs::write(&path, "[worktrees]\nbranch_prefix = \"..\"\n").unwrap();
        match watch.reload() {
            Reload::Invalid(message) => assert!(message.contains("branch_prefix"), "{message}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(watch.current().worktree_branch_prefix, "bb/");
        assert!(watch.error().is_some());
        assert_eq!(*seen.lock().unwrap(), vec!["bb/".to_owned()]);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(watch.reload(), Reload::Applied);
        assert_eq!(watch.current().worktree_branch_prefix, "");
        assert_eq!(watch.error(), None);
    }

    #[test]
    fn a_start_refuses_an_invalid_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(CONFIG_FILE), "[server]\nport = -1\n").unwrap();
        let e = ConfigWatch::open(dir.path(), Flags::default(), None).unwrap_err();
        assert!(e.contains("hub.toml"), "{e}");
    }

    #[test]
    fn build_sweep_resolves_its_defaults_and_reports_bad_values() {
        let e = resolve(&parse("").unwrap(), &Flags::default(), home()).unwrap();
        assert_eq!(e.build_sweep, crate::sweep::SweepConfig::default());
        assert_eq!(e.value("build_sweep.merged_idle"), json!("1d"));
        assert_eq!(e.source("build_sweep.stale_idle"), Source::Default);
        let text = "[build_sweep]\nenabled = false\nhigh_watermark = 95\nlow_watermark = 70\nstale_idle = \"30d\"\n";
        let e = resolve(&parse(text).unwrap(), &Flags::default(), home()).unwrap();
        assert!(!e.build_sweep.enabled);
        assert_eq!(
            (e.build_sweep.high_watermark, e.build_sweep.low_watermark),
            (95, 70)
        );
        assert_eq!(e.build_sweep.stale_idle, Duration::from_secs(30 * 86_400));
        assert_eq!(e.source("build_sweep.stale_idle"), Source::File);
        let bad =
            "[build_sweep]\nhigh_watermark = 101\nlow_watermark = 80\nmerged_idle = \"soon\"\n";
        let errors = resolve(&parse(bad).unwrap(), &Flags::default(), home()).unwrap_err();
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("build_sweep.high_watermark")),
            "{errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("build_sweep.merged_idle")),
            "{errors:?}"
        );
        let inverted = "[build_sweep]\nhigh_watermark = 80\nlow_watermark = 90\n";
        let errors = resolve(&parse(inverted).unwrap(), &Flags::default(), home()).unwrap_err();
        assert!(errors[0].contains("above high_watermark"), "{errors:?}");
    }
}
