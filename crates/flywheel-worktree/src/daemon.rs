use crate::phase::{ArchiveError, ArchiveSweep, archive_phases, record_phase_bases_unless};
use crate::pr::register_pr_strategy;
use crate::retention::{
    DEFAULT_RETENTION_DAYS, DEFAULT_RUN_LOG_RETENTION, retention_cadence_tick, sweep_run_logs,
    sweep_transcript_retention, wall_clock_seconds,
};
use crate::scoped::WorkerScope;
use crate::submit_registry::{
    MERGE_STRATEGY, SubmitBuildRequest, SubmitStrategyRegistry, builtin_registry,
};
use crate::submitter::{
    ConflictResolutionError, ConflictResolutionReport, ConflictResolutionRequest, ConflictResolver,
    GitError, GitWorktreeSubmitter, LandingLedger, Logger, checked_out_branch, git,
    git_progress_probe, merge_lock_unless, merge_lock_wait,
};
use chrono::{DateTime, Utc};
use flywheel_agents::hosts::ExecutionHost;
use flywheel_agents::{
    AgentConfiguration, AgentRuntime, PermissionPolicy, RunOptions as AgentRunOptions, RunRequest,
};
use flywheel_container::{
    ConfigError, ContainerInvokeSpec, HostInvokeBuilder, maybe_wrap_for_backend,
    spawn_container_orphan_reap,
};
use flywheel_core::agents_invoke::{AgentCredential, AgentsInvoker, InvokeFn};
use flywheel_core::audit::StopFlag;
use flywheel_core::faults::{FaultClass, classify_error};
use flywheel_core::harness::{DEFAULT_AGENT_ID, HarnessError, ShutdownSignal};
use flywheel_core::invoker_client::ProgressProbe as CoreProgressProbe;
use flywheel_core::loaders::py_str_repr;
use flywheel_core::telemetry_file::runs_dir_for_logs_root;
use flywheel_core::workflow::{
    AgentOptions, EventsMode, LineSink, RunStore, RunTaskOptions, Skills as CoreSkills,
    WorkflowError, run_task_object,
};
use flywheel_orchestrator::claims::ClaimStoreError;
use flywheel_orchestrator::held_out_gate::{FilesystemHeldOutGraderSource, HeldOutGraderSource};
use flywheel_orchestrator::home::Home;
use flywheel_orchestrator::orchestrate::{
    DEFAULT_LANDING_REDRIVE_BOUND, DEFAULT_PREREQ_REDRIVE_BOUND,
    DEFAULT_SESSION_PAUSE_CEILING_SECONDS, DEFAULT_SWEEP_SECONDS, DEFAULT_WORKER_CONCURRENCY,
    GraphSnapshotPolicy, OrchestrateError, OrchestrateRequest, OrchestratorReport,
    ProgressProbeFactory, RunTask, RunTaskError, RunTaskFuture, RunTaskRequest, TaskScope,
    orchestrate,
};
use flywheel_orchestrator::policy::{
    PolicyError, RunFlags, Skills as PolicySkills, WorkPolicy, resolve_grader_env,
    resolve_sandbox_root,
};
use flywheel_orchestrator::sources::DirectoryWorkSource;
use flywheel_orchestrator::store_factory::{StoreConfigError, build_store};
use flywheel_orchestrator::store_registry::environ_from_process;
use flywheel_orchestrator::strategy::SubmitStrategy;
use flywheel_orchestrator::workflow::args::{
    DEFAULT_LEASE_SECONDS, DEFAULT_MAX_RETRIES, DEFAULT_MAX_TURNS, DEFAULT_RECONCILE_SECONDS,
};
use flywheel_orchestrator::workflow::{
    Access, LiveRunRow, collect_live_rows, default_store_registries, format_totals,
    load_effective_policy, open_stores_for, store_config_for,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;

pub const DEFAULT_HEARTBEAT_SECONDS: i64 = 10;
pub const DEFAULT_POLL_INTERVAL_SECONDS: i64 = 5;
pub const MAX_CONSECUTIVE_CYCLE_FAILURES: u32 = 5;
pub const CYCLE_FAILURE_BACKOFF_SECONDS: f64 = 10.0;
pub const PERMANENT_STOP_EXIT_CODE: i32 = 2;
pub const HEARTBEAT_DETAIL_MAX_WIDTH: usize = 100;
pub const CONCURRENCY_SETTING: &str = "--concurrency / the concurrency config key";

pub fn format_log_line(prefix: &str, message: &str, now: DateTime<Utc>) -> String {
    format!("{} {prefix} {message}", now.format("%Y-%m-%dT%H:%M:%SZ"))
}

pub fn make_logger(prefix: &str) -> Logger {
    let prefix = prefix.to_owned();
    Arc::new(move |message: &str| {
        let line = format_log_line(&prefix, message, Utc::now());
        let stderr = std::io::stderr();
        let mut handle = stderr.lock();
        let _ = writeln!(handle, "{line}");
        let _ = handle.flush();
    })
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let keep = limit.saturating_sub(1).max(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('\u{2026}');
    out
}

pub fn format_heartbeat(row: &LiveRunRow, now: DateTime<Utc>) -> String {
    let age = match row.last_ts {
        None => "\u{2014}".to_owned(),
        Some(ts) => format!("{}s", (now - ts).num_seconds().max(0)),
    };
    let attempt_str = row
        .attempt
        .map_or_else(|| "attempt=?".to_owned(), |a| format!("attempt={a}"));
    let iter_str = row
        .iteration
        .map_or_else(|| "iter=?".to_owned(), |i| format!("iter={i}"));
    let totals = if row.iterations_completed == 0 && row.tokens_total == 0 {
        "working (iteration 1 in progress; no usage reported yet)".to_owned()
    } else {
        format_totals(row)
    };
    let detail = truncate(&row.last_detail, HEARTBEAT_DETAIL_MAX_WIDTH);
    format!(
        "{} {} {attempt_str} {iter_str} {totals} age={age} {} {detail}",
        row.task_id,
        row.status.as_str(),
        row.last_kind
    )
}

pub fn heartbeat_lines(
    db_path: &Path,
    policy: Option<&WorkPolicy>,
    now: DateTime<Utc>,
) -> Result<Vec<String>, StoreConfigError> {
    let registries = default_store_registries();
    let environ = environ_from_process();
    let store = build_store(&registries, &store_config_for(policy, db_path), &environ)?;
    let rows = collect_live_rows(store.as_ref())?;
    Ok(rows.iter().map(|row| format_heartbeat(row, now)).collect())
}

pub struct Heartbeat {
    db_path: PathBuf,
    interval: i64,
    log: Logger,
    policy: Option<Arc<WorkPolicy>>,
    stop: StopFlag,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for Heartbeat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Heartbeat")
            .field("db_path", &self.db_path)
            .field("interval", &self.interval)
            .field("running", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl Heartbeat {
    pub fn new(
        db_path: impl Into<PathBuf>,
        interval_seconds: i64,
        log: Logger,
        policy: Option<Arc<WorkPolicy>>,
    ) -> Self {
        Self {
            db_path: db_path.into(),
            interval: interval_seconds,
            log,
            policy,
            stop: StopFlag::new(),
            thread: None,
        }
    }

    pub fn start(mut self) -> Self {
        if self.interval > 0 && self.thread.is_none() {
            let db_path = self.db_path.clone();
            let interval = Duration::from_secs(self.interval.unsigned_abs());
            let log = Arc::clone(&self.log);
            let policy = self.policy.clone();
            let stop = self.stop.clone();
            let thread = std::thread::Builder::new()
                .name("worker-heartbeat".to_owned())
                .spawn(move || {
                    while !stop.wait(interval) {
                        let Ok(lines) = heartbeat_lines(&db_path, policy.as_deref(), Utc::now())
                        else {
                            continue;
                        };
                        for line in lines {
                            log(&line);
                        }
                    }
                });
            self.thread = thread.ok();
        }
        self
    }

    pub fn stop(&mut self) {
        self.stop.set();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn run_session_blocking<T, F>(future: F) -> Result<T, ConflictResolutionError>
where
    T: Send,
    F: Future<Output = T> + Send,
{
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("flywheel-resolver".to_owned())
            .spawn_scoped(scope, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| {
                        ConflictResolutionError(format!(
                            "cannot start the conflict-resolution session runtime: {err}"
                        ))
                    })?;
                Ok(runtime.block_on(future))
            })
            .map_err(|err| {
                ConflictResolutionError(format!(
                    "cannot spawn the conflict-resolution session thread: {err}"
                ))
            })?;
        handle.join().map_err(|_| {
            ConflictResolutionError("the conflict-resolution session thread panicked".to_owned())
        })?
    })
}

pub fn make_agents_resolve_conflict(
    agent_id: &str,
    transport: Option<&str>,
    command_override: Option<Vec<String>>,
) -> ConflictResolver {
    make_agents_resolve_conflict_with_credential(agent_id, transport, command_override, None)
}

pub fn make_agents_resolve_conflict_with_credential(
    agent_id: &str,
    transport: Option<&str>,
    command_override: Option<Vec<String>>,
    credential: Option<AgentCredential>,
) -> ConflictResolver {
    let runtime = Arc::new(AgentRuntime::new());
    let agent_id = agent_id.to_owned();
    let transport = transport.map(str::to_owned);
    Arc::new(move |request: &ConflictResolutionRequest| {
        let mut configuration = AgentConfiguration::new(&agent_id);
        configuration.model_id = request.model.clone();
        configuration.max_turns = Some(request.max_turns);
        configuration.permission_policy = PermissionPolicy::Auto;
        configuration.command_override = command_override.clone();
        if let Some(transport) = &transport {
            configuration
                .adapter_options
                .insert("transport".to_owned(), json!(transport));
        }
        if let Some(credential) = &credential {
            credential
                .apply(&mut configuration)
                .map_err(|err| ConflictResolutionError(err.to_string()))?;
        }
        let run_request = RunRequest {
            prompt: request.prompt.clone(),
            working_directory: request.worktree.clone(),
            configuration,
            timeout_seconds: Some(request.max_wall_seconds),
        };
        let started = Instant::now();
        let runtime = Arc::clone(&runtime);
        let completed = run_session_blocking(async move {
            runtime.run(run_request, AgentRunOptions::default()).await
        })?
        .map_err(|err| ConflictResolutionError(err.to_string()))?;
        if completed
            .failure
            .as_ref()
            .is_some_and(|failure| failure.error_type == "timeout")
        {
            return Ok(ConflictResolutionReport {
                turns: request.max_turns,
                wall_seconds: request.max_wall_seconds,
            });
        }
        let turns = completed
            .num_turns
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0);
        let wall_seconds = started
            .elapsed()
            .as_secs_f64()
            .min(request.max_wall_seconds);
        Ok(ConflictResolutionReport {
            turns,
            wall_seconds,
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("ERROR: not inside a git repository.")]
pub struct NotARepository;

pub fn repo_root() -> Result<PathBuf, NotARepository> {
    repo_root_at(Path::new("."))
}

pub fn repo_root_at(dir: &Path) -> Result<PathBuf, NotARepository> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
        }
        _ => Err(NotARepository),
    }
}

pub fn fetch_base_fresh(
    repo_root: &Path,
    base: &str,
    log: Option<&Logger>,
) -> Result<(), GitError> {
    let remotes: Vec<String> = git(repo_root, &["remote"])?
        .stdout
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if remotes.is_empty() {
        return Ok(());
    }
    let key = format!("branch.{base}.remote");
    let configured = git(repo_root, &["config", &key])?.trimmed().to_owned();
    let remote = if !configured.is_empty() {
        configured
    } else if remotes.iter().any(|r| r == "origin") {
        "origin".to_owned()
    } else {
        remotes[0].clone()
    };
    if !remotes.contains(&remote) {
        return Ok(());
    }
    let refspec = format!("{base}:{base}");
    let res = git(repo_root, &["fetch", &remote, &refspec])?;
    if !res.ok()
        && let Some(log) = log
    {
        log(&format!(
            "fresh fetch of base {} from {} failed ({}); landing will use the local ref",
            py_str_repr(base),
            py_str_repr(&remote),
            res.stderr.trim()
        ));
    }
    Ok(())
}

pub fn resolve_landing_base(
    repo_root: &Path,
    policy: Option<&WorkPolicy>,
    log: Option<&Logger>,
) -> Result<String, PolicyError> {
    let checked_out =
        checked_out_branch(repo_root).map_err(|err| PolicyError::Invalid(err.to_string()))?;
    if let Some(configured) = policy.and_then(|p| p.submit_base.clone()) {
        if checked_out.as_deref() == Some(configured.as_str()) {
            return Err(PolicyError::Invalid(format!(
                "configured landing base {} is the operator's currently-checked-out branch; \
                 refusing to land into the working checkout (check out a different branch)",
                py_str_repr(&configured)
            )));
        }
        fetch_base_fresh(repo_root, &configured, log)
            .map_err(|err| PolicyError::Invalid(err.to_string()))?;
        let local = git(
            repo_root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{configured}"),
            ],
        )
        .map_err(|err| PolicyError::Invalid(err.to_string()))?;
        if !local.ok() {
            return Err(PolicyError::Invalid(format!(
                "landing base {} is not a local branch (create it first: git branch {} <commit>)",
                py_str_repr(&configured),
                configured
            )));
        }
        return Ok(configured);
    }
    checked_out.ok_or_else(|| {
        PolicyError::Invalid(
            "worker started on detached HEAD; check out a branch to land on.".to_owned(),
        )
    })
}

fn with_harness(
    policy: Option<&Arc<WorkPolicy>>,
    project_dir: &Path,
    last: &mut Option<String>,
    log: &dyn Fn(&str),
) -> Option<Arc<WorkPolicy>> {
    let policy = policy?;
    let agent = policy.agent_id.as_deref().unwrap_or(DEFAULT_AGENT_ID);
    let unsupported =
        (policy.sandbox.backend == "container").then(|| "the container backend".to_owned());
    let (active, warning) = match &unsupported {
        Some(_) => (None, None),
        None => flywheel_orchestrator::harness::load_active(project_dir, agent),
    };
    let label = active
        .as_ref()
        .map(flywheel_orchestrator::harness::Version::label);
    let state = Some(format!("{label:?}{warning:?}"));
    if *last != state {
        if let Some(warning) = &warning {
            log(&format!("harness: {warning}"));
        }
        log(&match (&label, &unsupported) {
            (_, Some(why)) => format!("harness: not applied under {why}"),
            (Some(label), None) => format!("harness: running {label}"),
            (None, None) => "harness: running the repo's own setup".to_owned(),
        });
        *last = state;
    }
    if active.is_none() && policy.harness.is_none() {
        return Some(Arc::clone(policy));
    }
    let mut bound = (**policy).clone();
    bound.harness = active;
    Some(Arc::new(bound))
}

pub fn resolve_model(flag: Option<&str>, policy: Option<&WorkPolicy>) -> Option<String> {
    if let Some(model) = flag.filter(|m| !m.is_empty()) {
        return Some(model.to_owned());
    }
    policy.and_then(|p| {
        p.harness
            .as_ref()
            .and_then(|h| h.setup.model.clone())
            .or_else(|| p.model.clone())
    })
}

fn parse_py_int(raw: &str) -> Option<i64> {
    let text = raw.trim();
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
        || !digits.chars().all(|c| c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    let value: i64 = cleaned.parse().ok()?;
    Some(if negative { -value } else { value })
}

pub fn resolve_concurrency(
    flag: Option<&str>,
    policy: Option<&WorkPolicy>,
) -> Result<u32, PolicyError> {
    let value = match flag {
        Some(raw) => parse_py_int(raw).ok_or_else(|| {
            PolicyError::Invalid(format!(
                "{CONCURRENCY_SETTING} must be an integer >= 1, got {}",
                py_str_repr(raw)
            ))
        })?,
        None => policy.map_or(DEFAULT_WORKER_CONCURRENCY, |p| p.worker_concurrency),
    };
    if value < 1 {
        return Err(PolicyError::Invalid(format!(
            "{CONCURRENCY_SETTING} must resolve to an integer >= 1, got {value}"
        )));
    }
    Ok(u32::try_from(value).unwrap_or(u32::MAX))
}

pub fn build_held_out_source(
    policy: Option<&WorkPolicy>,
    _repo_root: &Path,
) -> Option<FilesystemHeldOutGraderSource> {
    let root = policy?.held_out_root()?;
    holds_registrations(&root).then(|| FilesystemHeldOutGraderSource::new(root))
}

pub fn holds_registrations(root: &Path) -> bool {
    std::fs::read_dir(root).is_ok_and(|mut entries| entries.next().is_some())
}

pub fn core_skills(skills: &PolicySkills) -> CoreSkills {
    match skills {
        PolicySkills::Named(name) if name == "all" => CoreSkills::All,
        PolicySkills::Named(name) if name == "none" => CoreSkills::Named(Vec::new()),
        PolicySkills::Named(name) => CoreSkills::Named(vec![name.clone()]),
        PolicySkills::List(names) => CoreSkills::Named(names.clone()),
    }
}

pub const BATCH_ENV: &str = "FLYWHEEL_BATCH";

fn with_batch(agent_env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env = agent_env.clone();
    if env.contains_key(BATCH_ENV) || std::env::var_os(BATCH_ENV).is_some() {
        return env;
    }
    let label = std::env::current_dir()
        .ok()
        .and_then(|dir| dir.file_name().map(|n| n.to_string_lossy().into_owned()))
        .map_or_else(
            || "fw worker".to_owned(),
            |folder| format!("fw worker: {folder}"),
        );
    env.insert(BATCH_ENV.to_owned(), label);
    env
}

pub fn run_task_options_for(
    request: &RunTaskRequest,
    stream: Option<LineSink>,
    events: EventsMode,
) -> RunTaskOptions {
    let agent = &request.agent;
    let config = &request.config;
    let store: Arc<dyn RunStore> = Arc::new(Arc::clone(&request.store));
    RunTaskOptions {
        agent_id: agent.agent_id.clone(),
        agent: AgentOptions {
            model: request.model.clone(),
            max_turns: request.max_turns,
            permission_mode: agent.permission_mode.clone(),
            skills: core_skills(&agent.skills),
            allowed_tools: agent.allowed_tools.clone(),
            denied_tools: agent.denied_tools.clone(),
            setting_sources: agent.setting_sources.clone(),
            mcp_servers: agent.mcp_servers.clone(),
            mcp_strict: agent.mcp_strict,
            exec_enabled: agent.exec_enabled,
            exec_auto_allow: agent.exec_auto_allow,
            agent_env: with_batch(&agent.agent_env),
            transport: agent.agent_transport.clone(),
            command_override: None,
            credential: agent.credential.clone(),
            append_system_prompt: agent.append_system_prompt.clone(),
            effort: agent.effort.clone(),
            harness: agent.harness.clone(),
            commit_branch: agent.commit_branch.clone(),
        },
        max_retries: Some(config.max_retries),
        grader_env: config.grader_env.clone(),
        max_cost_usd: config.max_cost_usd,
        max_tokens: config.max_tokens,
        wall_clock_seconds: config.wall_clock_seconds,
        deadlines: Some(config.deadlines.clone()),
        rubric_judge_max_turns: Some(config.rubric_judge_max_turns),
        invoke: request.invoke.clone(),
        stream,
        events_out: None,
        run_id: Some(request.lifecycle.run_id.clone()),
        events,
        source: Some(request.source_ref.clone()).filter(|s| !s.is_empty()),
        worker_id: Some(request.worker_id.clone()),
        sink: request.sink.clone(),
        store: Some(store),
        artifacts_root: config.artifacts_root.clone(),
        landability_gate: config.landability_gate.clone(),
        checkpoint_nudge_seconds: Some(config.checkpoint_nudge_seconds),
        checkpoint_progress_probe: config.checkpoint_progress_probe.clone(),
        park_on_limit: config.park_on_limit,
        shutdown: request.shutdown.clone(),
    }
}

pub struct CoreRunTask {
    db_path: PathBuf,
    stream: Option<LineSink>,
    events: EventsMode,
}

impl fmt::Debug for CoreRunTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CoreRunTask")
            .field("db_path", &self.db_path)
            .field("stream", &self.stream.is_some())
            .field("events", &self.events)
            .finish()
    }
}

