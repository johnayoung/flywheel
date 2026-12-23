use crate::account::AccountStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use flywheel_agents::PermissionPolicy;
use flywheel_core::deadline_config::DeadlineConfig;
use flywheel_core::task::Grader;
use flywheel_core::workflow::permission_policy_for;
use serde::{Deserialize, Serialize};

pub const LEGACY_POLICY_FILENAME: &str = "flywheel.toml";

pub const SOURCE_KINDS: [&str; 4] = ["directory", "github", "github_ci", "github_review"];

pub const DEFAULT_GITHUB_LABEL: &str = "flywheel";

pub const DEFAULT_AUTOPILOT_INTERVAL_SECONDS: f64 = 300.0;

pub const DEFAULT_AUTOPILOT_TARGET_DEPTH: i64 = 5;

pub const DEFAULT_AUTOPILOT_LANDING: &str = "merge";

pub const DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY: i64 = 3;

pub const DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS: f64 = 21_600.0;

pub const AUTOPILOT_LANDINGS: [&str; 2] = ["merge", "pr"];

pub const DEFAULT_TRIAGE_INTAKE_LABEL: &str = "flywheel";
pub const DEFAULT_TRIAGE_READY_LABEL: &str = "flywheel:ready";
pub const DEFAULT_TRIAGE_NEEDS_DETAIL_LABEL: &str = "flywheel:needs-detail";
pub const DEFAULT_TRIAGE_INTERVAL_SECONDS: f64 = 300.0;

pub const DEFAULT_WORKER_CONCURRENCY: i64 = 1;

pub const DEFAULT_CHECKPOINT_NUDGE_SECONDS: f64 = 300.0;

pub const DEFAULT_SESSION_PAUSE_CEILING_SECONDS: f64 = 21600.0;

pub const DEFAULT_RECOVERY_AGENT_MAX_TURNS: i64 = 30;

pub const DEFAULT_RECOVERY_AGENT_MAX_WALL_SECONDS: f64 = 900.0;

pub const SUBMIT_STRATEGIES: [&str; 2] = ["merge", "pr"];