impl CoreRunTask {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            stream: None,
            events: EventsMode::None,
        }
    }

    pub fn with_stream(mut self, stream: LineSink) -> Self {
        self.stream = Some(stream);
        self
    }

    pub fn with_events(mut self, events: EventsMode) -> Self {
        self.events = events;
        self
    }
}

fn workflow_error_to_run_task(err: WorkflowError) -> RunTaskError {
    match err {
        WorkflowError::Harness(err) => RunTaskError::from(err),
        WorkflowError::Store(err) => RunTaskError::Store(err),
        other => RunTaskError::Other(other.to_string()),
    }
}

impl RunTask for CoreRunTask {
    fn run(&self, request: RunTaskRequest) -> RunTaskFuture {
        let options = run_task_options_for(&request, self.stream.clone(), self.events);
        let db_path = self.db_path.clone();
        Box::pin(async move {
            run_task_object(&request.task, &db_path, &request.sandbox, options)
                .await
                .map_err(workflow_error_to_run_task)
        })
    }
}

pub fn container_agent_configuration(spec: &ContainerInvokeSpec) -> AgentConfiguration {
    let mut configuration = AgentConfiguration::new(&spec.agent_id);
    configuration.model_id = Some(spec.model.clone());
    configuration.reasoning_id = spec.effort.clone();
    configuration.command_override = spec.launch.command.clone();
    if !spec.launch.extra_cli_args.is_empty() {
        configuration.adapter_options.insert(
            "extra_cli_args".into(),
            serde_json::json!(spec.launch.extra_cli_args),
        );
    }
    configuration.permission_policy = match spec.permission_policy.as_str() {
        "auto" => PermissionPolicy::Auto,
        "plan" => PermissionPolicy::Plan,
        "read_only" | "read-only" => PermissionPolicy::ReadOnly,
        _ => PermissionPolicy::Supervised,
    };
    configuration
}

pub fn host_invoke_builder() -> HostInvokeBuilder {
    Arc::new(|host: Arc<dyn ExecutionHost>, spec: &ContainerInvokeSpec| {
        AgentsInvoker::new(
            container_agent_configuration(spec),
            spec.working_directory.clone(),
        )
        .with_host(host)
        .with_timeout_seconds(spec.timeout_seconds)
        .into_invoke_fn()
    })
}

pub fn wrap_for_backend(
    inner: Arc<dyn SubmitStrategy>,
    policy: Option<&WorkPolicy>,
    model: Option<&str>,
    environ: &BTreeMap<String, String>,
    log: &Logger,
) -> Result<Arc<dyn SubmitStrategy>, ConfigError> {
    maybe_wrap_for_backend(
        inner,
        policy,
        model,
        environ,
        host_invoke_builder(),
        Arc::clone(log),
    )
}

pub fn worker_registry() -> SubmitStrategyRegistry {
    let mut registry = builtin_registry();
    register_pr_strategy(&mut registry).expect("fresh registry has no pr entry");
    registry
}

pub fn strategy_name_for(policy: Option<&WorkPolicy>) -> &str {
    match policy {
        Some(p) => p.submit_strategy.as_str(),
        None => MERGE_STRATEGY,
    }
}

#[derive(Clone)]
pub struct LandingLayout {
    pub repo_root: PathBuf,
    pub lock_path: PathBuf,
    pub phase_base: String,
    pub log: Logger,
}

impl fmt::Debug for LandingLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LandingLayout")
            .field("repo_root", &self.repo_root)
            .field("lock_path", &self.lock_path)
            .field("phase_base", &self.phase_base)
            .finish_non_exhaustive()
    }
}

impl LandingLayout {
    pub fn of(submitter: &GitWorktreeSubmitter) -> Self {
        Self {
            repo_root: submitter.repo_root.clone(),
            lock_path: submitter.lock_path.clone(),
            phase_base: submitter.phase_base.clone(),
            log: Arc::clone(&submitter.log),
        }
    }
}

#[derive(Clone)]
pub struct RunOnceRequest {
    pub strategy: Arc<dyn SubmitStrategy>,
    pub layout: LandingLayout,
    pub tasks_dir: PathBuf,
    pub db_path: PathBuf,
    pub worktrees_dir: PathBuf,
    pub model: Option<String>,
    pub max_turns: u32,
    pub max_retries: u32,
    pub worker_id: Option<String>,
    pub lease_seconds: f64,
    pub reconcile_seconds: Option<f64>,
    pub sweep_seconds: Option<f64>,
    pub landing_redrive_bound: Option<u32>,
    pub invoke: Option<InvokeFn>,
    pub stream: Option<LineSink>,
    pub policy: Option<Arc<WorkPolicy>>,
    pub held_out_source: Option<Arc<dyn HeldOutGraderSource>>,
    pub shutdown: Option<ShutdownSignal>,
    pub run_task: Option<Arc<dyn RunTask>>,
    pub environ: Option<BTreeMap<String, String>>,
    pub runtime: Option<Arc<Runtime>>,
    pub scope: Option<TaskScope>,
}

impl fmt::Debug for RunOnceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RunOnceRequest")
            .field("layout", &self.layout)
            .field("tasks_dir", &self.tasks_dir)
            .field("db_path", &self.db_path)
            .field("worktrees_dir", &self.worktrees_dir)
            .field("model", &self.model)
            .field("max_turns", &self.max_turns)
            .field("max_retries", &self.max_retries)
            .field("worker_id", &self.worker_id)
            .field("lease_seconds", &self.lease_seconds)
            .field("reconcile_seconds", &self.reconcile_seconds)
            .field("sweep_seconds", &self.sweep_seconds)
            .field("landing_redrive_bound", &self.landing_redrive_bound)
            .field("policy", &self.policy.is_some())
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl RunOnceRequest {
    pub fn new(
        strategy: Arc<dyn SubmitStrategy>,
        layout: LandingLayout,
        tasks_dir: impl Into<PathBuf>,
        db_path: impl Into<PathBuf>,
        worktrees_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            strategy,
            layout,
            tasks_dir: tasks_dir.into(),
            db_path: db_path.into(),
            worktrees_dir: worktrees_dir.into(),
            model: None,
            max_turns: u32::try_from(DEFAULT_MAX_TURNS).unwrap_or(u32::MAX),
            max_retries: u32::try_from(DEFAULT_MAX_RETRIES).unwrap_or(u32::MAX),
            worker_id: None,
            lease_seconds: DEFAULT_LEASE_SECONDS,
            reconcile_seconds: None,
            sweep_seconds: Some(DEFAULT_SWEEP_SECONDS),
            landing_redrive_bound: Some(DEFAULT_LANDING_REDRIVE_BOUND),
            invoke: None,
            stream: None,
            policy: None,
            held_out_source: None,
            shutdown: None,
            run_task: None,
            environ: None,
            runtime: None,
            scope: None,
        }
    }

    pub fn for_submitter(
        submitter: &GitWorktreeSubmitter,
        tasks_dir: impl Into<PathBuf>,
        db_path: impl Into<PathBuf>,
        worktrees_dir: impl Into<PathBuf>,
    ) -> Self {
        Self::new(
            Arc::new(submitter.clone()),
            LandingLayout::of(submitter),
            tasks_dir,
            db_path,
            worktrees_dir,
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunOnceError {
    #[error("orchestrate interrupted after {} run(s)", .0.runs.len())]
    Interrupted(OrchestratorReport),
    #[error("{0}")]
    StoreConfig(#[from] StoreConfigError),
    #[error("{0}")]
    Orchestrate(#[from] OrchestrateError),
    #[error("{0}")]
    Archive(#[from] ArchiveError),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl RunOnceError {
    pub fn kind(&self) -> &'static str {
        match self {
            RunOnceError::Interrupted(_) => "KeyboardInterrupt",
            RunOnceError::StoreConfig(_) => "StoreConfigError",
            RunOnceError::Orchestrate(_) => "OrchestrateError",
            RunOnceError::Archive(_) => "ArchiveError",
            RunOnceError::Io(_) => "OSError",
        }
    }

    pub fn fault_class(&self) -> Option<FaultClass> {
        match self {
            RunOnceError::Interrupted(_) => None,
            RunOnceError::StoreConfig(err) => match err {
                StoreConfigError::Core(err) => classify_error(err),
                StoreConfigError::Claims(err) => classify_claims_error(err),
                other => classify_error(other),
            },
            RunOnceError::Orchestrate(err) => match err {
                OrchestrateError::Store(err) => classify_error(err),
                OrchestrateError::Claims(err) => classify_claims_error(err),
                OrchestrateError::RunTask(RunTaskError::Store(err)) => classify_error(err),
                OrchestrateError::RunTask(RunTaskError::Harness(HarnessError::Store(err))) => {
                    classify_error(err)
                }
                other => classify_error(other),
            },
            RunOnceError::Archive(err) => match err {
                ArchiveError::Store(err) => classify_error(err),
                ArchiveError::Claims(err) => classify_claims_error(err),
                other => classify_error(other),
            },
            RunOnceError::Io(err) => classify_error(err),
        }
    }
}

fn classify_claims_error(err: &ClaimStoreError) -> Option<FaultClass> {
    if err.is_schema_mismatch() {
        return Some(FaultClass::Permanent);
    }
    classify_error(err)
}

pub fn classify_cycle_error(err: &CycleError) -> Option<FaultClass> {
    if let Some(run_once) = err.downcast_ref::<RunOnceError>() {
        return run_once.fault_class();
    }
    let fault: &(dyn std::error::Error + 'static) = err.as_ref();
    classify_error(fault)
}

fn git_probe_factory() -> ProgressProbeFactory {
    Arc::new(|sandbox: &Path| {
        let probe = git_progress_probe(sandbox);
        Arc::new(move || probe().ok().map(Value::String)) as CoreProgressProbe
    })
}

pub fn run_once(request: RunOnceRequest) -> Result<OrchestratorReport, RunOnceError> {
    let layout = request.layout.clone();
    let log = Arc::clone(&layout.log);
    let stopped = || {
        request
            .shutdown
            .as_ref()
            .is_some_and(ShutdownSignal::is_triggered)
    };
    if record_phase_bases_unless(
        &layout.repo_root,
        &request.tasks_dir,
        &layout.lock_path,
        &log,
        &stopped,
    )?
    .is_none()
    {
        log("shutdown while waiting for the merge lock: no pass started");
        return Err(RunOnceError::Interrupted(OrchestratorReport::default()));
    }

    let environ = request.environ.clone().unwrap_or_else(environ_from_process);
    let registries = default_store_registries();
    let policy = request.policy.clone();
    let stores = open_stores_for(policy.as_deref(), &request.db_path, &registries, &environ)?;
    if let Some(project) = policy.as_deref().and_then(|p| p.project.as_ref())
        && policy.as_deref().is_some_and(|p| p.harness.is_some())
    {
        let agent = policy
            .as_deref()
            .and_then(|p| p.agent_id.as_deref())
            .unwrap_or(DEFAULT_AGENT_ID);
        match flywheel_orchestrator::harness::guard_and_fall_back(
            &*stores.core,
            &project.dir,
            agent,
        ) {
            Ok(Some(why)) => log(&format!(
                "harness: rolled back automatically ({why}); `fw harness log` shows it"
            )),
            Ok(None) => {}
            Err(e) => log(&format!("harness: the live check could not run: {e}")),
        }
    }
    let runtime = match request.runtime.clone() {
        Some(runtime) => runtime,
        None => Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?,
        ),
    };
    let run_task: Arc<dyn RunTask> = match request.run_task.clone() {
        Some(run_task) => run_task,
        None => {
            let mut core = CoreRunTask::new(&request.db_path);
            if let Some(stream) = request.stream.clone() {
                core = core.with_stream(stream);
            }
            Arc::new(core)
        }
    };
    let logs_root = request
        .db_path
        .parent()
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let orchestrate_request = OrchestrateRequest {
        source: Arc::new(DirectoryWorkSource::new(&request.tasks_dir)),
        control: Arc::clone(&stores.core),
        claims: Arc::clone(&stores.claims),
        run_task,
        sandbox_root: request.worktrees_dir.clone(),
        policy: policy.as_deref().cloned(),
        invoke: request.invoke.clone(),
        model: request.model.clone(),
        max_turns: request.max_turns,
        max_retries: request.max_retries,
        worker_id: request.worker_id.clone(),
        lease_seconds: request.lease_seconds,
        steal_grace_seconds: None,
        log: Some(Arc::clone(&log)),
        now: None,
        strategy: Some(Arc::clone(&request.strategy)),
        reconcile_seconds: request.reconcile_seconds,
        sweep_seconds: request.sweep_seconds,
        landing_redrive_bound: request.landing_redrive_bound,
        prereq_redrive_bound: DEFAULT_PREREQ_REDRIVE_BOUND,
        session_pause_ceiling_seconds: policy
            .as_deref()
            .map_or(DEFAULT_SESSION_PAUSE_CEILING_SECONDS, |p| {
                p.worker_session_pause_ceiling_seconds
            }),
        repo_root: Some(layout.repo_root.clone()),
        held_out_source: request.held_out_source.clone(),
        progress_probe_factory: Some(git_probe_factory()),
        telemetry_root: Some(logs_root),
        sink: None,
        shutdown: request.shutdown.clone(),
        snapshot_policy: GraphSnapshotPolicy::SkipUnchanged,
        environ: Some(environ),
        scope: request.scope.clone(),
    };
    let (report, interrupted) = match runtime.block_on(orchestrate(orchestrate_request)) {
        Ok(report) => (report, false),
        Err(OrchestrateError::Interrupted { report }) => (report, true),
        Err(err) => return Err(err.into()),
    };

    {
        let Some(_lock) = merge_lock_unless(&layout.lock_path, merge_lock_wait(), &stopped)? else {
            log(
                "shutdown while waiting for the merge lock: phase archiving waits for the next start",
            );
            return Err(RunOnceError::Interrupted(report));
        };
        let sweep = ArchiveSweep {
            repo_root: Some(&layout.repo_root),
            landing_base: Some(&layout.phase_base),
            policy: policy.as_deref(),
        };
        archive_phases(
            &request.tasks_dir,
            &stores.core,
            Some(stores.claims.as_ref()),
            &log,
            &sweep,
        )?;
    }
    if interrupted {
        return Err(RunOnceError::Interrupted(report));
    }
    Ok(report)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CycleOutcome {
    Completed,
    Interrupted,
    Settled,
}

pub type CycleError = Box<dyn std::error::Error + Send + Sync + 'static>;
pub type CycleFailureHook<'a> = &'a dyn Fn(&CycleError, u32);
pub type PermanentStopHook<'a> = &'a dyn Fn(&CycleError);

#[derive(Default)]
pub struct LoopHooks<'a> {
    pub before_cycle: Option<&'a dyn Fn()>,
    pub on_cycle_failure: Option<CycleFailureHook<'a>>,
    pub on_give_up: Option<&'a dyn Fn(u32)>,
    pub on_permanent_stop: Option<PermanentStopHook<'a>>,
    pub on_interrupt: Option<&'a dyn Fn()>,
    pub max_cycles: Option<u32>,
}

impl fmt::Debug for LoopHooks<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoopHooks")
            .field("max_cycles", &self.max_cycles)
            .finish_non_exhaustive()
    }
}

pub fn run_daemon_loop(
    run_cycle: &mut dyn FnMut() -> Result<CycleOutcome, CycleError>,
    once: bool,
    poll_interval: f64,
    should_stop: &dyn Fn() -> bool,
    sleep: &dyn Fn(f64, &dyn Fn() -> bool),
    hooks: &LoopHooks<'_>,
) -> i32 {
    let mut consecutive_failures: u32 = 0;
    let mut cycles: u32 = 0;
    while !should_stop() {
        if let Some(before) = hooks.before_cycle {
            before();
        }
        match run_cycle() {
            Ok(CycleOutcome::Interrupted) => {
                if let Some(on_interrupt) = hooks.on_interrupt {
                    on_interrupt();
                }
                break;
            }
            Err(err) => {
                if classify_cycle_error(&err) == Some(FaultClass::Permanent) {
                    if let Some(on_permanent_stop) = hooks.on_permanent_stop {
                        on_permanent_stop(&err);
                    }
                    return PERMANENT_STOP_EXIT_CODE;
                }
                consecutive_failures += 1;
                cycles += 1;
                if let Some(on_cycle_failure) = hooks.on_cycle_failure {
                    on_cycle_failure(&err, consecutive_failures);
                }
                if consecutive_failures >= MAX_CONSECUTIVE_CYCLE_FAILURES {
                    if let Some(on_give_up) = hooks.on_give_up {
                        on_give_up(consecutive_failures);
                    }
                    return 1;
                }
                if hooks.max_cycles.is_some_and(|max| cycles >= max) {
                    break;
                }
                if should_stop() {
                    break;
                }
                sleep(CYCLE_FAILURE_BACKOFF_SECONDS, should_stop);
                continue;
            }
            Ok(CycleOutcome::Settled) => break,
            Ok(CycleOutcome::Completed) => {}
        }
        consecutive_failures = 0;
        cycles += 1;
        if once {
            break;
        }
        if hooks.max_cycles.is_some_and(|max| cycles >= max) {
            break;
        }
        if should_stop() {
            break;
        }
        sleep(poll_interval, should_stop);
    }
    0
}

pub fn interruptible_sleep(seconds: f64, should_stop: &dyn Fn() -> bool) {
    let whole = if seconds.is_finite() {
        (seconds as i64).max(0)
    } else {
        0
    };
    for _ in 0..whole {
        if should_stop() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

pub fn arm_signals(runtime: &Runtime, stop: StopFlag, shutdown: ShutdownSignal, log: Logger) {
    let streams = {
        let _context = runtime.enter();
        install_signal_streams(&log)
    };
    if let Some(streams) = streams {
        runtime.spawn(watch_signals(streams, stop, shutdown, log));
    }
}

fn begin_shutdown(stop: &StopFlag, shutdown: &ShutdownSignal, log: &Logger, why: &str) {
    stop.set();
    shutdown.trigger();
    flywheel_agents::process_groups::spawn_shutdown_sweep();
    log(&format!(
        "Shutdown requested ({why}); stopping after the current cycle."
    ));
}

#[cfg(unix)]
struct SignalStreams {
    term: tokio::signal::unix::Signal,
    int: tokio::signal::unix::Signal,
    hup: Option<tokio::signal::unix::Signal>,
}

#[cfg(not(unix))]
struct SignalStreams;

#[cfg(unix)]
fn install_signal_streams(log: &Logger) -> Option<SignalStreams> {
    use tokio::signal::unix::{SignalKind, signal};
    let install = |name: &str, kind: SignalKind| match signal(kind) {
        Ok(stream) => Some(stream),
        Err(err) => {
            log(&format!("could not install the {name} handler: {err}"));
            None
        }
    };
    let term = install("SIGTERM", SignalKind::terminate())?;
    let int = install("SIGINT", SignalKind::interrupt())?;
    let hup = if crate::pool::hangup_ignored() {
        None
    } else {
        Some(install("SIGHUP", SignalKind::hangup())?)
    };
    Some(SignalStreams { term, int, hup })
}

#[cfg(not(unix))]
fn install_signal_streams(_log: &Logger) -> Option<SignalStreams> {
    None
}

#[cfg(unix)]
async fn watch_signals(
    streams: SignalStreams,
    stop: StopFlag,
    shutdown: ShutdownSignal,
    log: Logger,
) {
    use tokio::signal::unix::SignalKind;
    let SignalStreams {
        mut term,
        mut int,
        mut hup,
    } = streams;
    loop {
        let hangup = async {
            match hup.as_mut() {
                Some(stream) => stream.recv().await,
                None => std::future::pending().await,
            }
        };
        let signum = tokio::select! {
            _ = term.recv() => SignalKind::terminate().as_raw_value(),
            _ = int.recv() => SignalKind::interrupt().as_raw_value(),
            _ = hangup => SignalKind::hangup().as_raw_value(),
        };
        begin_shutdown(&stop, &shutdown, &log, &format!("signal {signum}"));
    }
}

#[cfg(not(unix))]
async fn watch_signals(
    _streams: SignalStreams,
    _stop: StopFlag,
    _shutdown: ShutdownSignal,
    _log: Logger,
) {
}

pub fn arm_supervisor_lifeline(
    runtime: &Runtime,
    lifeline: std::fs::File,
    stop: StopFlag,
    shutdown: ShutdownSignal,
    log: Logger,
) {
    let handle = runtime.handle().clone();
    let thread_log = Arc::clone(&log);
    let spawned = std::thread::Builder::new()
        .name("pool-lifeline".to_owned())
        .spawn(move || {
            let mut lifeline = lifeline;
            let mut buf = [0_u8; 64];
            loop {
                match std::io::Read::read(&mut lifeline, &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _context = handle.enter();
            begin_shutdown(&stop, &shutdown, &thread_log, "the pool supervisor exited");
        });
    if let Err(err) = spawned {
        log(&format!("could not watch the pool supervisor: {err}"));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkerArgs {
    pub run: RunFlags,
    pub tasks_dir: Option<String>,
    pub db: Option<String>,
    pub sandbox_root: Option<String>,
    pub model: Option<String>,
    pub max_turns: i64,
    pub max_retries: i64,
    pub worktree_retention_days: i64,
    pub run_log_retention: i64,
    pub heartbeat: i64,
    pub poll_interval: i64,
    pub worker_id: Option<String>,
    pub concurrency: Option<String>,
    pub lease_seconds: f64,
    pub reconcile_seconds: f64,
    pub once: bool,
    pub supervisor_fd: Option<i32>,
    pub tasks: Vec<String>,
    pub with_prereqs: bool,
    pub scope_since: Option<String>,
}

impl Default for WorkerArgs {
    fn default() -> Self {
        Self {
            run: RunFlags::default(),
            tasks_dir: None,
            db: None,
            sandbox_root: None,
            model: None,
            max_turns: DEFAULT_MAX_TURNS,
            max_retries: DEFAULT_MAX_RETRIES,
            worktree_retention_days: i64::try_from(DEFAULT_RETENTION_DAYS).unwrap_or(i64::MAX),
            run_log_retention: i64::try_from(DEFAULT_RUN_LOG_RETENTION).unwrap_or(i64::MAX),
            heartbeat: DEFAULT_HEARTBEAT_SECONDS,
            poll_interval: DEFAULT_POLL_INTERVAL_SECONDS,
            worker_id: None,
            concurrency: None,
            lease_seconds: DEFAULT_LEASE_SECONDS,
            reconcile_seconds: DEFAULT_RECONCILE_SECONDS,
            once: false,
            supervisor_fd: None,
            tasks: Vec::new(),
            with_prereqs: false,
            scope_since: None,
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Args(WorkerArgs),
    Help(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgError {
    pub message: String,
}

impl ArgError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn render(&self) -> String {
        format!("{USAGE}flywheel worker: error: {}\n", self.message)
    }
}

impl fmt::Display for ArgError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flywheel worker: error: {}", self.message)
    }
}

impl std::error::Error for ArgError {}

pub const USAGE: &str = "usage: flywheel worker [-h] [--tasks-dir TASKS_DIR] [--db DB]
                       [--sandbox-root SANDBOX_ROOT] [--model MODEL]
                       [--max-turns MAX_TURNS] [--max-retries MAX_RETRIES]
                       [--worktree-retention-days WORKTREE_RETENTION_DAYS]
                       [--run-log-retention RUN_LOG_RETENTION]
                       [--heartbeat HEARTBEAT] [--poll-interval POLL_INTERVAL]
                       [--worker-id WORKER_ID] [--concurrency CONCURRENCY]
                       [--lease-seconds LEASE_SECONDS]
                       [--reconcile-seconds RECONCILE_SECONDS] [--once]
                       [--task TASK] [--with-prereqs] [--source SOURCE]
                       [--repo OWNER/NAME] [--label LABEL]
                       [--require-triage-receipt] [--sandbox SANDBOX]
                       [--image IMAGE] [--agent AGENT] [--effort EFFORT]
                       [--account ACCOUNT] [--base BASE]
                       [--setting-sources LIST] [--permission-mode MODE]
";

pub const HELP: &str = "usage: flywheel worker [-h] [--tasks-dir TASKS_DIR] [--db DB]
                       [--sandbox-root SANDBOX_ROOT] [--model MODEL]
                       [--max-turns MAX_TURNS] [--max-retries MAX_RETRIES]
                       [--worktree-retention-days WORKTREE_RETENTION_DAYS]
                       [--run-log-retention RUN_LOG_RETENTION]
                       [--heartbeat HEARTBEAT] [--poll-interval POLL_INTERVAL]
                       [--worker-id WORKER_ID] [--concurrency CONCURRENCY]
                       [--lease-seconds LEASE_SECONDS]
                       [--reconcile-seconds RECONCILE_SECONDS] [--once]
                       [--task TASK] [--with-prereqs] [--source SOURCE]
                       [--repo OWNER/NAME] [--label LABEL]
                       [--require-triage-receipt] [--sandbox SANDBOX]
                       [--image IMAGE] [--agent AGENT] [--effort EFFORT]
                       [--account ACCOUNT] [--base BASE]
                       [--setting-sources LIST] [--permission-mode MODE]

Git-worktree worker: drive the project's tasks (under $FLYWHEEL_HOME/projects/
<id>/tasks/active/), each in its own worktree, landing on done and parking on
failure.

options:
  -h, --help            show this help message and exit
  --tasks-dir TASKS_DIR
  --db DB
  --sandbox-root SANDBOX_ROOT
                        Root under which each task's worktree is created
                        (default: the project's worktrees/ under
                        $FLYWHEEL_HOME). Relative paths anchor at the repo
                        root.
  --model MODEL
  --max-turns MAX_TURNS
  --max-retries MAX_RETRIES
  --worktree-retention-days WORKTREE_RETENTION_DAYS
  --run-log-retention RUN_LOG_RETENTION
                        Cap on per-run telemetry JSONL files kept under
                        logs/runs/ beside the store; the oldest past the cap are
                        reclaimed each cycle so the most-recent runs survive
                        (0 disables).
  --heartbeat HEARTBEAT
                        Per-in-flight-task progress line every N seconds (0
                        disables).
  --poll-interval POLL_INTERVAL
                        Seconds to wait between drain cycles when idle.
  --worker-id WORKER_ID
  --concurrency CONCURRENCY
                        Worker pool size: how many tasks this invocation
                        drives concurrently. Overrides the `concurrency`
                        config key (default 1). Must resolve to an integer
                        >= 1.
  --lease-seconds LEASE_SECONDS
  --reconcile-seconds RECONCILE_SECONDS
                        Steering bridge: re-list the work source every N
                        seconds and interrupt in-flight runs whose item
                        vanished (e.g. its task file was deleted). 0 disables
                        (default: 15).
  --once                Run a single drain cycle and exit (no daemon loop).
  --task TASK           Run only this task (repeatable): nothing else is
                        selected, and the worker exits once every named task
                        is verified, failed, or parked (exit 0 only when all
                        verified). A task whose prerequisites are not done is
                        refused.
  --with-prereqs        With --task: also run the named tasks' not-done
                        prerequisites (transitively), before them.
  --source SOURCE       Work source: directory (default: the project's tasks
                        dir), github (issues), github_ci (failed CI runs), or
                        github_review (PR review threads).
  --repo OWNER/NAME     The GitHub repository a github* source reads.
  --label LABEL         The github source's issue label (default: flywheel).
  --require-triage-receipt
                        github source: only run issues a triage pass marked
                        ready (team mode).
  --sandbox SANDBOX     Execution backend: worktree (default) or container
                        (the agent runs in a Docker container against the
                        bind-mounted worktree).
  --image IMAGE         The container backend's image (required with
                        --sandbox container).
  --agent AGENT         The agent adapter: claude-code (default), codex
                        or gemini.
  --effort EFFORT       The task agent's reasoning effort, as the agent names it
                        (default: the agent's own; low, medium and high work
                        for every adapter).
  --account ACCOUNT     Run every agent under this account of the --agent
                        (fw hub account ls): a Claude token file under
                        $FLYWHEEL_HOME/hub/claude-accounts/, read at each
                        agent spawn, or a Codex login's home under
                        $FLYWHEEL_HOME/hub/codex-accounts/. Not with
                        --agent gemini or --sandbox container.
  --base BASE           Cut every task's worktree from this local branch and
                        land onto it, instead of the checked-out branch. A
                        branch made at a past commit (git branch NAME SHA)
                        replays tasks at that commit, off the operator's
                        branch.
  --setting-sources LIST
                        The Claude Code settings layers the task agent loads,
                        a comma list of user, project, local (default: user,
                        project). project,local leaves out every user-level
                        layer (fw eval pins agent setups this way).
  --permission-mode MODE
                        The task agent's permission mode: bypassPermissions
                        (default), plan, or default.
";

pub const SUPERVISOR_FD_FLAG: &str = "--supervisor-fd";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arity {
    Flag,
    One,
}

const OPTIONS: [(&str, Arity); 33] = [
    ("-h", Arity::Flag),
    ("--help", Arity::Flag),
    ("--tasks-dir", Arity::One),
    ("--db", Arity::One),
    ("--sandbox-root", Arity::One),
    ("--model", Arity::One),
    ("--max-turns", Arity::One),
    ("--max-retries", Arity::One),
    ("--worktree-retention-days", Arity::One),
    ("--run-log-retention", Arity::One),
    ("--heartbeat", Arity::One),
    ("--poll-interval", Arity::One),
    ("--worker-id", Arity::One),
    ("--concurrency", Arity::One),
    ("--lease-seconds", Arity::One),
    ("--reconcile-seconds", Arity::One),
    ("--once", Arity::Flag),
    ("--task", Arity::One),
    ("--with-prereqs", Arity::Flag),
    ("--source", Arity::One),
    ("--repo", Arity::One),
    ("--label", Arity::One),
    ("--require-triage-receipt", Arity::Flag),
    ("--sandbox", Arity::One),
    ("--image", Arity::One),
    ("--agent", Arity::One),
    ("--effort", Arity::One),
    ("--account", Arity::One),
    ("--base", Arity::One),
    ("--setting-sources", Arity::One),
    ("--permission-mode", Arity::One),
    (SUPERVISOR_FD_FLAG, Arity::One),
    (crate::scoped::SCOPE_SINCE_FLAG, Arity::One),
];

fn is_negative_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (rest, None),
    };
    let int_ok = int_part.chars().all(|c| c.is_ascii_digit());
    match frac_part {
        None => int_ok && !int_part.is_empty(),
        Some(f) => {
            int_ok
                && f.chars().all(|c| c.is_ascii_digit())
                && !(int_part.is_empty() && f.is_empty())
        }
    }
}

fn looks_like_option(token: &str) -> bool {
    token.starts_with('-') && token.len() > 1 && !is_negative_number(token)
}

fn resolve_option(token: &str) -> Result<Option<(&'static str, Arity)>, ArgError> {
    if let Some(spec) = OPTIONS.iter().find(|(name, _)| *name == token) {
        return Ok(Some(*spec));
    }
    if !token.starts_with("--") {
        return Ok(None);
    }
    let matches: Vec<(&'static str, Arity)> = OPTIONS
        .iter()
        .filter(|(name, _)| {
            name.starts_with("--")
                && name.starts_with(token)
                && *name != SUPERVISOR_FD_FLAG
                && *name != crate::scoped::SCOPE_SINCE_FLAG
        })
        .copied()
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0])),
        _ => {
            let names: Vec<&str> = matches.iter().map(|(name, _)| *name).collect();
            Err(ArgError::new(format!(
                "ambiguous option: {token} could match {}",
                names.join(", ")
            )))
        }
    }
}

fn parse_int_flag(name: &str, raw: &str) -> Result<i64, ArgError> {
    parse_py_int(raw)
        .ok_or_else(|| ArgError::new(format!("argument {name}: invalid int value: '{raw}'")))
}

fn parse_float_flag(name: &str, raw: &str) -> Result<f64, ArgError> {
    let text = raw.trim();
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    if text.is_empty() {
        return Err(ArgError::new(format!(
            "argument {name}: invalid float value: '{raw}'"
        )));
    }
    cleaned
        .parse::<f64>()
        .map_err(|_| ArgError::new(format!("argument {name}: invalid float value: '{raw}'")))
}

pub fn parse_args(argv: &[String]) -> Result<Parsed, ArgError> {
    let mut args = WorkerArgs::default();
    let mut extras: Vec<String> = Vec::new();
    let mut iter = argv.iter().peekable();
    let mut only_positionals = false;
    while let Some(arg) = iter.next() {
        if only_positionals || !looks_like_option(arg) {
            extras.push(arg.clone());
            continue;
        }
        if arg == "--" {
            only_positionals = true;
            continue;
        }
        let (flag_text, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (arg.as_str(), None),
        };
        let Some((name, arity)) = resolve_option(flag_text)? else {
            extras.push(arg.clone());
            continue;
        };
        let value = match arity {
            Arity::Flag => {
                if let Some(value) = inline {
                    return Err(ArgError::new(format!(
                        "argument {name}: ignored explicit argument '{value}'"
                    )));
                }
                None
            }
            Arity::One => Some(match inline {
                Some(value) => value,
                None => match iter.peek() {
                    Some(next) if !looks_like_option(next) => {
                        let v = (*next).clone();
                        iter.next();
                        v
                    }
                    _ => {
                        return Err(ArgError::new(format!(
                            "argument {name}: expected one argument"
                        )));
                    }
                },
            }),
        };
        let v = value.unwrap_or_default();
        match name {
            "-h" | "--help" => return Ok(Parsed::Help(HELP.to_owned())),
            "--source" => args.run.source = Some(v),
            "--repo" => args.run.repo = Some(v),
            "--label" => args.run.label = Some(v),
            "--require-triage-receipt" => args.run.require_triage_receipt = true,
            "--sandbox" => args.run.sandbox = Some(v),
            "--image" => args.run.image = Some(v),
            "--agent" => args.run.agent = Some(v),
            "--effort" => args.run.effort = Some(v),
            "--account" => args.run.account = Some(v),
            "--base" => args.run.base = Some(v),
            "--setting-sources" => {
                args.run.setting_sources =
                    Some(v.split(',').map(|s| s.trim().to_owned()).collect());
            }
            "--permission-mode" => args.run.permission_mode = Some(v),
            "--tasks-dir" => args.tasks_dir = Some(v),
            "--db" => args.db = Some(v),
            "--sandbox-root" => args.sandbox_root = Some(v),
            "--model" => args.model = Some(v),
            "--max-turns" => args.max_turns = parse_int_flag(name, &v)?,
            "--max-retries" => args.max_retries = parse_int_flag(name, &v)?,
            "--worktree-retention-days" => {
                args.worktree_retention_days = parse_int_flag(name, &v)?;
            }
            "--run-log-retention" => args.run_log_retention = parse_int_flag(name, &v)?,
            "--heartbeat" => args.heartbeat = parse_int_flag(name, &v)?,
            "--poll-interval" => args.poll_interval = parse_int_flag(name, &v)?,
            "--worker-id" => args.worker_id = Some(v),
            "--concurrency" => args.concurrency = Some(v),
            "--lease-seconds" => args.lease_seconds = parse_float_flag(name, &v)?,
            "--reconcile-seconds" => args.reconcile_seconds = parse_float_flag(name, &v)?,
            "--once" => args.once = true,
            "--task" => {
                let id = v.trim();
                if id.is_empty() {
                    return Err(ArgError::new("argument --task: expected a task id"));
                }
                if !args.tasks.iter().any(|t| t == id) {
                    args.tasks.push(id.to_owned());
                }
            }
            "--with-prereqs" => args.with_prereqs = true,
            crate::scoped::SCOPE_SINCE_FLAG => args.scope_since = Some(v),
            SUPERVISOR_FD_FLAG => {
                let fd = i32::try_from(parse_int_flag(name, &v)?).map_err(|_| {
                    ArgError::new(format!("argument {name}: invalid int value: '{v}'"))
                })?;
                args.supervisor_fd = Some(fd);
            }
            _ => {}
        }
    }
    if !extras.is_empty() {
        return Err(ArgError::new(format!(
            "unrecognized arguments: {}",
            extras.join(" ")
        )));
    }
    if args.with_prereqs && args.tasks.is_empty() {
        return Err(ArgError::new("argument --with-prereqs: requires --task"));
    }
    Ok(Parsed::Args(args))
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn clamp_u64(value: i64) -> u64 {
    u64::try_from(value.max(0)).unwrap_or(0)
}

fn clamp_usize(value: i64) -> usize {
    usize::try_from(value.max(0)).unwrap_or(usize::MAX)
}

fn describe_cycle_error(err: &CycleError) -> String {
    match err.downcast_ref::<RunOnceError>() {
        Some(err) => format!("{}: {err}", err.kind()),
        None => err.to_string(),
    }
}

pub fn main(argv: &[String]) -> i32 {
    crate::pool::arm_stop_signals();
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = main_with(argv, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    code
}

pub fn main_with(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let args = match parse_args(argv) {
        Ok(Parsed::Args(args)) => args,
        Ok(Parsed::Help(text)) => {
            let _ = out.write_all(text.as_bytes());
            return 0;
        }
        Err(arg_error) => {
            let _ = err.write_all(arg_error.render().as_bytes());
            return 2;
        }
    };
    let lifeline = match args
        .supervisor_fd
        .map(crate::pool::adopt_supervisor_lifeline)
        .transpose()
    {
        Ok(lifeline) => lifeline,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: {failure}");
            return 2;
        }
    };
    let repo_root = match repo_root() {
        Ok(root) => root,
        Err(failure) => {
            let _ = writeln!(err, "{failure}");
            return 1;
        }
    };
    let log = make_logger("[worker]");

    let resolved: Result<_, PolicyError> = (|| {
        let mut policy = load_effective_policy(Access::Execute)?
            .filter(|p| p.project.is_some())
            .ok_or_else(|| PolicyError::Invalid("no home project for this repo".to_owned()))?;
        args.run.apply(&mut policy)?;
        if policy.account.is_some() {
            let home = Home::from_env().map_err(|e| PolicyError::Invalid(e.to_string()))?;
            policy.bind_account(&home)?;
        }
        let policy = Some(Arc::new(policy));
        let phase_base = resolve_landing_base(&repo_root, policy.as_deref(), Some(&log))?;
        let concurrency = resolve_concurrency(args.concurrency.as_deref(), policy.as_deref())?;
        let configured_root = args
            .sandbox_root
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let default_root = policy
            .as_deref()
            .and_then(|p| p.project.as_ref())
            .map(|p| p.paths().worktrees())
            .ok_or_else(|| PolicyError::Invalid("no home project for this repo".to_owned()))?;
        let worktrees_dir =
            resolve_sandbox_root(configured_root.as_deref(), &repo_root, &default_root);
        Ok((policy, phase_base, concurrency, worktrees_dir))
    })();
    let (policy, phase_base, concurrency, worktrees_dir) = match resolved {
        Ok(resolved) => resolved,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: policy error: {failure}");
            return 2;
        }
    };
    if let Some(p) = policy.as_deref()
        && p.distributed()
        && p.submit_strategy == MERGE_STRATEGY
    {
        log(
            "warning: the store is postgres (claims span machines) but land = \"merge\" \
             serializes landings through this machine's merge lock; workers on other machines \
             can race the base branch. Set land = \"pr\" with a merge queue for team mode \
             (fw docs team-mode).",
        );
    }
    let model = resolve_model(args.model.as_deref(), policy.as_deref());

    let Some(project) = policy.as_deref().and_then(|p| p.project.clone()) else {
        let _ = writeln!(err, "flywheel worker: no home project for this repo");
        return 2;
    };
    let project_paths = project.paths();
    let tasks_dir = args
        .tasks_dir
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project_paths.tasks());
    let db_path = args
        .db
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| project_paths.db());
    let lock_path = project_paths.merge_lock();
    let db_parent = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if let Err(failure) =
        std::fs::create_dir_all(&worktrees_dir).and_then(|()| std::fs::create_dir_all(&db_parent))
    {
        let _ = writeln!(err, "flywheel worker: {failure}");
        return 1;
    }

    let scope = match WorkerScope::open(&args, policy.as_deref(), &tasks_dir, &db_path, &repo_root)
    {
        Ok(scope) => scope,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: {failure}");
            return 2;
        }
    };
    let concurrency = match &scope {
        Some(scope) => {
            log(&scope.describe());
            let cap = u32::try_from(scope.len()).unwrap_or(u32::MAX).max(1);
            if concurrency > cap {
                log(&format!(
                    "concurrency {concurrency} capped to {cap}: the scope has {cap} task(s)"
                ));
            }
            concurrency.min(cap)
        }
        None => concurrency,
    };
    let scoped_member = scope.is_some() && args.supervisor_fd.is_some();

    if concurrency > 1 {
        let program = match crate::pool::member_program() {
            Ok(program) => program,
            Err(failure) => {
                let _ = writeln!(err, "flywheel worker: {failure}");
                return 1;
            }
        };
        let member_flags = scope
            .as_ref()
            .map(|scope| scope.member_flags(&args))
            .unwrap_or_default();
        let code = crate::pool::run_pool(
            program,
            &args,
            &member_flags,
            concurrency,
            args.model.as_deref().filter(|m| !m.is_empty()),
            &db_path,
            args.worker_id.as_deref(),
            Arc::clone(&log),
        );
        return match &scope {
            Some(scope) => report_scope(scope, code, out, &log),
            None => code,
        };
    }

    let environ = environ_from_process();
    let protected_paths = policy
        .as_deref()
        .map(|p| p.protected_paths.clone())
        .unwrap_or_default();
    let (on_done, on_failure) = policy.as_deref().map_or_else(
        || ("destroy".to_owned(), "park".to_owned()),
        |p| {
            (
                p.sandbox.retention.on_done.clone(),
                p.sandbox.retention.on_failure.clone(),
            )
        },
    );
    let grader_env = policy
        .as_deref()
        .and_then(|p| resolve_grader_env(&p.sandbox.env, Some(&environ)));
    let registries = default_store_registries();
    let submit_store = match build_store(
        &registries,
        &store_config_for(policy.as_deref(), &db_path),
        &environ,
    ) {
        Ok(store) => store,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: store error: {failure}");
            return 1;
        }
    };
    let held_out_source = build_held_out_source(policy.as_deref(), &repo_root).map(Arc::new);
    if let Some(source) = &held_out_source {
        if let Err(failure) = source.check_root() {
            let _ = writeln!(err, "flywheel worker: held-out gate unusable: {failure}");
            return 1;
        }
        log(&format!(
            "held-out gate active root={}",
            source.root.display()
        ));
    }
    let held_out: Option<Arc<dyn HeldOutGraderSource>> = held_out_source
        .clone()
        .map(|source| source as Arc<dyn HeldOutGraderSource>);
    let ledger: Arc<dyn LandingLedger> = Arc::new(Arc::clone(&submit_store));
    let mut build_request = SubmitBuildRequest::new(
        repo_root.clone(),
        tasks_dir.clone(),
        worktrees_dir.clone(),
        phase_base.clone(),
        lock_path.clone(),
        Arc::clone(&log),
    )
    .with_protected_paths(protected_paths)
    .with_retention(on_done, on_failure)
    .with_store(ledger)
    .with_resolve_conflict(make_agents_resolve_conflict_with_credential(
        policy
            .as_deref()
            .and_then(|p| p.agent_id.as_deref())
            .unwrap_or(DEFAULT_AGENT_ID),
        None,
        None,
        policy.as_deref().and_then(|p| p.agent_credential.clone()),
    ));
    if let Some(policy) = policy.clone() {
        build_request = build_request.with_policy(policy);
    }
    if let Some(env) = grader_env {
        build_request = build_request.with_grader_env(env);
    }
    if let Some(source) = held_out.clone() {
        build_request = build_request.with_held_out_source(source);
    }
    let registry = worker_registry();
    let strategy_name = strategy_name_for(policy.as_deref()).to_owned();
    let submitter = match registry.build(&strategy_name, &build_request) {
        Ok(strategy) => strategy,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: {failure}");
            return 2;
        }
    };
    let run_strategy = match wrap_for_backend(
        submitter,
        policy.as_deref(),
        model.as_deref(),
        &environ,
        &log,
    ) {
        Ok(strategy) => strategy,
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: {failure}");
            return 2;
        }
    };
    let layout = LandingLayout {
        repo_root: repo_root.clone(),
        lock_path,
        phase_base: phase_base.clone(),
        log: Arc::clone(&log),
    };

    let run_logs_dir = runs_dir_for_logs_root(&db_parent.join("logs"));
    log(&format!(
        "started pid={} base={phase_base} db={} concurrency={concurrency}",
        std::process::id(),
        db_path.display()
    ));
    log(&format!(
        "tasks={} worktrees={} logs={}",
        tasks_dir.display(),
        worktrees_dir.display(),
        run_logs_dir.display()
    ));
    if let Some(policy) = policy.as_deref()
        && policy.project.is_some()
    {
        sweep_transcript_retention(&run_logs_dir, policy.transcript_retention_days, &*log);
    }

    let _orphan_reap = spawn_container_orphan_reap(Arc::clone(&log));
    let mut heartbeat = Heartbeat::new(
        &db_path,
        args.heartbeat,
        make_logger("[heartbeat]"),
        policy.clone(),
    )
    .start();

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Arc::new(runtime),
        Err(failure) => {
            let _ = writeln!(err, "flywheel worker: {failure}");
            return 1;
        }
    };
    let stop = StopFlag::new();
    let shutdown = ShutdownSignal::new();
    arm_signals(&runtime, stop.clone(), shutdown.clone(), Arc::clone(&log));
    if let Some(signum) = crate::pool::take_stop_signal() {
        let _context = runtime.enter();
        begin_shutdown(
            &stop,
            &shutdown,
            &log,
            &format!("signal {signum} during startup"),
        );
    }
    if let Some(lifeline) = lifeline {
        arm_supervisor_lifeline(
            &runtime,
            lifeline,
            stop.clone(),
            shutdown.clone(),
            Arc::clone(&log),
        );
    }

    let cycle_log = Arc::clone(&log);
    let retention_days = clamp_u64(args.worktree_retention_days);
    let run_log_retention = clamp_usize(args.run_log_retention);
    let mut last_waiting: Option<String> = None;
    let mut last_harness: Option<String> = None;
    let mut run_cycle = || -> Result<CycleOutcome, CycleError> {
        sweep_run_logs(&run_logs_dir, run_log_retention, &*cycle_log);
        retention_cadence_tick(
            &repo_root,
            &worktrees_dir,
            retention_days,
            &*cycle_log,
            &wall_clock_seconds,
        );
        let mut request = RunOnceRequest::new(
            Arc::clone(&run_strategy),
            layout.clone(),
            &tasks_dir,
            &db_path,
            &worktrees_dir,
        );
        let cycle_policy = with_harness(
            policy.as_ref(),
            &project.dir,
            &mut last_harness,
            &*cycle_log,
        );
        request.model = resolve_model(args.model.as_deref(), cycle_policy.as_deref());
        request.max_turns = clamp_u32(args.max_turns);
        request.max_retries = clamp_u32(args.max_retries);
        request.worker_id = args.worker_id.clone();
        request.lease_seconds = args.lease_seconds;
        request.reconcile_seconds = Some(args.reconcile_seconds).filter(|s| *s != 0.0);
        request.policy = cycle_policy;
        request.held_out_source = held_out.clone();
        request.shutdown = Some(shutdown.clone());
        request.runtime = Some(Arc::clone(&runtime));
        request.scope = scope.as_ref().map(|scope| scope.scope.clone());
        match run_once(request) {
            Ok(_) => match &scope {
                Some(scope) => match scope.verdict() {
                    Ok(verdict) if verdict.settled() => Ok(CycleOutcome::Settled),
                    Ok(verdict) => {
                        let waiting = verdict.waiting_line();
                        if last_waiting.as_deref() != Some(waiting.as_str()) {
                            log(&waiting);
                            last_waiting = Some(waiting);
                        }
                        Ok(CycleOutcome::Completed)
                    }
                    Err(failure) => Err(Box::new(failure) as CycleError),
                },
                None => Ok(CycleOutcome::Completed),
            },
            Err(RunOnceError::Interrupted(_)) => Ok(CycleOutcome::Interrupted),
            Err(failure) => Err(Box::new(failure) as CycleError),
        }
    };
    let should_stop = || stop.is_set();
    let sleep = |seconds: f64, stop: &dyn Fn() -> bool| interruptible_sleep(seconds, stop);
    let on_cycle_failure = |failure: &CycleError, n: u32| {
        log(&format!(
            "Cycle failed ({}) [{n}/{MAX_CONSECUTIVE_CYCLE_FAILURES}]",
            describe_cycle_error(failure)
        ));
    };
    let on_give_up = |_n: u32| {
        log("Too many consecutive cycle failures; exiting for operator inspection.");
    };
    let on_permanent_stop = |failure: &CycleError| {
        log(&format!(
            "Cycle hit a permanent fault ({}); stopping the worker loop after one cycle for \
             operator inspection (retrying cannot reconcile it).",
            describe_cycle_error(failure)
        ));
    };
    let on_interrupt = || {
        log("Interrupted mid-run; in-flight task finalized to interrupted. Shutting down.");
    };
    let hooks = LoopHooks {
        before_cycle: None,
        on_cycle_failure: Some(&on_cycle_failure),
        on_give_up: Some(&on_give_up),
        on_permanent_stop: Some(&on_permanent_stop),
        on_interrupt: Some(&on_interrupt),
        max_cycles: None,
    };
    let code = run_daemon_loop(
        &mut run_cycle,
        args.once,
        args.poll_interval as f64,
        &should_stop,
        &sleep,
        &hooks,
    );
    heartbeat.stop();
    let code = match &scope {
        Some(scope) if scoped_member => {
            if let Ok(verdict) = scope.verdict() {
                log(&verdict.summary());
            }
            code
        }
        Some(scope) => report_scope(scope, code, out, &log),
        None => code,
    };
    log("Shutting down.");
    code
}