pub const SANDBOX_BACKENDS: [&str; 2] = ["worktree", "container"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("{}: {message}", path.display())]
    Read { path: PathBuf, message: String },
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Project(#[from] crate::home::ProjectError),
    #[error("{0}")]
    Config(#[from] crate::config::ConfigError),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxExec {
    pub enabled: bool,
    pub auto_allow: bool,
}

impl Default for SandboxExec {
    fn default() -> Self {
        Self {
            enabled: false,
            auto_allow: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Skills {
    Named(String),
    List(Vec<String>),
}

impl Default for Skills {
    fn default() -> Self {
        Skills::Named("all".to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub skills: Skills,
    pub allowed_tools: Vec<String>,
    pub denied_tools: Vec<String>,
    pub setting_sources: Option<Vec<String>>,
    pub mcp_servers: Vec<String>,
    pub mcp_strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxNetwork {
    pub policy: String,
    pub allow_hosts: Vec<String>,
    pub allow_unix_sockets: Vec<String>,
}

impl Default for SandboxNetwork {
    fn default() -> Self {
        Self {
            policy: "allow".to_string(),
            allow_hosts: Vec::new(),
            allow_unix_sockets: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxEnv {
    pub passthrough: Vec<String>,
    pub set_values: BTreeMap<String, String>,
    pub inherit_home: bool,
}

impl Default for SandboxEnv {
    fn default() -> Self {
        Self {
            passthrough: Vec::new(),
            set_values: BTreeMap::new(),
            inherit_home: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxLimits {
    pub max_turns: i64,
    pub max_retries: i64,
    pub lease_seconds: i64,
    pub wall_clock_seconds: i64,
    pub max_cost_usd: f64,
    pub max_tokens: i64,
    pub rubric_judge_max_turns: Option<i64>,
}

impl Default for SandboxLimits {
    fn default() -> Self {
        Self {
            max_turns: 500,
            max_retries: 1,
            lease_seconds: 300,
            wall_clock_seconds: 0,
            max_cost_usd: 0.0,
            max_tokens: 0,
            rubric_judge_max_turns: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxRetention {
    pub on_done: String,
    pub on_failure: String,
    pub sweep_days: i64,
}

impl Default for SandboxRetention {
    fn default() -> Self {
        Self {
            on_done: "destroy".to_string(),
            on_failure: "park".to_string(),
            sweep_days: 7,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxContainer {
    pub image: String,
    pub model: String,
    pub auth: String,
    pub auth_env: String,
    pub exec_timeout: i64,
    pub egress_network: String,
}

impl Default for SandboxContainer {
    fn default() -> Self {
        Self {
            image: String::new(),
            model: String::new(),
            auth: "auto".to_string(),
            auth_env: String::new(),
            exec_timeout: 1800,
            egress_network: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub backend: String,
    pub permission_mode: String,
    pub exec: SandboxExec,
    pub capabilities: SandboxCapabilities,
    pub network: SandboxNetwork,
    pub env: SandboxEnv,
    pub limits: SandboxLimits,
    pub retention: SandboxRetention,
    pub container: SandboxContainer,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            backend: "worktree".to_string(),
            permission_mode: "bypassPermissions".to_string(),
            exec: SandboxExec::default(),
            capabilities: SandboxCapabilities::default(),
            network: SandboxNetwork::default(),
            env: SandboxEnv::default(),
            limits: SandboxLimits::default(),
            retention: SandboxRetention::default(),
            container: SandboxContainer::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutopilotWeights {
    pub tier: f64,
    pub urgency: f64,
    pub importance: f64,
    pub unblock: f64,
    pub effort: f64,
    pub interrupt_base: f64,
}

impl Default for AutopilotWeights {
    fn default() -> Self {
        Self {
            tier: 10.0,
            urgency: 3.0,
            importance: 3.0,
            unblock: 2.0,
            effort: 1.0,
            interrupt_base: 10_000.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkPolicy {
    pub source_kind: String,
    pub tasks_dir: Option<PathBuf>,
    pub github_repo: Option<String>,
    pub github_label: Option<String>,
    pub github_done_action: String,
    pub github_require_triage_receipt: bool,
    pub github_ci_repo: Option<String>,
    pub github_ci_failure_filter: String,
    pub github_review_repo: Option<String>,
    pub default_graders: Vec<Grader>,
    pub db_path: Option<PathBuf>,
    pub sandbox_root: Option<PathBuf>,
    pub model: Option<String>,
    pub agent_id: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
    pub agent_credential: Option<flywheel_core::agents_invoke::AgentCredential>,
    pub store_backend: String,
    pub execution_capabilities: BTreeSet<String>,
    pub worker_concurrency: i64,
    pub worker_checkpoint_nudge_seconds: f64,
    pub worker_session_pause_ceiling_seconds: f64,
    pub protected_paths: Vec<String>,
    pub submit_strategy: String,
    pub submit_remote: String,
    pub submit_pr_base: Option<String>,
    pub submit_base: Option<String>,
    pub submit_verify: Option<String>,
    pub submit_recovery_agent_max_turns: i64,
    pub submit_recovery_agent_max_wall_seconds: f64,
    pub phase_verify: Option<String>,
    pub sandbox: SandboxPolicy,
    pub harness: Option<crate::harness::Version>,
    pub deadlines: DeadlineConfig,
    pub autopilot_target_depth: i64,
    pub autopilot_landing: String,
    pub autopilot_interval_seconds: f64,
    pub autopilot_weights: Option<AutopilotWeights>,
    pub autopilot_authoring_concurrency: i64,
    pub autopilot_discovery_cache_ttl_seconds: f64,
    pub triage_intake_label: String,
    pub triage_ready_label: String,
    pub triage_needs_detail_label: String,
    pub triage_interval_seconds: f64,
    pub triage_max_per_pass: Option<i64>,
    pub project: Option<ProjectBinding>,
    pub store_dsn: Option<crate::store_registry::Dsn>,
    pub transcript_retention_days: u64,
}

fn default_transcript_retention_days() -> u64 {
    crate::config::DEFAULT_TRANSCRIPT_RETENTION_DAYS.unsigned_abs()
}

impl WorkPolicy {
    pub fn distributed(&self) -> bool {
        self.store_backend == "postgres"
    }

    pub fn held_out_root(&self) -> Option<PathBuf> {
        self.project.as_ref().map(|p| p.paths().held_out())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectBinding {
    pub id: String,
    pub dir: PathBuf,
    pub repo_root: PathBuf,
}

impl ProjectBinding {
    pub fn paths(&self) -> crate::home::ProjectPaths {
        crate::home::ProjectPaths::at(&self.dir)
    }
}

pub const CLAUDE_CODE_AGENT: &str = "claude-code";

impl WorkPolicy {
    pub fn bind_account(&mut self, home: &crate::home::Home) -> Result<(), PolicyError> {
        self.agent_credential = match &self.account {
            Some(name) => Some(
                AccountStore::of_agent(self.agent())
                    .and_then(|store| store.resolve(home, name))
                    .map_err(PolicyError::Invalid)?,
            ),
            None => None,
        };
        Ok(())
    }

    pub fn agent(&self) -> &str {
        self.agent_id
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or(CLAUDE_CODE_AGENT)
    }

    pub fn pause_account(&self) -> String {
        match (&self.account, AccountStore::of_agent(self.agent())) {
            (Some(name), Ok(store)) => store.pause_key(name),
            (Some(name), Err(_)) => name.clone(),
            (None, _) => crate::account::default_pause_key(self.agent()),
        }
    }
}

pub fn pause_account_of(policy: Option<&WorkPolicy>) -> String {
    policy.map_or_else(
        || crate::claims::DEFAULT_PAUSE_ACCOUNT.to_owned(),
        WorkPolicy::pause_account,
    )
}

impl Default for WorkPolicy {
    fn default() -> Self {
        Self {
            source_kind: "directory".to_string(),
            tasks_dir: None,
            github_repo: None,
            github_label: None,
            github_done_action: "comment".to_string(),
            github_require_triage_receipt: false,
            github_ci_repo: None,
            github_ci_failure_filter: "failure".to_string(),
            github_review_repo: None,
            default_graders: Vec::new(),
            db_path: None,
            sandbox_root: None,
            model: None,
            agent_id: None,
            effort: None,
            account: None,
            agent_credential: None,
            store_backend: "sqlite".to_string(),
            execution_capabilities: BTreeSet::new(),
            worker_concurrency: DEFAULT_WORKER_CONCURRENCY,
            worker_checkpoint_nudge_seconds: DEFAULT_CHECKPOINT_NUDGE_SECONDS,
            worker_session_pause_ceiling_seconds: DEFAULT_SESSION_PAUSE_CEILING_SECONDS,
            protected_paths: Vec::new(),
            submit_strategy: "merge".to_string(),
            submit_remote: "origin".to_string(),
            submit_pr_base: None,
            submit_base: None,
            submit_verify: None,
            submit_recovery_agent_max_turns: DEFAULT_RECOVERY_AGENT_MAX_TURNS,
            submit_recovery_agent_max_wall_seconds: DEFAULT_RECOVERY_AGENT_MAX_WALL_SECONDS,
            phase_verify: None,
            sandbox: SandboxPolicy::default(),
            harness: None,
            deadlines: DeadlineConfig::default(),
            autopilot_target_depth: DEFAULT_AUTOPILOT_TARGET_DEPTH,
            autopilot_landing: DEFAULT_AUTOPILOT_LANDING.to_string(),
            autopilot_interval_seconds: DEFAULT_AUTOPILOT_INTERVAL_SECONDS,
            autopilot_weights: None,
            autopilot_authoring_concurrency: DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY,
            autopilot_discovery_cache_ttl_seconds: DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS,
            triage_intake_label: DEFAULT_TRIAGE_INTAKE_LABEL.to_string(),
            triage_ready_label: DEFAULT_TRIAGE_READY_LABEL.to_string(),
            triage_needs_detail_label: DEFAULT_TRIAGE_NEEDS_DETAIL_LABEL.to_string(),
            triage_interval_seconds: DEFAULT_TRIAGE_INTERVAL_SECONDS,
            triage_max_per_pass: None,
            project: None,
            store_dsn: None,
            transcript_retention_days: default_transcript_retention_days(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFlags {
    pub source: Option<String>,
    pub repo: Option<String>,
    pub label: Option<String>,
    pub require_triage_receipt: bool,
    pub sandbox: Option<String>,
    pub image: Option<String>,
    pub agent: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
    pub base: Option<String>,
    pub setting_sources: Option<Vec<String>>,
    pub permission_mode: Option<String>,
}

pub const SETTING_SOURCES: [&str; 3] = ["user", "project", "local"];
pub const PERMISSION_MODES: [&str; 3] = ["bypassPermissions", "plan", "default"];

pub fn parse_effort(raw: &str) -> Result<String, String> {
    let effort = raw.trim();
    if effort.is_empty()
        || !effort
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "--effort must be a level the agent offers (such as low, medium, or high), got {raw:?}"
        ));
    }
    Ok(effort.to_owned())
}

fn valid_repo(repo: &str) -> bool {
    let mut parts = repo.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if !owner.is_empty() && !name.is_empty()
    )
}

impl RunFlags {
    pub fn apply(&self, policy: &mut WorkPolicy) -> Result<(), PolicyError> {
        let invalid = |m: String| Err(PolicyError::Invalid(m));
        let kind = self.source.as_deref().unwrap_or("directory");
        if !SOURCE_KINDS.contains(&kind) {
            return invalid(format!(
                "--source must be one of {}, got {kind:?}",
                SOURCE_KINDS.join(", ")
            ));
        }
        if let Some(repo) = &self.repo
            && !valid_repo(repo)
        {
            return invalid(format!("--repo must be OWNER/NAME, got {repo:?}"));
        }
        if kind == "directory" && self.repo.is_some() {
            return invalid("--repo needs --source github, github_ci, or github_review".into());
        }
        if kind != "github" && (self.label.is_some() || self.require_triage_receipt) {
            return invalid("--label and --require-triage-receipt need --source github".to_owned());
        }
        if kind != "directory" && self.repo.is_none() {
            return invalid(format!("--source {kind} needs --repo OWNER/NAME"));
        }
        policy.source_kind = kind.to_owned();
        match kind {
            "github" => {
                policy.github_repo.clone_from(&self.repo);
                policy.github_label = Some(
                    self.label
                        .clone()
                        .filter(|l| !l.is_empty())
                        .unwrap_or_else(|| DEFAULT_GITHUB_LABEL.to_owned()),
                );
                policy.github_require_triage_receipt = self.require_triage_receipt;
            }
            "github_ci" => policy.github_ci_repo.clone_from(&self.repo),
            "github_review" => policy.github_review_repo.clone_from(&self.repo),
            _ => {}
        }
        let backend = self.sandbox.as_deref().unwrap_or("worktree");
        if !SANDBOX_BACKENDS.contains(&backend) {
            return invalid(format!(
                "--sandbox must be one of {}, got {backend:?}",
                SANDBOX_BACKENDS.join(", ")
            ));
        }
        let agent = self
            .agent
            .as_deref()
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| policy.agent());
        let known = flywheel_agents::default_registry().ids();
        if !known.iter().any(|id| id == agent) {
            return invalid(format!(
                "--agent must be one of {}, got {agent:?}",
                known.join(", ")
            ));
        }
        if let Some(account) = &self.account {
            if backend == "container" && agent == CLAUDE_CODE_AGENT {
                return invalid(
                    "--account is not supported with --sandbox container for Claude Code (its \
                     container login comes from CLAUDE_CODE_OAUTH_TOKEN, `claude login`, or \
                     ANTHROPIC_API_KEY)"
                        .to_owned(),
                );
            }
            AccountStore::of_agent(agent).map_err(PolicyError::Invalid)?;
            crate::account::validate_name(account).map_err(PolicyError::Invalid)?;
        }
        if backend != "container" && self.image.is_some() {
            return invalid("--image needs --sandbox container".to_owned());
        }
        if backend == "container" && self.image.as_deref().is_none_or(str::is_empty) {
            return invalid("--sandbox container needs --image IMAGE".to_owned());
        }
        policy.sandbox.backend = backend.to_owned();
        if let Some(image) = &self.image {
            policy.sandbox.container.image.clone_from(image);
        }
        if let Some(agent) = self.agent.as_deref().filter(|a| !a.is_empty()) {
            policy.agent_id = Some(agent.to_owned());
        }
        if let Some(effort) = &self.effort {
            policy.effort = Some(parse_effort(effort).map_err(PolicyError::Invalid)?);
        }
        policy.account.clone_from(&self.account);
        if let Some(base) = &self.base {
            if base.trim().is_empty() || base.starts_with('-') || base.contains(char::is_whitespace)
            {
                return invalid(format!("--base must name a local branch, got {base:?}"));
            }
            policy.submit_base = Some(base.clone());
        }
        if let Some(sources) = &self.setting_sources {
            if sources.is_empty()
                || sources
                    .iter()
                    .any(|s| !SETTING_SOURCES.contains(&s.as_str()))
            {
                return invalid(format!(
                    "--setting-sources is a comma list of {}, got {:?}",
                    SETTING_SOURCES.join(", "),
                    sources.join(",")
                ));
            }
            policy.sandbox.capabilities.setting_sources = Some(sources.clone());
        }
        if let Some(mode) = &self.permission_mode {
            if !PERMISSION_MODES.contains(&mode.as_str()) {
                return invalid(format!(
                    "--permission-mode must be one of {}, got {mode:?}",
                    PERMISSION_MODES.join(", ")
                ));
            }
            policy.sandbox.permission_mode.clone_from(mode);
        }
        if policy.agent() == flywheel_agents::gemini::AGENT_ID
            && permission_policy_for(&policy.sandbox.permission_mode) == PermissionPolicy::Plan
        {
            return invalid(format!(
                "--permission-mode plan does not work with --agent gemini: {}",
                flywheel_agents::gemini::PLAN_NOT_ENFORCED
            ));
        }
        Ok(())
    }

    pub fn to_argv(&self) -> Vec<String> {
        let mut argv = Vec::new();
        let mut one = |flag: &str, value: &Option<String>| {
            if let Some(value) = value {
                argv.push(format!("{flag}={value}"));
            }
        };
        one("--source", &self.source);
        one("--repo", &self.repo);
        one("--label", &self.label);
        one("--sandbox", &self.sandbox);
        one("--image", &self.image);
        one("--agent", &self.agent);
        one("--effort", &self.effort);
        one("--account", &self.account);
        one("--base", &self.base);
        one(
            "--setting-sources",
            &self.setting_sources.as_ref().map(|s| s.join(",")),
        );
        one("--permission-mode", &self.permission_mode);
        if self.require_triage_receipt {
            argv.push("--require-triage-receipt".to_owned());
        }
        argv
    }
}

pub fn resolve_agent_env(
    env: &SandboxEnv,
    base_environ: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let process_env;
    let environ = match base_environ {
        Some(environ) => environ,
        None => {
            process_env = process_environ();
            &process_env
        }
    };
    let mut overrides: BTreeMap<String, String> = env
        .passthrough
        .iter()
        .filter_map(|name| environ.get(name).map(|v| (name.clone(), v.clone())))
        .collect();
    overrides.extend(env.set_values.iter().map(|(k, v)| (k.clone(), v.clone())));
    overrides
}

pub fn resolve_grader_env(
    env: &SandboxEnv,
    base_environ: Option<&BTreeMap<String, String>>,
) -> Option<BTreeMap<String, String>> {
    let process_env;
    let environ = match base_environ {
        Some(environ) => environ,
        None => {
            process_env = process_environ();
            &process_env
        }
    };
    let overrides = resolve_agent_env(env, Some(environ));
    if env.inherit_home {
        if overrides.is_empty() {
            return None;
        }
        let mut merged = environ.clone();
        merged.extend(overrides);
        return Some(merged);
    }
    Some(overrides)
}

fn process_environ() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

pub fn resolve_sandbox_root(
    configured: Option<&Path>,
    repo_root: &Path,
    default: &Path,
) -> PathBuf {
    match configured {
        None => resolve_nonstrict(default),
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => resolve_nonstrict(&repo_root.join(path)),
    }
}

fn resolve_nonstrict(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let components: Vec<Component<'_>> = absolute.components().collect();
    for split in (1..=components.len()).rev() {
        let prefix: PathBuf = components[..split].iter().collect();
        let Ok(mut out) = fs::canonicalize(&prefix) else {
            continue;
        };
        for component in &components[split..] {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        return out;
    }
    absolute
}

#[cfg(test)]
mod tests {
    use super::*;
    use flywheel_core::agents_invoke::CredentialSource;

    fn environ(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn grader_env_none_when_nothing_to_change() {
        let env = SandboxEnv::default();
        assert_eq!(
            resolve_grader_env(&env, Some(&environ(&[("HOME", "/h")]))),
            None
        );
        assert!(resolve_agent_env(&env, Some(&environ(&[("HOME", "/h")]))).is_empty());
    }

    #[test]
    fn grader_env_merges_overrides_over_ambient_when_inheriting() {
        let env = SandboxEnv {
            passthrough: vec!["CARGO_HOME".into(), "MISSING".into()],
            set_values: BTreeMap::from([("RUSTC_WRAPPER".to_string(), "sccache".to_string())]),
            inherit_home: true,
        };
        let base = environ(&[
            ("HOME", "/h"),
            ("CARGO_HOME", "/c"),
            ("RUSTC_WRAPPER", "old"),
        ]);
        let resolved = resolve_grader_env(&env, Some(&base)).unwrap();
        assert_eq!(
            resolved,
            environ(&[
                ("HOME", "/h"),
                ("CARGO_HOME", "/c"),
                ("RUSTC_WRAPPER", "sccache")
            ])
        );
        assert_eq!(
            resolve_agent_env(&env, Some(&base)),
            environ(&[("CARGO_HOME", "/c"), ("RUSTC_WRAPPER", "sccache")])
        );
    }

    #[test]
    fn grader_env_scopes_to_declared_values_when_not_inheriting() {
        let env = SandboxEnv {
            passthrough: vec!["PATH".into()],
            set_values: BTreeMap::new(),
            inherit_home: false,
        };
        let base = environ(&[("PATH", "/bin"), ("SECRET", "x")]);
        assert_eq!(
            resolve_grader_env(&env, Some(&base)),
            Some(environ(&[("PATH", "/bin")]))
        );
        let bare = SandboxEnv {
            inherit_home: false,
            ..SandboxEnv::default()
        };
        assert_eq!(
            resolve_grader_env(&bare, Some(&base)),
            Some(BTreeMap::new())
        );
    }

    #[test]
    fn sandbox_root_default_relative_and_absolute() {
        let dir = tempfile::tempdir().unwrap();
        let repo = fs::canonicalize(dir.path()).unwrap();
        let home_default = repo.join("home").join("worktrees");
        assert_eq!(
            resolve_sandbox_root(None, &repo, &home_default),
            home_default
        );
        assert_eq!(
            resolve_sandbox_root(Some(Path::new("wt/../boxes")), &repo, &home_default),
            repo.join("boxes")
        );
        assert_eq!(
            resolve_sandbox_root(Some(Path::new("/abs/root")), &repo, &home_default),
            PathBuf::from("/abs/root")
        );
    }

    fn applied(flags: RunFlags) -> Result<WorkPolicy, String> {
        let mut policy = WorkPolicy::default();
        flags.apply(&mut policy).map_err(|e| e.to_string())?;
        Ok(policy)
    }

    #[test]
    fn no_flags_keep_the_directory_source_and_worktree_backend() {
        let policy = applied(RunFlags::default()).unwrap();
        assert_eq!(policy, WorkPolicy::default());
    }

    #[test]
    fn a_plan_worker_is_refused_for_the_agent_that_cannot_enforce_it() {
        let flags = |agent: Option<&str>, mode: &str| RunFlags {
            agent: agent.map(str::to_owned),
            permission_mode: Some(mode.into()),
            ..RunFlags::default()
        };
        let err = applied(flags(Some("gemini"), "plan")).unwrap_err();
        assert!(err.contains("--permission-mode plan"), "{err}");
        assert!(
            err.contains(flywheel_agents::gemini::PLAN_NOT_ENFORCED),
            "{err}"
        );
        for (agent, mode) in [
            (None, "plan"),
            (Some("claude-code"), "plan"),
            (Some("codex"), "plan"),
            (Some("gemini"), "default"),
            (Some("gemini"), "bypassPermissions"),
        ] {
            applied(flags(agent, mode)).unwrap();
        }
        let mut set_before = WorkPolicy {
            agent_id: Some("gemini".into()),
            ..WorkPolicy::default()
        };
        set_before.sandbox.permission_mode = "plan".into();
        RunFlags::default().apply(&mut set_before).unwrap_err();
    }

    #[test]
    fn an_agent_with_no_adapter_is_refused_from_the_flag_and_from_the_policy() {
        let known = "claude-code, codex, gemini";
        for name in ["nonsense", "claude"] {
            let flags = RunFlags {
                agent: Some(name.into()),
                account: Some("work".into()),
                ..RunFlags::default()
            };
            let err = applied(flags).unwrap_err();
            assert!(err.contains(known) && err.contains(name), "{err}");
            let mut held = WorkPolicy {
                agent_id: Some(name.into()),
                ..WorkPolicy::default()
            };
            let err = RunFlags::default().apply(&mut held).unwrap_err();
            assert!(err.to_string().contains(known), "{err}");
            let codex = RunFlags {
                agent: Some("codex".into()),
                ..RunFlags::default()
            };
            codex.apply(&mut held).unwrap();
            assert_eq!(held.agent(), "codex");
        }
    }

    #[test]
    fn github_flags_select_the_issue_source() {
        let policy = applied(RunFlags {
            source: Some("github".into()),
            repo: Some("octo/widgets".into()),
            require_triage_receipt: true,
            ..RunFlags::default()
        })
        .unwrap();
        assert_eq!(policy.source_kind, "github");
        assert_eq!(policy.github_repo.as_deref(), Some("octo/widgets"));
        assert_eq!(policy.github_label.as_deref(), Some(DEFAULT_GITHUB_LABEL));
        assert!(policy.github_require_triage_receipt);
        let ci = applied(RunFlags {
            source: Some("github_ci".into()),
            repo: Some("octo/widgets".into()),
            ..RunFlags::default()
        })
        .unwrap();
        assert_eq!(ci.github_ci_repo.as_deref(), Some("octo/widgets"));
        let review = applied(RunFlags {
            source: Some("github_review".into()),
            repo: Some("octo/widgets".into()),
            ..RunFlags::default()
        })
        .unwrap();
        assert_eq!(review.github_review_repo.as_deref(), Some("octo/widgets"));
    }

    #[test]
    fn inconsistent_source_flags_are_refused() {
        let err = |flags: RunFlags| applied(flags).unwrap_err();
        assert!(
            err(RunFlags {
                source: Some("jira".into()),
                ..RunFlags::default()
            })
            .contains("--source must be one of")
        );
        assert!(
            err(RunFlags {
                source: Some("github".into()),
                ..RunFlags::default()
            })
            .contains("needs --repo OWNER/NAME")
        );
        assert!(
            err(RunFlags {
                source: Some("github".into()),
                repo: Some("noslash".into()),
                ..RunFlags::default()
            })
            .contains("--repo must be OWNER/NAME")
        );
        assert!(
            err(RunFlags {
                repo: Some("a/b".into()),
                ..RunFlags::default()
            })
            .contains("--repo needs --source")
        );
        assert!(
            err(RunFlags {
                source: Some("github_ci".into()),
                repo: Some("a/b".into()),
                label: Some("x".into()),
                ..RunFlags::default()
            })
            .contains("need --source github")
        );
    }

    #[test]
    fn base_flag_sets_the_landing_base_and_reaches_pool_members() {
        let flags = RunFlags {
            base: Some("eval/replay-1".into()),
            ..RunFlags::default()
        };
        let policy = applied(flags.clone()).unwrap();
        assert_eq!(policy.submit_base.as_deref(), Some("eval/replay-1"));
        assert!(flags.to_argv().contains(&"--base=eval/replay-1".to_owned()));
        for bad in ["", " ", "-x", "a b"] {
            let err = applied(RunFlags {
                base: Some(bad.into()),
                ..RunFlags::default()
            })
            .unwrap_err();
            assert!(err.contains("--base must name a local branch"), "{err}");
        }
    }

    #[test]
    fn setting_sources_and_permission_mode_flags_reach_the_sandbox_and_pool_members() {
        let flags = RunFlags {
            setting_sources: Some(vec!["project".into(), "local".into()]),
            permission_mode: Some("plan".into()),
            ..RunFlags::default()
        };
        let policy = applied(flags.clone()).unwrap();
        assert_eq!(
            policy.sandbox.capabilities.setting_sources,
            Some(vec!["project".to_owned(), "local".to_owned()])
        );
        assert_eq!(policy.sandbox.permission_mode, "plan");
        let argv = flags.to_argv();
        assert!(argv.contains(&"--setting-sources=project,local".to_owned()));
        assert!(argv.contains(&"--permission-mode=plan".to_owned()));
        for (bad, why) in [
            (
                RunFlags {
                    setting_sources: Some(vec!["global".into()]),
                    ..RunFlags::default()
                },
                "--setting-sources",
            ),
            (
                RunFlags {
                    setting_sources: Some(vec![]),
                    ..RunFlags::default()
                },
                "--setting-sources",
            ),
            (
                RunFlags {
                    permission_mode: Some("yolo".into()),
                    ..RunFlags::default()
                },
                "--permission-mode",
            ),
        ] {
            assert!(applied(bad).unwrap_err().contains(why));
        }
    }

    #[test]
    fn container_flags_select_the_container_backend() {
        let policy = applied(RunFlags {
            sandbox: Some("container".into()),
            image: Some("ghcr.io/o/i:1".into()),
            agent: Some("codex".into()),
            ..RunFlags::default()
        })
        .unwrap();
        assert_eq!(policy.sandbox.backend, "container");
        assert_eq!(policy.sandbox.container.image, "ghcr.io/o/i:1");
        assert_eq!(policy.agent_id.as_deref(), Some("codex"));
        let err = |flags: RunFlags| applied(flags).unwrap_err();
        assert!(
            err(RunFlags {
                sandbox: Some("container".into()),
                ..RunFlags::default()
            })
            .contains("needs --image")
        );
        assert!(
            err(RunFlags {
                image: Some("i".into()),
                ..RunFlags::default()
            })
            .contains("--image needs --sandbox container")
        );
        assert!(
            err(RunFlags {
                sandbox: Some("vm".into()),
                ..RunFlags::default()
            })
            .contains("--sandbox must be one of")
        );
    }

    #[test]
    fn run_flags_round_trip_through_argv() {
        let flags = RunFlags {
            source: Some("github".into()),
            repo: Some("o/r".into()),
            label: Some("ready".into()),
            require_triage_receipt: true,
            sandbox: Some("container".into()),
            image: Some("img".into()),
            agent: Some("codex".into()),
            effort: Some("low".into()),
            account: None,
            base: None,
            setting_sources: None,
            permission_mode: None,
        };
        assert_eq!(
            flags.to_argv(),
            [
                "--source=github",
                "--repo=o/r",
                "--label=ready",
                "--sandbox=container",
                "--image=img",
                "--agent=codex",
                "--effort=low",
                "--require-triage-receipt"
            ]
        );
    }

    #[test]
    fn worker_account_flag_is_validated_and_forwarded_to_pool_members() {
        let flags = |account: &str, sandbox: Option<&str>, agent: Option<&str>| RunFlags {
            account: Some(account.into()),
            sandbox: sandbox.map(str::to_owned),
            image: sandbox.map(|_| "img".to_owned()),
            agent: agent.map(str::to_owned),
            ..RunFlags::default()
        };
        let refusal = |f: RunFlags| f.apply(&mut WorkPolicy::default()).unwrap_err().to_string();

        let mut policy = WorkPolicy::default();
        flags("work", None, None).apply(&mut policy).unwrap();
        assert_eq!(policy.account.as_deref(), Some("work"));
        assert_eq!(policy.agent_credential, None, "bound only by bind_account");
        flags("work", None, Some("claude-code"))
            .apply(&mut WorkPolicy::default())
            .unwrap();
        assert_eq!(flags("work", None, None).to_argv(), ["--account=work"]);

        for bad in ["", "../x", "Work"] {
            let err = refusal(flags(bad, None, None));
            assert!(err.contains("not a valid account name"), "{bad:?}: {err}");
        }
        let err = refusal(flags("work", Some("container"), None));
        assert!(err.contains("--sandbox container"), "{err}");
        let err = refusal(RunFlags {
            account: Some("work".into()),
            sandbox: Some("container".into()),
            ..RunFlags::default()
        });
        assert!(err.contains("--account"), "{err}");
        let mut boxed = WorkPolicy::default();
        flags("work", Some("container"), Some("codex"))
            .apply(&mut boxed)
            .unwrap();
        assert_eq!(boxed.pause_account(), "codex:work");
        for sandbox in [None, Some("container")] {
            let err = refusal(flags("work", sandbox, Some("gemini")));
            assert!(err.contains("gemini has no way to choose one"), "{err}");
        }
        let err = refusal(flags("work", None, Some("gemini")));
        assert!(err.contains("gemini has no way to choose one"), "{err}");
        assert_eq!(policy.pause_account(), "work");
        let codex = flags("work", None, Some("codex"));
        codex.apply(&mut policy).unwrap();
        assert_eq!(policy.pause_account(), "codex:work");
        assert_eq!(codex.to_argv(), ["--agent=codex", "--account=work"]);

        let mut policy = WorkPolicy::default();
        RunFlags::default().apply(&mut policy).unwrap();
        for (agent, key) in [
            (None, ""),
            (Some("claude-code"), ""),
            (Some("codex"), "codex:"),
            (Some("gemini"), "gemini:"),
        ] {
            policy.agent_id = agent.map(str::to_owned);
            assert_eq!(policy.pause_account(), key, "{agent:?}");
        }
        policy.agent_id = None;
        assert_eq!(policy.account, None);
        policy
            .bind_account(&crate::home::Home::at("/nonexistent"))
            .unwrap();
        assert_eq!(policy.agent_credential, None);
    }

    #[test]
    fn worker_account_binds_to_the_home_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let home = crate::home::Home::at(dir.path());
        let mut policy = WorkPolicy::default();
        RunFlags {
            account: Some("work".into()),
            ..RunFlags::default()
        }
        .apply(&mut policy)
        .unwrap();
        let err = policy.bind_account(&home).unwrap_err().to_string();
        assert!(err.contains("no Claude account \"work\""), "{err}");
        let file = home.account_token_path("work");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "sk-ant-oat01-x\n").unwrap();
        policy.bind_account(&home).unwrap();
        let credential = policy.agent_credential.as_ref().unwrap();
        assert_eq!(credential.source, CredentialSource::TokenFile(file));
        assert_eq!(credential.env, "CLAUDE_CODE_OAUTH_TOKEN");
    }

    #[test]
    fn a_postgres_store_is_what_makes_a_policy_distributed() {
        assert!(!WorkPolicy::default().distributed());
        let pg = WorkPolicy {
            store_backend: "postgres".into(),
            ..WorkPolicy::default()
        };
        assert!(pg.distributed());
    }
}