fn report_scope(scope: &WorkerScope, loop_code: i32, out: &mut dyn Write, log: &Logger) -> i32 {
    match scope.verdict() {
        Ok(verdict) => {
            let _ = writeln!(out, "{}", verdict.summary());
            crate::scoped::exit_code(loop_code, &verdict)
        }
        Err(failure) => {
            log(&format!("reading the scope's outcome failed: {failure}"));
            if loop_code != 0 { loop_code } else { 1 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submitter::merge_lock;
    use crate::submitter::test_support::{commit, git_ok, init_repo, rev, task_file};
    use flywheel_core::agents_invoke::CredentialSource;
    use flywheel_core::envelope::{EnvelopeResult, Intent, ValidEnvelope};
    use flywheel_core::events::DomainEventPayload;
    use flywheel_core::harness::HarnessConfig;
    use flywheel_core::invoker::{InvocationSignals, IterationResult};
    use flywheel_core::lifecycle::{Lifecycle, Status};
    use flywheel_core::store::{
        AttemptStore, ControlCommandStore, DomainEventStore, LifecycleFilter, LifecycleStore,
    };
    use flywheel_core::store_sqlite::SqliteStore;
    use flywheel_core::task::Task;
    use flywheel_orchestrator::orchestrate::{AgentPrimitives, RunMode};
    use flywheel_orchestrator::strategy::PlainDirectoryStrategy;
    use std::fs;
    use std::sync::Mutex;

    fn quiet() -> Logger {
        Arc::new(|_m: &str| {})
    }

    fn capture() -> (Logger, Arc<Mutex<Vec<String>>>) {
        let lines: Arc<Mutex<Vec<String>>> = Arc::default();
        let sink = Arc::clone(&lines);
        (
            Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned())),
            lines,
        )
    }

    fn policy() -> WorkPolicy {
        WorkPolicy::default()
    }

    #[test]
    fn each_agent_binds_its_own_harness_on_the_local_backend() {
        let dir = tempfile::tempdir().unwrap();
        flywheel_orchestrator::harness::Manifest::single(
            flywheel_orchestrator::harness::Setup {
                rules: Some("Be brief.".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .save(&flywheel_orchestrator::harness::path_in(dir.path()))
        .unwrap();
        let lines = Mutex::new(Vec::new());
        let log = |l: &str| lines.lock().unwrap().push(l.to_owned());
        let mut last = None;
        let claude = Arc::new(policy());
        let bound = with_harness(Some(&claude), dir.path(), &mut last, &log).unwrap();
        assert!(bound.harness.is_some());
        with_harness(Some(&claude), dir.path(), &mut last, &log);
        assert_eq!(lines.lock().unwrap().len(), 1);

        let codex = Arc::new(WorkPolicy {
            agent_id: Some("codex".into()),
            ..policy()
        });
        let mut last = None;
        let bound = with_harness(Some(&codex), dir.path(), &mut last, &log).unwrap();
        assert!(
            bound.harness.is_none(),
            "claude-code's harness is not codex's"
        );
        flywheel_orchestrator::harness::Manifest::single(
            flywheel_orchestrator::harness::Setup {
                rules: Some("Commit early.".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .save(&flywheel_orchestrator::harness::path_for(
            dir.path(),
            "codex",
        ))
        .unwrap();
        let bound = with_harness(Some(&codex), dir.path(), &mut last, &log).unwrap();
        assert_eq!(
            bound.harness.as_ref().unwrap().setup.rules.as_deref(),
            Some("Commit early.")
        );
        let mut container = policy();
        container.sandbox.backend = "container".into();
        let mut last = None;
        let bound = with_harness(Some(&Arc::new(container)), dir.path(), &mut last, &log).unwrap();
        assert!(bound.harness.is_none());
        let lines = lines.lock().unwrap();
        assert!(lines[1].contains("the repo's own setup"), "{lines:?}");
        assert!(
            lines[3].contains("not applied under the container backend"),
            "{lines:?}"
        );
    }

    fn submitter(repo: &Path) -> GitWorktreeSubmitter {
        let worktrees = repo.join(".flywheel").join("worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        GitWorktreeSubmitter::new(
            repo,
            repo.join(".flywheel").join("tasks"),
            worktrees,
            "main",
            repo.join(".flywheel").join(".merge.lock"),
            quiet(),
        )
    }

    fn args(argv: &[&str]) -> WorkerArgs {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        match parse_args(&argv).unwrap() {
            Parsed::Args(args) => args,
            Parsed::Help(_) => panic!("help requested"),
        }
    }

    fn arg_error(argv: &[&str]) -> String {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        parse_args(&argv).unwrap_err().render()
    }

    fn live_row(detail: &str, iterations_completed: u64) -> LiveRunRow {
        LiveRunRow {
            run_id: "run-task-x".into(),
            task_id: "task-x".into(),
            status: Status::Running,
            attempt: Some(1),
            iteration: Some(2),
            last_kind: "ASSISTANT".into(),
            last_detail: detail.into(),
            last_ts: Some(Utc::now()),
            tokens_total: 0,
            cost_usd_total: 0.0,
            cost_estimated: false,
            context: None,
            turns_total: 0,
            iterations_completed,
            awaiting_instruction: None,
            started_at: None,
            worker_id: None,
        }
    }

    #[test]
    fn log_line_is_stamped_prefixed_and_spaced() {
        let now = DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            format_log_line("[worker]", "hello", now),
            "2026-01-02T03:04:05Z [worker] hello"
        );
    }

    #[test]
    fn heartbeat_renders_breadcrumb_totals_and_action() {
        let mut row = live_row("Edit(file_path=x.py)", 3);
        row.task_id = "task-h".into();
        row.attempt = Some(2);
        row.iteration = Some(3);
        row.tokens_total = 2500;
        row.cost_usd_total = 0.123_456;
        row.turns_total = 7;
        let line = format_heartbeat(&row, Utc::now());
        assert!(
            line.starts_with("task-h running attempt=2 iter=3 "),
            "{line}"
        );
        assert!(
            line.contains("tokens=2500 cost=$0.1235 turns=7 age=0s ASSISTANT Edit(file_path=x.py)")
        );
    }

    #[test]
    fn heartbeat_renders_working_placeholder_before_the_first_iteration() {
        let line = format_heartbeat(&live_row("x", 0), Utc::now());
        assert!(line.contains("working (iteration 1 in progress; no usage reported yet)"));
        assert!(!line.contains("tokens=0"));
        let mut row = live_row("x", 0);
        row.tokens_total = 900;
        let line = format_heartbeat(&row, Utc::now());
        assert!(line.contains(" tokens=900 cost=-- turns=0 "), "{line}");
    }

    #[test]
    fn heartbeat_unknown_breadcrumb_renders_question_marks_and_dash() {
        let mut row = live_row("(no activity yet)", 0);
        row.attempt = None;
        row.iteration = None;
        row.last_kind = "(none)".into();
        row.last_ts = None;
        let line = format_heartbeat(&row, Utc::now());
        assert!(line.contains("attempt=? iter=?"), "{line}");
        assert!(
            line.contains("age=\u{2014} (none) (no activity yet)"),
            "{line}"
        );
    }

    #[test]
    fn heartbeat_truncates_overlong_detail_with_an_ellipsis() {
        let line = format_heartbeat(&live_row(&"z".repeat(5000), 1), Utc::now());
        assert!(line.chars().count() < HEARTBEAT_DETAIL_MAX_WIDTH + 200);
        assert!(line.ends_with('\u{2026}'));
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab\u{2026}");
    }

    #[test]
    fn heartbeat_lines_reads_live_rows_from_the_store_and_is_quiet_when_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("flywheel.sqlite");
        assert!(heartbeat_lines(&db, None, Utc::now()).unwrap().is_empty());
        let mut heartbeat = Heartbeat::new(&db, 1, quiet(), None).start();
        heartbeat.stop();
        heartbeat.stop();
        let idle = Heartbeat::new(&db, 0, quiet(), None).start();
        assert!(idle.thread.is_none());
    }

    #[test]
    fn resolve_model_precedence() {
        let p = WorkPolicy {
            model: Some("claude-from-policy".into()),
            ..policy()
        };
        assert_eq!(
            resolve_model(Some("claude-from-flag"), Some(&p)).as_deref(),
            Some("claude-from-flag")
        );
        assert_eq!(
            resolve_model(None, Some(&p)).as_deref(),
            Some("claude-from-policy")
        );
        assert_eq!(
            resolve_model(Some(""), Some(&p)).as_deref(),
            Some("claude-from-policy")
        );
        assert_eq!(resolve_model(None, None), None);
        assert_eq!(resolve_model(None, Some(&policy())), None);
    }

    #[test]
    fn resolve_concurrency_precedence_and_validation() {
        assert_eq!(resolve_concurrency(None, None).unwrap(), 1);
        let four = WorkPolicy {
            worker_concurrency: 4,
            ..policy()
        };
        assert_eq!(resolve_concurrency(None, Some(&four)).unwrap(), 4);
        let three = WorkPolicy {
            worker_concurrency: 3,
            ..policy()
        };
        assert_eq!(resolve_concurrency(Some("1"), Some(&three)).unwrap(), 1);
        let one = WorkPolicy {
            worker_concurrency: 1,
            ..policy()
        };
        assert_eq!(resolve_concurrency(Some("3"), Some(&one)).unwrap(), 3);
        let zero = WorkPolicy {
            worker_concurrency: 0,
            ..WorkPolicy::default()
        };
        assert_eq!(resolve_concurrency(Some("3"), Some(&zero)).unwrap(), 3);
        for bad in ["0", "-2", "two"] {
            let err = resolve_concurrency(Some(bad), None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("concurrency"), "{err}");
        }
        assert_eq!(
            resolve_concurrency(Some("two"), None)
                .unwrap_err()
                .to_string(),
            "--concurrency / the concurrency config key must be an integer >= 1, got 'two'"
        );
        assert_eq!(
            resolve_concurrency(None, Some(&zero))
                .unwrap_err()
                .to_string(),
            "--concurrency / the concurrency config key must resolve to an integer >= 1, got 0"
        );
        assert_eq!(resolve_concurrency(Some(" +2 "), None).unwrap(), 2);
    }

    #[test]
    fn build_held_out_source_activates_only_on_registrations_in_the_project_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_root = tmp.path().join("repo");
        assert!(build_held_out_source(None, &repo_root).is_none());
        assert!(build_held_out_source(Some(&policy()), &repo_root).is_none());
        let project = tmp.path().join("home/projects/p1");
        let bound = WorkPolicy {
            project: Some(flywheel_orchestrator::policy::ProjectBinding {
                id: "p1".into(),
                dir: project.clone(),
                repo_root: repo_root.clone(),
            }),
            ..policy()
        };
        let held_out = project.join("held-out");
        assert!(build_held_out_source(Some(&bound), &repo_root).is_none());
        fs::create_dir_all(&held_out).unwrap();
        assert!(build_held_out_source(Some(&bound), &repo_root).is_none());
        fs::create_dir_all(held_out.join("t1")).unwrap();
        assert_eq!(
            build_held_out_source(Some(&bound), &repo_root)
                .unwrap()
                .root,
            held_out
        );
    }

    #[test]
    fn landing_base_falls_back_to_the_checked_out_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        assert_eq!(resolve_landing_base(&repo, None, None).unwrap(), "main");
        assert_eq!(
            resolve_landing_base(&repo, Some(&policy()), None).unwrap(),
            "main"
        );
    }

    #[test]
    fn landing_base_refuses_the_checked_out_branch_and_detached_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let p = WorkPolicy {
            submit_base: Some("main".into()),
            ..policy()
        };
        let err = resolve_landing_base(&repo, Some(&p), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(
                "configured landing base 'main' is the operator's currently-checked-out branch"
            ),
            "{err}"
        );
        git_ok(&repo, &["checkout", "--detach"]);
        let err = resolve_landing_base(&repo, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("worker started on detached HEAD"), "{err}");
        assert_eq!(resolve_landing_base(&repo, Some(&p), None).unwrap(), "main");
    }

    #[test]
    fn base_flag_replays_at_a_past_commit_and_refuses_a_missing_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let past = rev(&repo, "main");
        commit(&repo, "later.txt", "x", "a later commit");
        let p = |base: &str| WorkPolicy {
            submit_base: Some(base.into()),
            ..policy()
        };
        let err = resolve_landing_base(&repo, Some(&p("eval/t1")), None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("landing base 'eval/t1' is not a local branch"),
            "{err}"
        );
        git_ok(&repo, &["branch", "eval/t1", &past]);
        assert_eq!(
            resolve_landing_base(&repo, Some(&p("eval/t1")), None).unwrap(),
            "eval/t1"
        );
        assert_eq!(rev(&repo, "eval/t1"), past);
        assert_eq!(
            args(&["--base", "eval/t1"]).run.base.as_deref(),
            Some("eval/t1")
        );
        assert!(HELP.contains("--base BASE") && USAGE.contains("[--base BASE]"));
        let parsed = args(&[
            "--setting-sources",
            "project, local",
            "--permission-mode",
            "plan",
        ]);
        assert_eq!(
            parsed.run.setting_sources,
            Some(vec!["project".to_owned(), "local".to_owned()])
        );
        assert_eq!(parsed.run.permission_mode.as_deref(), Some("plan"));
        assert!(
            HELP.contains("--setting-sources LIST") && USAGE.contains("[--permission-mode MODE]")
        );
    }

    #[test]
    fn configured_base_is_fetched_fresh_from_its_remote() {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream");
        init_repo(&upstream);
        let repo = tmp.path().join("repo");
        git_ok(
            tmp.path(),
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
        );
        git_ok(&repo, &["checkout", "-q", "-b", "feature"]);
        let advanced = commit(&upstream, "new.txt", "x", "advance upstream");
        assert_ne!(rev(&repo, "main"), advanced);
        let (log, lines) = capture();
        let p = WorkPolicy {
            submit_base: Some("main".into()),
            ..policy()
        };
        assert_eq!(
            resolve_landing_base(&repo, Some(&p), Some(&log)).unwrap(),
            "main"
        );
        assert_eq!(rev(&repo, "main"), advanced);
        assert!(lines.lock().unwrap().is_empty());
        fetch_base_fresh(&repo, "nope", Some(&log)).unwrap();
        let logged = lines.lock().unwrap().join("\n");
        assert!(
            logged.contains("fresh fetch of base 'nope' from 'origin' failed"),
            "{logged}"
        );
        fetch_base_fresh(&upstream, "main", Some(&log)).unwrap();
    }

    #[test]
    fn repo_root_outside_a_repository_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let result = repo_root_at(tmp.path());
        assert_eq!(
            result.unwrap_err().to_string(),
            "ERROR: not inside a git repository."
        );
    }

    #[test]
    fn run_task_options_map_every_request_field() {
        let store = Arc::new(flywheel_core::store_memory::InMemoryStore::new());
        let config = HarnessConfig {
            max_retries: 3,
            max_cost_usd: 2.5,
            max_tokens: 1000,
            wall_clock_seconds: 60,
            rubric_judge_max_turns: 9,
            checkpoint_nudge_seconds: 42.0,
            grader_env: Some(BTreeMap::from([("K".to_owned(), "V".to_owned())])),
            landability_gate: Some(Arc::new(|| None)),
            checkpoint_progress_probe: Some(Arc::new(|| None)),
            ..HarnessConfig::default()
        };
        let request = RunTaskRequest {
            task: Task::new("goal", Vec::new()).with_id("t1"),
            lifecycle: Lifecycle::new("t1").with_run_id("run-7"),
            mode: RunMode::Fresh,
            store,
            sandbox: PathBuf::from("/sb"),
            agent: AgentPrimitives {
                agent_id: Some("codex".into()),
                effort: Some("low".into()),
                agent_transport: Some("cli".into()),
                permission_mode: "default".into(),
                skills: PolicySkills::List(vec!["fw-spec".into()]),
                allowed_tools: vec!["Bash".into()],
                denied_tools: vec!["WebFetch".into()],
                setting_sources: Some(vec!["project".into()]),
                mcp_servers: vec!["serena".into()],
                mcp_strict: true,
                exec_enabled: true,
                exec_auto_allow: false,
                agent_env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                grader_env: None,
                credential: None,
                append_system_prompt: None,
                harness: None,
                commit_branch: Some("flywheel/p/t1".into()),
            },
            invoke: None,
            config,
            model: Some("claude-x".into()),
            max_turns: 11,
            max_retries: 3,
            worker_id: "w-1".into(),
            source_ref: "ref:t1".into(),
            telemetry_root: None,
            sink: None,
            now: Arc::new(Utc::now),
            shutdown: Some(ShutdownSignal::new()),
            log: None,
        };
        let options = run_task_options_for(&request, None, EventsMode::Json);
        assert_eq!(options.agent_id.as_deref(), Some("codex"));
        assert_eq!(options.agent.model.as_deref(), Some("claude-x"));
        assert_eq!(options.agent.max_turns, 11);
        assert_eq!(options.agent.permission_mode, "default");
        assert_eq!(
            options.agent.commit_branch.as_deref(),
            Some("flywheel/p/t1")
        );
        assert_eq!(
            options.agent.skills,
            CoreSkills::Named(vec!["fw-spec".into()])
        );
        assert_eq!(options.agent.allowed_tools, vec!["Bash"]);
        assert_eq!(options.agent.denied_tools, vec!["WebFetch"]);
        assert_eq!(options.agent.setting_sources, Some(vec!["project".into()]));
        assert_eq!(options.agent.mcp_servers, vec!["serena"]);
        assert!(options.agent.mcp_strict && options.agent.exec_enabled);
        assert!(!options.agent.exec_auto_allow);
        assert_eq!(
            options.agent.agent_env.get("A").map(String::as_str),
            Some("1")
        );
        assert_eq!(options.agent.transport.as_deref(), Some("cli"));
        assert_eq!(options.max_retries, Some(3));
        assert_eq!(
            options
                .grader_env
                .as_ref()
                .unwrap()
                .get("K")
                .map(String::as_str),
            Some("V")
        );
        assert_eq!(options.max_cost_usd, 2.5);
        assert_eq!(options.max_tokens, 1000);
        assert_eq!(options.wall_clock_seconds, 60);
        assert_eq!(options.rubric_judge_max_turns, Some(9));
        assert_eq!(options.checkpoint_nudge_seconds, Some(42.0));
        assert!(options.landability_gate.is_some() && options.checkpoint_progress_probe.is_some());
        assert_eq!(options.run_id.as_deref(), Some("run-7"));
        assert_eq!(options.source.as_deref(), Some("ref:t1"));
        assert_eq!(options.worker_id.as_deref(), Some("w-1"));
        assert!(options.store.is_some() && options.shutdown.is_some());
        assert_eq!(options.events, EventsMode::Json);
        assert!(options.deadlines.is_some());
        assert_eq!(
            core_skills(&PolicySkills::Named("all".into())),
            CoreSkills::All
        );
        assert_eq!(
            core_skills(&PolicySkills::Named("none".into())),
            CoreSkills::Named(vec![])
        );
        assert_eq!(
            core_skills(&PolicySkills::Named("one".into())),
            CoreSkills::Named(vec!["one".into()])
        );
        assert!(format!("{:?}", CoreRunTask::new("/db")).contains("CoreRunTask"));
    }

    #[test]
    fn worktree_backend_returns_the_strategy_unchanged() {
        let inner: Arc<dyn SubmitStrategy> = Arc::new(PlainDirectoryStrategy::new("/tmp/x"));
        let out =
            wrap_for_backend(Arc::clone(&inner), None, None, &BTreeMap::new(), &quiet()).unwrap();
        assert!(Arc::ptr_eq(&inner, &out));
        let p = policy();
        let out = wrap_for_backend(
            Arc::clone(&inner),
            Some(&p),
            Some("m"),
            &BTreeMap::new(),
            &quiet(),
        )
        .unwrap();
        assert!(Arc::ptr_eq(&inner, &out));
    }

    #[test]
    fn container_backend_wraps_with_the_resolved_model_and_logs_selection() {
        let inner: Arc<dyn SubmitStrategy> = Arc::new(PlainDirectoryStrategy::new("/tmp/x"));
        let mut p = policy();
        RunFlags {
            sandbox: Some("container".into()),
            image: Some("img:1".into()),
            ..RunFlags::default()
        }
        .apply(&mut p)
        .unwrap();
        p.sandbox.container.auth = "none".into();
        let (log, lines) = capture();
        let out = wrap_for_backend(
            Arc::clone(&inner),
            Some(&p),
            Some("claude-w"),
            &BTreeMap::new(),
            &log,
        )
        .unwrap();
        assert!(!Arc::ptr_eq(&inner, &out));
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            ["backend=container image=img:1 model=claude-w auth=none network=allow"]
        );
        let missing = wrap_for_backend(inner, Some(&p), None, &BTreeMap::new(), &quiet());
        assert!(matches!(missing, Err(ConfigError::MissingModel)));
    }

    #[test]
    fn container_invoke_configuration_carries_model_and_permissions() {
        let spec = ContainerInvokeSpec {
            agent_id: "claude-code".into(),
            working_directory: PathBuf::from("/workspace"),
            model: "claude-c".into(),
            permission_policy: "auto".into(),
            timeout_seconds: Some(5.0),
            effort: Some("low".into()),
            launch: Default::default(),
        };
        let configuration = container_agent_configuration(&spec);
        assert_eq!(configuration.reasoning_id.as_deref(), Some("low"));
        assert!(configuration.adapter_options.is_empty());
        assert_eq!(configuration.agent_id, "claude-code");
        assert_eq!(configuration.model_id.as_deref(), Some("claude-c"));
        assert_eq!(configuration.permission_policy, PermissionPolicy::Auto);
        let supervised = ContainerInvokeSpec {
            permission_policy: "supervised".into(),
            ..spec
        };
        assert_eq!(
            container_agent_configuration(&supervised).permission_policy,
            PermissionPolicy::Supervised
        );
        let builder = host_invoke_builder();
        let _invoke = builder(Arc::new(flywheel_agents::hosts::LocalHost), &supervised);
    }

    #[test]
    fn registry_and_strategy_selection() {
        let registry = worker_registry();
        assert_eq!(registry.names(), vec!["merge", "pr"]);
        assert_eq!(strategy_name_for(None), "merge");
        let pr = WorkPolicy {
            submit_strategy: "pr".into(),
            ..policy()
        };
        assert_eq!(strategy_name_for(Some(&pr)), "pr");
    }

    const RESOLVER_FAKE: &str = r#"#!/bin/sh
IFS= read -r FIRST_LINE || true
emit() { printf '%s\n' "$1"; }
emit '{"type":"system","subtype":"init","session_id":"sess-resolve","model":"claude-fake-1"}'
case "${RESOLVER_FAKE_MODE:-complete}" in
complete)
  emit '{"type":"assistant","message":{"content":[{"type":"text","text":"conflicts staged"}],"stop_reason":"end_turn","usage":{"input_tokens":7,"output_tokens":2}}}'
  emit '{"type":"result","subtype":"success","is_error":false,"result":"conflicts staged","num_turns":4,"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'
  ;;
sleep)
  sleep 60
  ;;
esac
"#;

    fn resolver_fake(dir: &Path, mode: &str) -> Vec<String> {
        let path = dir.join(format!("fake_{mode}.sh"));
        fs::write(&path, RESOLVER_FAKE).unwrap();
        vec![
            "/usr/bin/env".to_owned(),
            format!("RESOLVER_FAKE_MODE={mode}"),
            "/bin/sh".to_owned(),
            path.to_string_lossy().into_owned(),
        ]
    }

    #[test]
    fn agents_resolver_reports_real_usage() {
        let tmp = tempfile::tempdir().unwrap();
        let resolver = make_agents_resolve_conflict(
            "claude-code",
            None,
            Some(resolver_fake(tmp.path(), "complete")),
        );
        let report = resolver(&ConflictResolutionRequest {
            prompt: "resolve the conflict markers".into(),
            worktree: tmp.path().to_path_buf(),
            max_turns: 12,
            max_wall_seconds: 120.0,
            model: None,
        })
        .unwrap();
        assert_eq!(report.turns, 4);
        assert!(report.wall_seconds >= 0.0 && report.wall_seconds < 30.0);
    }

    #[test]
    fn agents_resolver_timeout_reports_at_bounds_promptly() {
        let tmp = tempfile::tempdir().unwrap();
        let resolver = make_agents_resolve_conflict(
            "claude-code",
            Some("cli"),
            Some(resolver_fake(tmp.path(), "sleep")),
        );
        let started = Instant::now();
        let report = resolver(&ConflictResolutionRequest {
            prompt: "resolve the conflict markers".into(),
            worktree: tmp.path().to_path_buf(),
            max_turns: 7,
            max_wall_seconds: 1.0,
            model: None,
        })
        .unwrap();
        assert_eq!(report.turns, 7);
        assert_eq!(report.wall_seconds, 1.0);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    const ACCOUNT_RESOLVER_FAKE: &str = r#"#!/bin/sh
IFS= read -r FIRST_LINE || true
printf '%s|%s|%s\n' "${CLAUDE_CODE_OAUTH_TOKEN-unset}" "${ANTHROPIC_API_KEY+set}" \
  "${ANTHROPIC_AUTH_TOKEN+set}" >> "$0.log"
printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-resolve","model":"claude-fake-1"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"conflicts staged","num_turns":2,"total_cost_usd":0.01,"usage":{"input_tokens":7,"output_tokens":2}}'
"#;

    #[test]
    fn worker_account_conflict_resolver_reads_the_token_at_every_session() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("fake_account.sh");
        fs::write(&script, ACCOUNT_RESOLVER_FAKE).unwrap();
        let token_file = tmp.path().join("work.token");
        fs::write(&token_file, "sk-first\n").unwrap();
        let credential = AgentCredential {
            env: "CLAUDE_CODE_OAUTH_TOKEN".into(),
            source: CredentialSource::TokenFile(token_file.clone()),
            cli_args: Vec::new(),
            removed_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
        };
        let resolver = make_agents_resolve_conflict_with_credential(
            "claude-code",
            None,
            Some(vec![
                "/bin/sh".to_owned(),
                script.to_string_lossy().into_owned(),
            ]),
            Some(credential),
        );
        let request = ConflictResolutionRequest {
            prompt: "resolve the conflict markers".into(),
            worktree: tmp.path().to_path_buf(),
            max_turns: 4,
            max_wall_seconds: 60.0,
            model: None,
        };
        resolver(&request).unwrap();
        fs::write(&token_file, "sk-second").unwrap();
        resolver(&request).unwrap();
        let log = fs::read_to_string(tmp.path().join("fake_account.sh.log")).unwrap();
        assert_eq!(log, "sk-first||\nsk-second||\n");

        fs::remove_file(&token_file).unwrap();
        let err = resolver(&request).unwrap_err();
        assert!(err.0.contains("missing"), "{}", err.0);
    }

    #[test]
    fn worker_account_credential_reaches_the_task_agent_options() {
        let credential = AgentCredential {
            env: "CLAUDE_CODE_OAUTH_TOKEN".into(),
            source: CredentialSource::TokenFile(PathBuf::from("/h/hub/claude-accounts/work.token")),
            cli_args: Vec::new(),
            removed_env: vec!["ANTHROPIC_API_KEY".into(), "ANTHROPIC_AUTH_TOKEN".into()],
        };
        let store = Arc::new(flywheel_core::store_memory::InMemoryStore::new());
        let request = RunTaskRequest {
            task: Task::new("goal", Vec::new()).with_id("t1"),
            lifecycle: Lifecycle::new("t1").with_run_id("run-7"),
            mode: RunMode::Fresh,
            store,
            sandbox: PathBuf::from("/sb"),
            agent: AgentPrimitives {
                credential: Some(credential.clone()),
                append_system_prompt: None,
                harness: None,
                ..AgentPrimitives::default()
            },
            invoke: None,
            config: HarnessConfig::default(),
            model: None,
            max_turns: 3,
            max_retries: 1,
            worker_id: "w-1".into(),
            source_ref: "ref:t1".into(),
            telemetry_root: None,
            sink: None,
            now: Arc::new(Utc::now),
            shutdown: None,
            log: None,
        };
        let options = run_task_options_for(&request, None, EventsMode::Json);
        assert_eq!(options.agent.credential, Some(credential));
        assert!(
            options.agent.agent_env.keys().all(|k| k == BATCH_ENV),
            "{:?}",
            options.agent.agent_env
        );
    }

    #[test]
    fn worker_account_flag_parses_and_is_in_the_help() {
        assert_eq!(
            args(&["--account", "work"]).run.account.as_deref(),
            Some("work")
        );
        assert_eq!(
            args(&["--account=work"]).run.account.as_deref(),
            Some("work")
        );
        assert_eq!(args(&[]).run.account, None);
        assert!(HELP.contains("--account ACCOUNT") && USAGE.contains("[--account ACCOUNT]"));
        assert_eq!(args(&["--ag", "codex"]).run.agent.as_deref(), Some("codex"));
    }

    #[test]
    fn agents_resolver_start_failure_is_a_resolution_error() {
        let tmp = tempfile::tempdir().unwrap();
        let resolver = make_agents_resolve_conflict("no-such-agent", None, None);
        let err = resolver(&ConflictResolutionRequest {
            prompt: "x".into(),
            worktree: tmp.path().to_path_buf(),
            max_turns: 1,
            max_wall_seconds: 1.0,
            model: None,
        })
        .unwrap_err();
        assert!(!err.0.is_empty());
    }

    #[test]
    fn session_blocking_runs_inside_and_outside_a_runtime() {
        assert_eq!(run_session_blocking(async { 7 }).unwrap(), 7);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let inner = runtime.block_on(async { run_session_blocking(async { "resolved" }).unwrap() });
        assert_eq!(inner, "resolved");
    }

    fn verify_result(messages: Vec<Value>) -> IterationResult {
        IterationResult {
            transcript: "ok".into(),
            messages,
            envelope: EnvelopeResult::Valid(ValidEnvelope {
                intent: Intent::Verify,
                reason: None,
                requires: Vec::new(),
            }),
            signals: InvocationSignals {
                stop_reason: Some("end_turn".into()),
                num_turns: Some(2),
                total_cost_usd: Some(0.05),
                result_is_error: Some(false),
                result_subtype: Some("success".into()),
                session_id: Some("sess".into()),
                ..InvocationSignals::default()
            },
            failure: None,
            usage: None,
        }
    }

    fn scripted_messages() -> Vec<Value> {
        let usage = json!({
            "input_tokens": 120,
            "output_tokens": 45,
            "cache_creation_input_tokens": 10,
            "cache_read_input_tokens": 30,
        });
        vec![
            json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "done"}], "model": "claude-test", "usage": usage}}),
            json!({"type": "result", "subtype": "success", "is_error": false, "num_turns": 2, "total_cost_usd": 0.05, "usage": usage}),
        ]
    }

    fn committing_invoke(worktree: PathBuf) -> InvokeFn {
        Arc::new(move |_request| {
            let worktree = worktree.clone();
            Box::pin(async move {
                commit(&worktree, "work.txt", "agent output", "agent work");
                verify_result(scripted_messages())
            })
        })
    }

    #[test]
    fn run_once_merges_a_completed_task_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let s = submitter(&repo);
        task_file(&repo, "01-phase", "t1", "true");
        let worktree = repo.join(".flywheel").join("worktrees").join("t1");
        let db_path = repo.join(".flywheel").join("flywheel.sqlite");
        let base_before = rev(&repo, "main");

        let mut request = RunOnceRequest::for_submitter(
            &s,
            repo.join(".flywheel").join("tasks"),
            &db_path,
            repo.join(".flywheel").join("worktrees"),
        );
        request.max_turns = 4;
        request.max_retries = 0;
        request.invoke = Some(committing_invoke(worktree.clone()));
        request.stream = Some(Arc::new(|_line: &str| {}));
        let report = run_once(request).unwrap();

        let statuses: Vec<Status> = report.runs.iter().map(|r| r.status).collect();
        assert_eq!(statuses, vec![Status::Done]);
        assert!(repo.join("work.txt").exists());
        assert_ne!(rev(&repo, "main"), base_before);
        assert!(!worktree.exists());
        assert!(!s.branch_exists("flywheel/01-phase/t1").unwrap());

        let store = SqliteStore::open(&db_path).unwrap();
        let rows = store
            .list_lifecycles(&LifecycleFilter::default().with_task_id("t1"))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, Status::Done);
        let run_file = db_path
            .parent()
            .unwrap()
            .join("logs")
            .join("runs")
            .join(format!("{}.jsonl", report.runs[0].run_id));
        assert!(run_file.is_file());
        assert!(!fs::read_to_string(&run_file).unwrap().trim().is_empty());
        assert!(!has_log_files(&repo.join(".flywheel")));
        assert!(!repo.join("logs").exists());
    }

    fn has_log_files(root: &Path) -> bool {
        let Ok(entries) = fs::read_dir(root) else {
            return false;
        };
        entries.flatten().any(|entry| {
            let path = entry.path();
            if path.is_dir() {
                has_log_files(&path)
            } else {
                path.extension().is_some_and(|e| e == "log")
            }
        })
    }

    #[test]
    fn real_loop_routes_telemetry_aggregates_and_steering() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let s = submitter(&repo);
        task_file(&repo, "01-phase", "t1", "true");
        let worktree = repo.join(".flywheel").join("worktrees").join("t1");
        let db_path = repo.join(".flywheel").join("flywheel.sqlite");

        let invoke_db = db_path.clone();
        let invoke_worktree = worktree.clone();
        let invoke: InvokeFn = Arc::new(move |request| {
            let worktree = invoke_worktree.clone();
            let db_path = invoke_db.clone();
            Box::pin(async move {
                commit(&worktree, "work.txt", "agent output", "agent work");
                let producer = SqliteStore::open(&db_path).unwrap();
                let run_id = producer
                    .list_lifecycles(&LifecycleFilter::default().with_task_id("t1"))
                    .unwrap()[0]
                    .run_id
                    .clone();
                let mut payload = serde_json::Map::new();
                payload.insert("text".into(), json!("focus on graders"));
                producer
                    .enqueue_command(&run_id, "say", payload.clone(), Utc::now())
                    .unwrap();
                let claimed = producer.claim_commands(&run_id, Utc::now()).unwrap();
                assert_eq!(claimed.len(), 1);
                let on_applied = request.observers.on_command_applied.clone().unwrap();
                on_applied(
                    &claimed[0],
                    &flywheel_core::events::CommandApplied {
                        command_kind: "say".into(),
                        command_payload: payload,
                        command_id: claimed[0].id,
                    },
                );
                let messages = scripted_messages();
                if let Some(on_message) = &request.observers.on_message {
                    for message in &messages {
                        on_message(message);
                    }
                }
                verify_result(messages)
            })
        });

        let mut request = RunOnceRequest::for_submitter(
            &s,
            repo.join(".flywheel").join("tasks"),
            &db_path,
            repo.join(".flywheel").join("worktrees"),
        );
        request.model = Some("claude-opus-4-8".into());
        request.max_turns = 4;
        request.max_retries = 0;
        request.invoke = Some(invoke);
        request.stream = Some(Arc::new(|_line: &str| {}));
        let report = run_once(request).unwrap();
        assert_eq!(report.runs.len(), 1);
        assert_eq!(report.runs[0].status, Status::Done);
        let run_id = report.runs[0].run_id.clone();

        let run_file = db_path
            .parent()
            .unwrap()
            .join("logs")
            .join("runs")
            .join(format!("{run_id}.jsonl"));
        let kinds: Vec<String> = fs::read_to_string(&run_file)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        for kind in [
            "assistant",
            "harness.iteration_completed",
            "domain.attempt_finalized",
            "domain.command_applied",
        ] {
            assert!(
                kinds.iter().any(|k| k == kind),
                "missing {kind} in {kinds:?}"
            );
        }

        let store = SqliteStore::open(&db_path).unwrap();
        let attempts = store.list_attempts(&run_id).unwrap();
        assert_eq!(attempts.len(), 1);
        let attempt = &attempts[0];
        assert_eq!(attempt.input_tokens, 120);
        assert_eq!(attempt.output_tokens, 45);
        assert_eq!(attempt.cache_read_input_tokens, 30);
        assert_eq!(attempt.iterations_completed, 1);
        assert_eq!(attempt.turns, 2);
        assert!((attempt.total_cost_usd - 0.05).abs() < 1e-9);
        assert!(attempt.last_activity_at.is_some());
        let steering: Vec<_> = store
            .list_domain_events(&run_id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.payload {
                DomainEventPayload::CommandApplied(applied) => Some(applied),
                _ => None,
            })
            .collect();
        assert_eq!(steering.len(), 1);
        assert_eq!(steering[0].command_kind, "say");
        assert_eq!(
            steering[0].command_payload["text"],
            json!("focus on graders")
        );
        assert!(
            store
                .claim_commands(&run_id, Utc::now())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            attempt.agent_context.get("model_id").map(String::as_str),
            Some("claude-opus-4-8")
        );
        assert_eq!(
            attempt
                .agent_context
                .get("base_commit_sha")
                .map(String::len),
            Some(40)
        );
    }

    #[test]
    fn run_once_postgres_policy_without_dsn_fails_fast() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let s = submitter(&repo);
        task_file(&repo, "01-phase", "t1", "true");
        let mut request = RunOnceRequest::for_submitter(
            &s,
            repo.join(".flywheel").join("tasks"),
            repo.join(".flywheel").join("flywheel.sqlite"),
            repo.join(".flywheel").join("worktrees"),
        );
        request.policy = Some(Arc::new(WorkPolicy {
            store_backend: "postgres".into(),
            ..policy()
        }));
        request.environ = Some(BTreeMap::new());
        request.invoke = Some(Arc::new(|_request| {
            Box::pin(async { panic!("invoke must not run: store construction fails") })
        }));
        let err = run_once(request).unwrap_err();
        assert!(matches!(err, RunOnceError::StoreConfig(_)));
        let message = err.to_string();
        assert!(
            message.contains("FLYWHEEL_PG_DSN") && message.contains("DATABASE_URL"),
            "{message}"
        );
        assert_eq!(err.kind(), "StoreConfigError");
    }

    fn shutdown_while_another_holds_the_merge_lock(with_phase: bool) {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let s = submitter(&repo);
        if with_phase {
            task_file(&repo, "01-phase", "t1", "true");
        }
        let mut request = RunOnceRequest::for_submitter(
            &s,
            repo.join(".flywheel").join("tasks"),
            repo.join(".flywheel").join("flywheel.sqlite"),
            repo.join(".flywheel").join("worktrees"),
        );
        request.environ = Some(BTreeMap::new());
        request.invoke = Some(Arc::new(|_request| {
            Box::pin(async { panic!("invoke must not run: the pass is stopped first") })
        }));
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = Arc::clone(&lines);
        request.layout.log = Arc::new(move |line: &str| sink.lock().unwrap().push(line.to_owned()));
        let shutdown = ShutdownSignal::new();
        request.shutdown = Some(shutdown.clone());
        let held = merge_lock(&s.lock_path).unwrap();
        let (returned, wait_for_return) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            shutdown.trigger();
            let _ = wait_for_return.recv_timeout(Duration::from_secs(20));
            drop(held);
        });
        let started = Instant::now();
        let outcome = run_once(request);
        let took = started.elapsed();
        let _ = returned.send(());
        assert!(
            matches!(outcome, Err(RunOnceError::Interrupted(_))),
            "with_phase {with_phase}: {outcome:?}"
        );
        assert!(
            took >= Duration::from_millis(700) && took < Duration::from_secs(10),
            "with_phase {with_phase}: waited {took:?}, not until the shutdown"
        );
        holder.join().unwrap();
        let expected = if with_phase {
            "shutdown while waiting for the merge lock: no pass started"
        } else {
            "shutdown while waiting for the merge lock: phase archiving waits for the next start"
        };
        let lines = lines.lock().unwrap();
        assert!(
            lines.iter().any(|l| l == expected),
            "with_phase {with_phase}: {lines:?}"
        );
    }

    #[test]
    fn a_shutdown_ends_a_wait_for_the_merge_lock_before_a_pass() {
        shutdown_while_another_holds_the_merge_lock(true);
    }

    #[test]
    fn a_shutdown_ends_a_wait_for_the_merge_lock_after_a_pass() {
        shutdown_while_another_holds_the_merge_lock(false);
    }

    #[test]
    fn run_once_records_phase_bases_and_archives_a_completed_phase() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        task_file(&repo, "01-phase", "t1", "true");
        let tasks_dir = repo.join(".flywheel").join("tasks");
        let db_path = repo.join(".flywheel").join("flywheel.sqlite");
        let ledger: Arc<dyn LandingLedger> = Arc::new(SqliteStore::open(&db_path).unwrap());
        let s = submitter(&repo).with_store(ledger);
        let head = rev(&repo, "main");
        let mut request = RunOnceRequest::for_submitter(
            &s,
            &tasks_dir,
            &db_path,
            repo.join(".flywheel").join("worktrees"),
        );
        request.max_turns = 4;
        request.max_retries = 0;
        request.invoke = Some(committing_invoke(
            repo.join(".flywheel").join("worktrees").join("t1"),
        ));
        request.stream = Some(Arc::new(|_line: &str| {}));
        run_once(request).unwrap();
        assert!(!tasks_dir.join("active").join("01-phase").exists());
        let archived = tasks_dir.join("archive").join("01-phase");
        assert!(archived.join("t1.json").is_file());
        assert_eq!(
            fs::read_to_string(archived.join(crate::phase::LOOP_BASE_FILENAME))
                .unwrap()
                .trim(),
            head
        );
        assert_ne!(rev(&repo, "main"), head);
    }

    fn no_sleep(_seconds: f64, _stop: &dyn Fn() -> bool) {}

    #[test]
    fn loop_once_stops_after_one_successful_cycle() {
        let mut cycles = 0;
        let mut run_cycle = || {
            cycles += 1;
            Ok(CycleOutcome::Completed)
        };
        let code = run_daemon_loop(
            &mut run_cycle,
            true,
            0.0,
            &|| false,
            &no_sleep,
            &LoopHooks::default(),
        );
        assert_eq!((code, cycles), (0, 1));
    }

    #[test]
    fn loop_counts_strikes_resets_on_success_and_gives_up() {
        let strikes: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let gave_up: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let on_cycle_failure = |_err: &CycleError, n: u32| strikes.lock().unwrap().push(n);
        let on_give_up = |n: u32| gave_up.lock().unwrap().push(n);
        let hooks = LoopHooks {
            on_cycle_failure: Some(&on_cycle_failure),
            on_give_up: Some(&on_give_up),
            max_cycles: Some(1),
            ..LoopHooks::default()
        };
        let mut failing = || -> Result<CycleOutcome, CycleError> {
            Err("a real, non-transient cycle failure".into())
        };
        assert_eq!(
            run_daemon_loop(&mut failing, true, 0.0, &|| false, &no_sleep, &hooks),
            0
        );
        assert_eq!(strikes.lock().unwrap().as_slice(), [1]);
        assert!(gave_up.lock().unwrap().is_empty());

        strikes.lock().unwrap().clear();
        let mut calls = 0;
        let mut flaky = || -> Result<CycleOutcome, CycleError> {
            calls += 1;
            if calls == 3 {
                Ok(CycleOutcome::Completed)
            } else {
                Err("boom".into())
            }
        };
        let hooks = LoopHooks {
            on_cycle_failure: Some(&on_cycle_failure),
            on_give_up: Some(&on_give_up),
            ..LoopHooks::default()
        };
        assert_eq!(
            run_daemon_loop(&mut flaky, false, 0.0, &|| false, &no_sleep, &hooks),
            1
        );
        assert_eq!(strikes.lock().unwrap().as_slice(), [1, 2, 1, 2, 3, 4, 5]);
        assert_eq!(gave_up.lock().unwrap().as_slice(), [5]);
    }

    #[test]
    fn loop_permanent_fault_stops_after_one_cycle_with_the_distinct_exit() {
        let permanent: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let strikes: Mutex<Vec<u32>> = Mutex::new(Vec::new());
        let on_permanent_stop = |err: &CycleError| permanent.lock().unwrap().push(err.to_string());
        let on_cycle_failure = |_err: &CycleError, n: u32| strikes.lock().unwrap().push(n);
        let hooks = LoopHooks {
            on_permanent_stop: Some(&on_permanent_stop),
            on_cycle_failure: Some(&on_cycle_failure),
            ..LoopHooks::default()
        };
        let mut schema_mismatch = || -> Result<CycleOutcome, CycleError> {
            let err = flywheel_core::store::StoreError::Schema(
                flywheel_core::store::StoreSchemaError::new(Some(1)),
            );
            Err(Box::new(RunOnceError::StoreConfig(StoreConfigError::Core(
                err,
            ))))
        };
        let code = run_daemon_loop(
            &mut schema_mismatch,
            false,
            0.0,
            &|| false,
            &no_sleep,
            &hooks,
        );
        assert_eq!(code, PERMANENT_STOP_EXIT_CODE);
        assert_eq!(permanent.lock().unwrap().len(), 1);
        assert!(strikes.lock().unwrap().is_empty());
        let claims: CycleError = Box::new(RunOnceError::Orchestrate(OrchestrateError::Claims(
            ClaimStoreError::Schema(flywheel_orchestrator::claims::OrchestratorSchemaError {
                observed: Some(1),
                expected: 2,
            }),
        )));
        assert_eq!(classify_cycle_error(&claims), Some(FaultClass::Permanent));
        let bare: CycleError = Box::new(flywheel_core::store::StoreError::Schema(
            flywheel_core::store::StoreSchemaError::new(None),
        ));
        assert_eq!(classify_cycle_error(&bare), Some(FaultClass::Permanent));
        let io: CycleError = Box::new(RunOnceError::Io(std::io::Error::other("x")));
        assert_eq!(classify_cycle_error(&io), None);
    }

    #[test]
    fn loop_interrupt_and_stop_flag_end_the_loop_cleanly() {
        let interrupted = Mutex::new(0);
        let on_interrupt = || *interrupted.lock().unwrap() += 1;
        let hooks = LoopHooks {
            on_interrupt: Some(&on_interrupt),
            ..LoopHooks::default()
        };
        let mut cycle = || Ok(CycleOutcome::Interrupted);
        assert_eq!(
            run_daemon_loop(&mut cycle, false, 0.0, &|| false, &no_sleep, &hooks),
            0
        );
        assert_eq!(*interrupted.lock().unwrap(), 1);
        let mut never = || -> Result<CycleOutcome, CycleError> { panic!("must not run") };
        assert_eq!(
            run_daemon_loop(
                &mut never,
                false,
                0.0,
                &|| true,
                &no_sleep,
                &LoopHooks::default()
            ),
            0
        );
        let stop = StopFlag::new();
        let sleep_stop = stop.clone();
        let sleep = move |_seconds: f64, _stop: &dyn Fn() -> bool| sleep_stop.set();
        let mut ran = 0;
        let mut counting = || {
            ran += 1;
            Ok(CycleOutcome::Completed)
        };
        assert_eq!(
            run_daemon_loop(
                &mut counting,
                false,
                1.0,
                &|| stop.is_set(),
                &sleep,
                &LoopHooks::default()
            ),
            0
        );
        assert_eq!(ran, 1);
        interruptible_sleep(0.0, &|| false);
        interruptible_sleep(f64::NAN, &|| false);
        interruptible_sleep(5.0, &|| true);
    }

    #[test]
    fn parse_defaults_match_argparse() {
        assert_eq!(args(&[]), WorkerArgs::default());
        let d = WorkerArgs::default();
        assert_eq!(
            (d.max_turns, d.max_retries, d.worktree_retention_days),
            (500, 1, 7)
        );
        assert_eq!(
            (d.run_log_retention, d.heartbeat, d.poll_interval),
            (500, 10, 5)
        );
        assert_eq!(
            (d.lease_seconds, d.reconcile_seconds, d.once),
            (300.0, 15.0, false)
        );
    }

    #[test]
    fn parse_every_flag_with_prefixes_and_equals() {
        let parsed = args(&[
            "--tasks-dir",
            "/t",
            "--db=/d.sqlite",
            "--sandbox-root",
            "@cache",
            "--model",
            "sonnet",
            "--max-turns",
            "9",
            "--max-retries",
            "2",
            "--worktree-retention-days",
            "3",
            "--run-log-retention",
            "42",
            "--heartbeat",
            "0",
            "--poll-interval",
            "1",
            "--worker-id",
            "w",
            "--concurrency",
            "3",
            "--lease-seconds",
            "120",
            "--reconcile-seconds",
            "0",
            "--once",
        ]);
        assert_eq!(parsed.tasks_dir.as_deref(), Some("/t"));
        assert_eq!(parsed.db.as_deref(), Some("/d.sqlite"));
        assert_eq!(parsed.sandbox_root.as_deref(), Some("@cache"));
        assert_eq!(parsed.model.as_deref(), Some("sonnet"));
        assert_eq!(
            (
                parsed.max_turns,
                parsed.max_retries,
                parsed.worktree_retention_days
            ),
            (9, 2, 3)
        );
        assert_eq!(
            (
                parsed.run_log_retention,
                parsed.heartbeat,
                parsed.poll_interval
            ),
            (42, 0, 1)
        );
        assert_eq!(parsed.worker_id.as_deref(), Some("w"));
        assert_eq!(parsed.concurrency.as_deref(), Some("3"));
        assert_eq!(
            (parsed.lease_seconds, parsed.reconcile_seconds, parsed.once),
            (120.0, 0.0, true)
        );
        let prefixed = args(&["--max-t", "4", "--heart", "7", "--once", "--max-t", "6"]);
        assert_eq!(
            (prefixed.max_turns, prefixed.heartbeat, prefixed.once),
            (6, 7, true)
        );
        assert_eq!(args(&["--lease-seconds", "-5"]).lease_seconds, -5.0);
    }

    #[test]
    fn parse_help_and_errors_render_argparse_text() {
        let help: Vec<String> = vec!["-h".into()];
        assert_eq!(parse_args(&help).unwrap(), Parsed::Help(HELP.to_owned()));
        let help: Vec<String> = vec!["--once".into(), "--help".into()];
        assert!(matches!(parse_args(&help).unwrap(), Parsed::Help(_)));
        assert_eq!(
            arg_error(&["--max-turns", "x"]),
            format!(
                "{USAGE}flywheel worker: error: argument --max-turns: invalid int value: 'x'\n"
            )
        );
        assert_eq!(
            arg_error(&["--max-turns", "1.5"]),
            format!(
                "{USAGE}flywheel worker: error: argument --max-turns: invalid int value: '1.5'\n"
            )
        );
        assert_eq!(
            arg_error(&["--lease-seconds", "x"]),
            format!(
                "{USAGE}flywheel worker: error: argument --lease-seconds: invalid float value: 'x'\n"
            )
        );
        assert_eq!(
            arg_error(&["--bogus"]),
            format!("{USAGE}flywheel worker: error: unrecognized arguments: --bogus\n")
        );
        assert_eq!(
            arg_error(&["--once", "1"]),
            format!("{USAGE}flywheel worker: error: unrecognized arguments: 1\n")
        );
        assert_eq!(
            arg_error(&["extra", "--bogus"]),
            format!("{USAGE}flywheel worker: error: unrecognized arguments: extra --bogus\n")
        );
        assert_eq!(
            arg_error(&["--db"]),
            format!("{USAGE}flywheel worker: error: argument --db: expected one argument\n")
        );
        assert_eq!(
            arg_error(&["--once=1"]),
            format!(
                "{USAGE}flywheel worker: error: argument --once: ignored explicit argument '1'\n"
            )
        );
        assert_eq!(
            arg_error(&["--m", "x"]),
            format!(
                "{USAGE}flywheel worker: error: ambiguous option: --m could match --model, --max-turns, --max-retries\n"
            )
        );
        assert!(HELP.starts_with(USAGE));
    }

    #[test]
    fn supervisor_fd_is_internal_exact_only_and_hidden() {
        assert_eq!(args(&[]).supervisor_fd, None);
        assert_eq!(args(&["--supervisor-fd", "7"]).supervisor_fd, Some(7));
        assert_eq!(args(&["--supervisor-fd=9"]).supervisor_fd, Some(9));
        assert_eq!(
            arg_error(&["--su", "7"]),
            format!("{USAGE}flywheel worker: error: unrecognized arguments: --su 7\n")
        );
        assert_eq!(
            args(&["--sandbox-r", "/x"]).sandbox_root.as_deref(),
            Some("/x")
        );
        assert!(!HELP.contains(SUPERVISOR_FD_FLAG));
        let argv: Vec<String> = vec![SUPERVISOR_FD_FLAG.into(), "1".into()];
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(main_with(&argv, &mut out, &mut err), 2);
        let err = String::from_utf8(err).unwrap();
        assert!(err.contains("--supervisor-fd 1"), "{err}");
    }

    #[test]
    fn task_flags_repeat_dedupe_and_the_scope_start_stays_internal() {
        let parsed = args(&["--task", "a", "--task=b", "--task", "a", "--with-prereqs"]);
        assert_eq!(parsed.tasks, ["a", "b"]);
        assert!(parsed.with_prereqs);
        assert_eq!(args(&[]).tasks, Vec::<String>::new());
        assert_eq!(
            arg_error(&["--task", ""]),
            format!("{USAGE}flywheel worker: error: argument --task: expected a task id\n")
        );
        assert_eq!(
            arg_error(&["--with-prereqs"]),
            format!("{USAGE}flywheel worker: error: argument --with-prereqs: requires --task\n")
        );
        assert_eq!(
            arg_error(&["--tas", "x"]),
            format!(
                "{USAGE}flywheel worker: error: ambiguous option: --tas could match --tasks-dir, --task\n"
            )
        );
        assert!(args(&["--with", "--task", "x"]).with_prereqs);
        assert_eq!(
            args(&["--scope-since=2026-01-01T00:00:00.000Z", "--task", "x"])
                .scope_since
                .as_deref(),
            Some("2026-01-01T00:00:00.000Z")
        );
        assert_eq!(
            arg_error(&["--scope", "x"]),
            format!("{USAGE}flywheel worker: error: unrecognized arguments: --scope x\n")
        );
        assert!(!HELP.contains(crate::scoped::SCOPE_SINCE_FLAG));
        assert!(HELP.contains("--task TASK") && HELP.contains("--with-prereqs"));
    }

    fn run_main(argv: &[&str]) -> (i32, String, String) {
        let argv: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = main_with(&argv, &mut out, &mut err);
        (
            code,
            String::from_utf8_lossy(&out).into_owned(),
            String::from_utf8_lossy(&err).into_owned(),
        )
    }

    #[test]
    fn main_help_and_usage_errors() {
        let (code, out, _err) = run_main(&["--help"]);
        assert_eq!((code, out.as_str()), (0, HELP));
        let (code, _out, err) = run_main(&["--bogus"]);
        assert_eq!(code, 2);
        assert!(err.ends_with("flywheel worker: error: unrecognized arguments: --bogus\n"));
        let (code, _out, err) = run_main(&["--policy", "flywheel.toml"]);
        assert_eq!(code, 2);
        assert!(
            err.contains("unrecognized arguments: --policy flywheel.toml"),
            "{err}"
        );
    }

    #[test]
    fn worker_run_flags_parse() {
        let Parsed::Args(args) = parse_args(&[
            "--source=github".to_owned(),
            "--repo".to_owned(),
            "o/r".to_owned(),
            "--label".to_owned(),
            "ready".to_owned(),
            "--require-triage-receipt".to_owned(),
            "--sandbox".to_owned(),
            "container".to_owned(),
            "--image=img".to_owned(),
            "--agent".to_owned(),
            "codex".to_owned(),
            "--effort=low".to_owned(),
        ])
        .unwrap() else {
            panic!("help");
        };
        assert_eq!(
            args.run,
            RunFlags {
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
            }
        );
    }

    #[test]
    fn describe_cycle_error_names_the_kind() {
        let err: CycleError = Box::new(RunOnceError::Io(std::io::Error::other("disk gone")));
        assert_eq!(describe_cycle_error(&err), "OSError: disk gone");
        let plain: CycleError = "bare".into();
        assert_eq!(describe_cycle_error(&plain), "bare");
    }
}
