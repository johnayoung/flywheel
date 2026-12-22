use crate::autopilot::{
    AutopilotPassResult, DEFAULT_LANDING, DEFAULT_TARGET_DEPTH, QueueDepthFn, RefillError,
    RefillPassOptions, ScoreWeights, actionable_queue_depth, run_refill_pass,
};
use crate::autopilot_activity::{
    AutopilotActivity, CycleSummary, DroppedSummary, EmittedSummary, MAX_DROPPED_SUMMARIES,
    PHASE_IDLE, PHASE_PAUSED, PHASE_RUNNING, PHASE_STARTING, PHASE_STOPPED, epoch_now, is_paused,
    set_paused, write_activity,
};
use crate::autopilot_context::{
    DISCOVERY_CACHE_FILENAME, DiscoveryCacheStatus, default_discovery_cache_path,
};
use crate::autopilot_ledger::{PassMode, record_failed_pass, record_pass};
use crate::claims::{ClaimStore, ClaimStoreError, OrchestratorSchemaError};
use crate::orchestrate::{
    DEFAULT_NO_PROGRESS_BOUND, NoProgressObservation, NoProgressOutcome, NoProgressResult,
    OrchestrateError, redrive_no_progress,
};
use crate::policy::{
    DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY, DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS,
    DEFAULT_AUTOPILOT_INTERVAL_SECONDS, WorkPolicy,
};
use crate::sources::{LogSink, WorkSourceError};
use crate::store_factory::{StoreConfigError, build_claim_store, build_store};
use crate::store_registry::{Environ, StoreRegistries, environ_from_process};
use crate::triage_run::{interruptible_sleep, py_float_repr, resolve_repo_root};
use crate::workflow::{
    DEFAULT_DB_PATH, DEFAULT_TASKS_DIR, default_store_registries, load_effective_policy,
    python_path_str, store_config_for,
};
use chrono::Utc;
use flywheel_core::agents_invoke::AgentCredential;
use flywheel_core::audit::StopFlag;
use flywheel_core::deadline_config::DeadlineConfig;
use flywheel_core::faults::{FaultClass, classify_error};
use flywheel_core::invoker_client::Clock;
use flywheel_core::store::{HarnessStore, StoreError, StoreSchemaError};
use std::cell::{Cell, RefCell};
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const LOG_PREFIX: &str = "[autopilot]";

pub const USAGE: &str = "usage: flywheel autopilot [-h] [--tasks-dir TASKS_DIR] [--model MODEL]
                          [--target-depth TARGET_DEPTH] [--interval INTERVAL]
                          [--once] [--dry-run] [--activity-file ACTIVITY_FILE]
                          [--pause] [--resume] [--agent AGENT]
                          [--account ACCOUNT] [--effort EFFORT]";

const HELP: &str = "usage: flywheel autopilot [-h] [--tasks-dir TASKS_DIR] [--model MODEL]
                          [--target-depth TARGET_DEPTH] [--interval INTERVAL]
                          [--once] [--dry-run] [--activity-file ACTIVITY_FILE]
                          [--pause] [--resume] [--agent AGENT]
                          [--account ACCOUNT] [--effort EFFORT]

Keep the work queue full with verifiable, tier-prioritized tasks. Runs as a
neverending daemon by default; --once runs a single refill pass and exits.

options:
  -h, --help            show this help message and exit
  --tasks-dir TASKS_DIR
  --model MODEL
  --target-depth TARGET_DEPTH
                        Fill the queue up to this depth (default: 5).
  --interval INTERVAL   Seconds between daemon cycles (default: 300).
  --once                Run a single refill pass and exit (no daemon loop).
  --dry-run             With --once: measure the queue against the target and
                        report the refill decision without running discovery
                        or authoring anything (no agent, nothing emitted).
  --activity-file ACTIVITY_FILE
                        Path to write the live activity snapshot the console
                        reads (defaults to the project's
                        logs/autopilot/activity.json under $FLYWHEEL_HOME).
  --pause               Hold the running daemon between cycles (writes
                        <activity file>.paused) and exit.
  --resume              Let a paused daemon run cycles again and exit.
  --agent AGENT         The agent adapter discovery and authoring run on
                        (claude-code default, codex, or gemini).
  --account ACCOUNT     Run under this account of the --agent (fw hub
                        account ls).
  --effort EFFORT       The reasoning effort discovery and authoring run at, as
                        the agent names it (default: the agent's own).";

const LONG_OPTIONS: [&str; 13] = [
    "--help",
    "--tasks-dir",
    "--model",
    "--target-depth",
    "--interval",
    "--once",
    "--dry-run",
    "--activity-file",
    "--pause",
    "--resume",
    "--agent",
    "--account",
    "--effort",
];

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AutopilotArgs {
    pub tasks_dir: Option<String>,
    pub model: Option<String>,
    pub target_depth: Option<i64>,
    pub interval: Option<f64>,
    pub once: bool,
    pub activity_file: Option<String>,
    pub pause: bool,
    pub resume: bool,
    pub dry_run: bool,
    pub agent: Option<String>,
    pub account: Option<String>,
    pub effort: Option<String>,
    pub help: bool,
}

pub fn match_long_option<'a>(
    token: &str,
    flag: &str,
    options: &[&'a str],
) -> Result<Option<&'a str>, String> {
    if let Some(exact) = options.iter().find(|o| **o == flag) {
        return Ok(Some(exact));
    }
    let matches: Vec<&str> = options
        .iter()
        .copied()
        .filter(|o| o.starts_with(flag))
        .collect();
    match matches.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        many => Err(format!(
            "ambiguous option: {token} could match {}",
            many.join(", ")
        )),
    }
}

pub fn looks_like_negative_number(token: &str) -> bool {
    let Some(rest) = token.strip_prefix('-') else {
        return false;
    };
    if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    match rest.split_once('.') {
        Some((whole, frac)) => {
            whole.bytes().all(|b| b.is_ascii_digit())
                && !frac.is_empty()
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
        None => false,
    }
}

pub fn parse_int_arg(name: &str, raw: &str) -> Result<i64, String> {
    let text = raw.trim();
    let text = text.strip_prefix('+').unwrap_or(text);
    let invalid = || format!("argument {name}: invalid int value: '{raw}'");
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return Err(invalid());
    }
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    cleaned.parse::<i64>().map_err(|_| invalid())
}

pub fn parse_float_arg(name: &str, raw: &str) -> Result<f64, String> {
    let text = raw.trim();
    let invalid = || format!("argument {name}: invalid float value: '{raw}'");
    if text.is_empty() || text.starts_with('_') || text.ends_with('_') || text.contains("__") {
        return Err(invalid());
    }
    let cleaned: String = text.chars().filter(|c| *c != '_').collect();
    match cleaned.to_ascii_lowercase().as_str() {
        "inf" | "+inf" | "infinity" | "+infinity" => Ok(f64::INFINITY),
        "-inf" | "-infinity" => Ok(f64::NEG_INFINITY),
        "nan" | "+nan" | "-nan" => Ok(f64::NAN),
        _ => cleaned.parse::<f64>().map_err(|_| invalid()),
    }
}

pub(crate) fn split_flag(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
        _ => (arg, None),
    }
}

pub(crate) fn take_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut std::slice::Iter<'_, String>,
) -> Result<String, String> {
    if let Some(inline) = inline {
        return Ok(inline.to_owned());
    }
    match iter.clone().next() {
        Some(next) if !next.starts_with('-') || looks_like_negative_number(next) => {
            iter.next();
            Ok(next.clone())
        }
        _ => Err(format!("argument {flag}: expected one argument")),
    }
}

pub(crate) fn reject_inline(flag: &str, inline: Option<&str>) -> Result<(), String> {
    match inline {
        Some(value) => Err(format!(
            "argument {flag}: ignored explicit argument '{value}'"
        )),
        None => Ok(()),
    }
}

pub fn parse_args(argv: &[String]) -> Result<AutopilotArgs, String> {
    let mut args = AutopilotArgs::default();
    let mut unrecognized: Vec<String> = Vec::new();
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        if arg == "-h" {
            args.help = true;
            continue;
        }
        if !arg.starts_with("--") || looks_like_negative_number(arg) {
            unrecognized.push(arg.clone());
            continue;
        }
        let (flag, inline) = split_flag(arg);
        let Some(option) = match_long_option(arg, flag, &LONG_OPTIONS)? else {
            unrecognized.push(arg.clone());
            continue;
        };
        match option {
            "--help" => {
                reject_inline(option, inline)?;
                args.help = true;
            }
            "--once" => {
                reject_inline(option, inline)?;
                args.once = true;
            }
            "--pause" => {
                reject_inline(option, inline)?;
                args.pause = true;
            }
            "--resume" => {
                reject_inline(option, inline)?;
                args.resume = true;
            }
            "--tasks-dir" => args.tasks_dir = Some(take_value(option, inline, &mut iter)?),
            "--model" => args.model = Some(take_value(option, inline, &mut iter)?),
            "--agent" => args.agent = Some(take_value(option, inline, &mut iter)?),
            "--account" => args.account = Some(take_value(option, inline, &mut iter)?),
            "--effort" => {
                let raw = take_value(option, inline, &mut iter)?;
                args.effort = Some(crate::policy::parse_effort(&raw)?);
            }
            "--dry-run" => {
                reject_inline(option, inline)?;
                args.dry_run = true;
            }
            "--activity-file" => {
                args.activity_file = Some(take_value(option, inline, &mut iter)?);
            }
            "--target-depth" => {
                let raw = take_value(option, inline, &mut iter)?;
                args.target_depth = Some(parse_int_arg(option, &raw)?);
            }
            "--interval" => {
                let raw = take_value(option, inline, &mut iter)?;
                args.interval = Some(parse_float_arg(option, &raw)?);
            }
            other => unrecognized.push(other.to_owned()),
        }
    }
    if !unrecognized.is_empty() {
        return Err(format!(
            "unrecognized arguments: {}",
            unrecognized.join(" ")
        ));
    }
    let modes = [
        ("--once", args.once),
        ("--pause", args.pause),
        ("--resume", args.resume),
    ];
    let chosen: Vec<&str> = modes.iter().filter(|m| m.1).map(|m| m.0).collect();
    if chosen.len() > 1 {
        return Err(format!(
            "argument {}: not allowed with argument {}",
            chosen[1], chosen[0]
        ));
    }
    if args.dry_run && !args.once {
        return Err("argument --dry-run: requires --once".to_owned());
    }
    Ok(args)
}

pub fn make_logger(prefix: &str, emit: LogSink) -> LogSink {
    let prefix = prefix.to_owned();
    Arc::new(move |message: &str| emit(&format!("{prefix} {message}")))
}

fn innermost<'a>(err: &'a (dyn Error + 'static)) -> &'a (dyn Error + 'static) {
    let mut current = err;
    while let Some(next) = current.source() {
        current = next;
    }
    current
}

fn schema_marker(err: &(dyn Error + 'static)) -> Option<&'static str> {
    if err.downcast_ref::<OrchestratorSchemaError>().is_some() {
        return Some("OrchestratorSchemaError");
    }
    if err.downcast_ref::<StoreSchemaError>().is_some() {
        return Some("StoreSchemaError");
    }
    if let Some(claims) = err.downcast_ref::<ClaimStoreError>()
        && matches!(claims, ClaimStoreError::Schema(_))
    {
        return Some("OrchestratorSchemaError");
    }
    if let Some(store) = err.downcast_ref::<StoreError>()
        && matches!(store, StoreError::Schema(_))
    {
        return Some("StoreSchemaError");
    }
    match err.downcast_ref::<StoreConfigError>() {
        Some(StoreConfigError::Core(StoreError::Schema(_))) => Some("StoreSchemaError"),
        Some(StoreConfigError::Claims(ClaimStoreError::Schema(_))) => {
            Some("OrchestratorSchemaError")
        }
        _ => None,
    }
}

fn schema_marker_in_chain(err: &(dyn Error + 'static)) -> Option<&'static str> {
    let mut current: Option<&(dyn Error + 'static)> = Some(err);
    while let Some(level) = current {
        if let Some(marker) = schema_marker(level) {
            return Some(marker);
        }
        current = level.source();
    }
    None
}

pub fn error_type_name(err: &(dyn Error + 'static)) -> &'static str {
    if let Some(marker) = schema_marker_in_chain(err) {
        return marker;
    }
    let inner = innermost(err);
    if inner.downcast_ref::<StoreError>().is_some() {
        "StoreError"
    } else if inner.downcast_ref::<ClaimStoreError>().is_some() {
        "ClaimStoreError"
    } else if inner.downcast_ref::<StoreConfigError>().is_some() {
        "StoreConfigError"
    } else if inner.downcast_ref::<WorkSourceError>().is_some() {
        "WorkSourceError"
    } else if inner.downcast_ref::<RefillError>().is_some() {
        "RefillError"
    } else if inner.downcast_ref::<std::io::Error>().is_some() {
        "OSError"
    } else if inner.downcast_ref::<rusqlite::Error>().is_some() {
        "OperationalError"
    } else {
        "Exception"
    }
}

fn repeats_noop(last: &mut Option<String>, result: &AutopilotPassResult) -> bool {
    let noop = result.emitted.is_empty()
        && result.dropped.is_empty()
        && result.notes.is_empty()
        && result.discovery_cache == DiscoveryCacheStatus::NotConsulted;
    if !noop {
        *last = None;
        return false;
    }
    if last.as_deref() == Some(result.reason.as_str()) {
        return true;
    }
    *last = Some(result.reason.clone());
    false
}

fn log_result(log: &LogSink, result: &AutopilotPassResult) {
    for skip in &result.prefiltered {
        log(&format!("tier {} skipped: {}", skip.tier, skip.reason));
    }
    if result.discovery_cache != DiscoveryCacheStatus::NotConsulted {
        log(&format!("discovery cache: {}", result.discovery_cache));
    }
    if !result.already_authored.is_empty() {
        log(&format!(
            "skipped {} finding(s) already authored at this repo state: {}",
            result.already_authored.len(),
            result.already_authored.join(", ")
        ));
    }
    for note in &result.notes {
        log(note);
    }
    log(&result.reason);
    for path in &result.emitted_paths {
        log(&format!("emitted {}", python_path_str(path)));
    }
    for drop in &result.dropped {
        log(&format!("dropped {}: {}", drop.finding.id, drop.reason));
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedRuntime {
    pub tasks_dir: PathBuf,
    pub target_depth: i64,
    pub landing: String,
    pub weights: ScoreWeights,
}

pub fn resolve_runtime(args: &AutopilotArgs, policy: Option<&WorkPolicy>) -> ResolvedRuntime {
    let tasks_dir = match args.tasks_dir.as_deref().filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => policy
            .and_then(|p| p.tasks_dir.clone())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_TASKS_DIR)),
    };
    let target_depth = args.target_depth.unwrap_or_else(|| {
        policy
            .map(|p| p.autopilot_target_depth)
            .unwrap_or(DEFAULT_TARGET_DEPTH)
    });
    let landing = policy
        .map(|p| p.autopilot_landing.clone())
        .unwrap_or_else(|| DEFAULT_LANDING.to_owned());
    let weights = policy
        .and_then(|p| p.autopilot_weights.clone())
        .unwrap_or_default();
    ResolvedRuntime {
        tasks_dir,
        target_depth,
        landing,
        weights,
    }
}

pub fn resolve_daemon_db_path(policy: Option<&WorkPolicy>, repo_root: &Path) -> PathBuf {
    let raw = policy
        .and_then(|p| p.db_path.clone())
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DB_PATH));
    if raw.is_absolute() {
        raw
    } else {
        repo_root.join(raw)
    }
}

pub fn autopilot_log_dir(policy: Option<&WorkPolicy>, repo_root: &Path) -> PathBuf {
    match policy.and_then(|p| p.project.as_ref()) {
        Some(project) => project.paths().autopilot_logs(),
        None => default_discovery_cache_path(repo_root)
            .parent()
            .map_or_else(|| repo_root.to_path_buf(), Path::to_path_buf),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SinglePassSpec {
    pub repo_root: PathBuf,
    pub tasks_dir: PathBuf,
    pub target_depth: i64,
    pub landing: String,
    pub weights: ScoreWeights,
    pub model: Option<String>,
    pub deadlines: Option<DeadlineConfig>,
    pub agent_id: Option<String>,
    pub effort: Option<String>,
    pub agent_transport: Option<String>,
    pub credential: Option<AgentCredential>,
    pub authoring_concurrency: usize,
    pub discovery_cache: Option<PathBuf>,
    pub discovery_cache_ttl_seconds: f64,
}

impl SinglePassSpec {
    pub fn new(repo_root: impl Into<PathBuf>, tasks_dir: impl Into<PathBuf>) -> Self {
        Self {
            repo_root: repo_root.into(),
            tasks_dir: tasks_dir.into(),
            target_depth: DEFAULT_TARGET_DEPTH,
            landing: DEFAULT_LANDING.to_owned(),
            weights: ScoreWeights::default(),
            model: None,
            deadlines: None,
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

pub async fn run_single_pass(
    spec: &SinglePassSpec,
    queue_depth: Option<&QueueDepthFn<'_>>,
) -> Result<AutopilotPassResult, RefillError> {
    let mut options = RefillPassOptions::new(&spec.tasks_dir, &spec.repo_root);
    options.target_depth = spec.target_depth;
    options.weights = spec.weights.clone();
    options.landing = spec.landing.clone();
    options.model = spec.model.clone();
    options.queue_depth = queue_depth;
    options.deadlines = spec.deadlines.clone();
    options.agent_id = spec.agent_id.clone();
    options.effort = spec.effort.clone();
    options.agent_transport = spec.agent_transport.clone();
    options.credential = spec.credential.clone();
    options.authoring_concurrency = spec.authoring_concurrency.max(1);
    options.discovery_cache = spec.discovery_cache.clone();
    options.discovery_cache_ttl_seconds = spec.discovery_cache_ttl_seconds;
    run_refill_pass(options).await
}

pub fn open_queue_depth_store(
    policy: Option<&WorkPolicy>,
    db_path: &Path,
    registries: &StoreRegistries,
    environ: &Environ,
    log: &LogSink,
) -> Option<Arc<dyn HarnessStore>> {
    match build_store(registries, &store_config_for(policy, db_path), environ) {
        Ok(store) => Some(store),
        Err(err) => {
            log(&format!(
                "queue-depth store unavailable ({}: {err}); falling back to raw active-file count",
                error_type_name(&err)
            ));
            None
        }
    }
}

pub fn open_backoff_claims(
    policy: Option<&WorkPolicy>,
    db_path: &Path,
    registries: &StoreRegistries,
    environ: &Environ,
    log: &LogSink,
) -> Option<Arc<dyn ClaimStore>> {
    match build_claim_store(registries, &store_config_for(policy, db_path), environ) {
        Ok(claims) => Some(claims),
        Err(err) => {
            log(&format!(
                "no-progress back-off store unavailable ({}: {err}); back-off disabled",
                error_type_name(&err)
            ));
            None
        }
    }
}

pub fn cycle_made_progress(result: &AutopilotPassResult) -> bool {
    if result.emitted_count() > 0 {
        return true;
    }
    i64::try_from(result.queue_depth_before).unwrap_or(i64::MAX) >= result.target_depth
}

pub fn apply_no_progress_backoff(
    result: &AutopilotPassResult,
    claims: &dyn ClaimStore,
    unit_id: &str,
    bound: u32,
    now: &Clock,
    log: Option<&LogSink>,
) -> Result<NoProgressOutcome, OrchestrateError> {
    let observation = NoProgressObservation {
        unit_id: unit_id.to_owned(),
        progressed: cycle_made_progress(result),
        detail: result.reason.clone(),
        task_id: String::new(),
    };
    redrive_no_progress(claims, &[observation], bound, now, log)?
        .into_iter()
        .next()
        .ok_or_else(|| {
            OrchestrateError::Config("no-progress re-driver returned no outcome".to_owned())
        })
}

pub const MAX_CONSECUTIVE_CYCLE_FAILURES: u32 = 5;
pub const CYCLE_FAILURE_BACKOFF_SECONDS: f64 = 10.0;

pub type CycleError = Box<dyn Error + Send + Sync + 'static>;

pub fn classify_cycle_fault(err: &(dyn Error + 'static)) -> Option<FaultClass> {
    if schema_marker_in_chain(err).is_some() {
        return Some(FaultClass::Permanent);
    }
    classify_error(err)
}

pub type CycleFailureHook<'a> = &'a dyn Fn(&CycleError, u32);

#[derive(Default, Clone, Copy)]
pub struct DaemonHooks<'a> {
    pub before_cycle: Option<&'a dyn Fn()>,
    pub on_cycle: Option<&'a dyn Fn(&AutopilotPassResult)>,
    pub on_cycle_failure: Option<CycleFailureHook<'a>>,
    pub on_give_up: Option<&'a dyn Fn(u32)>,
    pub on_permanent_stop: Option<&'a dyn Fn(&CycleError)>,
    pub max_cycles: Option<u32>,
    pub paused: Option<&'a dyn Fn() -> bool>,
    pub on_paused: Option<&'a dyn Fn()>,
}

pub const PAUSE_POLL_SECONDS: f64 = 2.0;

impl fmt::Debug for DaemonHooks<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonHooks")
            .field("before_cycle", &self.before_cycle.is_some())
            .field("on_cycle", &self.on_cycle.is_some())
            .field("on_cycle_failure", &self.on_cycle_failure.is_some())
            .field("on_give_up", &self.on_give_up.is_some())
            .field("on_permanent_stop", &self.on_permanent_stop.is_some())
            .field("max_cycles", &self.max_cycles)
            .field("paused", &self.paused.is_some())
            .field("on_paused", &self.on_paused.is_some())
            .finish()
    }
}

pub fn run_daemon_loop(
    run_cycle: &mut dyn FnMut() -> Result<AutopilotPassResult, CycleError>,
    interval_seconds: f64,
    should_stop: &dyn Fn() -> bool,
    sleep: &dyn Fn(f64, &dyn Fn() -> bool),
    hooks: DaemonHooks<'_>,
) -> u32 {
    let mut cycles = 0u32;
    let mut consecutive_failures = 0u32;
    while !should_stop() {
        if hooks.paused.is_some_and(|paused| paused()) {
            if let Some(on_paused) = hooks.on_paused {
                on_paused();
            }
            sleep(PAUSE_POLL_SECONDS.min(interval_seconds), should_stop);
            continue;
        }
        if let Some(before_cycle) = hooks.before_cycle {
            before_cycle();
        }
        match run_cycle() {
            Err(err) => {
                if classify_cycle_fault(err.as_ref()) == Some(FaultClass::Permanent) {
                    cycles += 1;
                    if let Some(on_permanent_stop) = hooks.on_permanent_stop {
                        on_permanent_stop(&err);
                    }
                    break;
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
                    break;
                }
                if hooks.max_cycles.is_some_and(|max| cycles >= max) {
                    break;
                }
                if should_stop() {
                    break;
                }
                sleep(CYCLE_FAILURE_BACKOFF_SECONDS, should_stop);
            }
            Ok(result) => {
                consecutive_failures = 0;
                cycles += 1;
                if let Some(on_cycle) = hooks.on_cycle {
                    on_cycle(&result);
                }
                if hooks.max_cycles.is_some_and(|max| cycles >= max) {
                    break;
                }
                if should_stop() {
                    break;
                }
                sleep(interval_seconds, should_stop);
            }
        }
    }
    cycles
}

struct LedgerWriter {
    store: Option<Arc<dyn HarnessStore>>,
    log: LogSink,
    now: Clock,
}

impl LedgerWriter {
    fn pass(&self, cycle: i64, mode: PassMode, result: &AutopilotPassResult) {
        if let Some(store) = &self.store
            && let Err(err) = record_pass(store.as_ref(), cycle, mode, result, (self.now)())
        {
            (self.log)(&format!("decision ledger write failed ({err}); continuing"));
        }
    }

    fn failed(&self, cycle: i64, mode: PassMode, err: &CycleError) {
        if let Some(store) = &self.store
            && let Err(write) = record_failed_pass(
                store.as_ref(),
                cycle,
                mode,
                &err.to_string(),
                error_type_name(err.as_ref()),
                (self.now)(),
            )
        {
            (self.log)(&format!(
                "decision ledger write failed ({write}); continuing"
            ));
        }
    }
}

pub const LIVENESS_GRACE_SECONDS: f64 = 60.0;

pub type EpochClock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Default)]
struct LastCycle {
    emitted: i64,
    dropped: i64,
    reason: String,
    relevant_tiers: Vec<u8>,
    emitted_tasks: Vec<EmittedSummary>,
    prefiltered_tiers: Vec<u8>,
    discovery_cache: String,
    dropped_findings: Vec<DroppedSummary>,
}

impl LastCycle {
    fn from_result(result: &AutopilotPassResult) -> Self {
        Self {
            emitted: i64::try_from(result.emitted_count()).unwrap_or(i64::MAX),
            dropped: i64::try_from(result.dropped.len()).unwrap_or(i64::MAX),
            reason: result.reason.clone(),
            relevant_tiers: result.relevant_tiers.iter().map(|t| u8::from(*t)).collect(),
            emitted_tasks: result
                .emitted
                .iter()
                .map(|e| EmittedSummary {
                    task_id: e.task.id.clone(),
                    tier: u8::from(e.finding.tier),
                })
                .collect(),
            prefiltered_tiers: result
                .prefiltered
                .iter()
                .map(|s| u8::from(s.tier))
                .collect(),
            discovery_cache: result.discovery_cache.to_string(),
            dropped_findings: result
                .dropped
                .iter()
                .take(MAX_DROPPED_SUMMARIES)
                .map(|d| {
                    DroppedSummary::new(
                        &d.finding.id,
                        u8::from(d.finding.tier),
                        &d.finding.title,
                        &d.reason,
                    )
                })
                .collect(),
        }
    }
}

impl LastCycle {
    fn summary(&self, cycle: i64, at: f64) -> CycleSummary {
        CycleSummary {
            cycle,
            at,
            emitted: self.emitted,
            dropped: self.dropped,
            reason: self.reason.clone(),
            relevant_tiers: self.relevant_tiers.clone(),
            emitted_tasks: self.emitted_tasks.clone(),
            prefiltered_tiers: self.prefiltered_tiers.clone(),
            discovery_cache: self.discovery_cache.clone(),
            dropped_findings: self.dropped_findings.clone(),
        }
    }
}

#[derive(Default)]
struct RecorderState {
    cycle_index: i64,
    last: Option<LastCycle>,
    last_cycle: i64,
    last_decision: Option<CycleSummary>,
    written: Option<(String, f64)>,
}

pub struct ActivityRecorder {
    path: PathBuf,
    interval: f64,
    pid: i64,
    clock: EpochClock,
    state: Mutex<RecorderState>,
}

impl fmt::Debug for ActivityRecorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActivityRecorder")
            .field("path", &self.path)
            .field("interval", &self.interval)
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

impl ActivityRecorder {
    pub fn new(path: impl Into<PathBuf>, interval_seconds: f64) -> Self {
        Self {
            path: path.into(),
            interval: interval_seconds,
            pid: i64::from(std::process::id()),
            clock: Arc::new(epoch_now),
            state: Mutex::new(RecorderState::default()),
        }
    }

    pub fn with_pid(mut self, pid: i64) -> Self {
        self.pid = pid;
        self
    }

    pub fn with_clock(mut self, clock: EpochClock) -> Self {
        self.clock = clock;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, phase: &str, now: f64, next_cycle_at: Option<f64>) {
        self.write_until(
            phase,
            now,
            next_cycle_at,
            now + self.interval + LIVENESS_GRACE_SECONDS,
        );
    }

    fn write_until(&self, phase: &str, now: f64, next_cycle_at: Option<f64>, expires_at: f64) {
        let (cycle_index, last, last_cycle, last_decision) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.written = Some((phase.to_owned(), now));
            (
                state.cycle_index,
                state.last.clone().unwrap_or_default(),
                state.last_cycle,
                state.last_decision.clone(),
            )
        };
        let activity = AutopilotActivity {
            pid: self.pid,
            phase: phase.to_owned(),
            cycle_index,
            updated_at: now,
            interval_seconds: self.interval,
            next_cycle_at,
            expires_at: Some(expires_at),
            last_emitted: last.emitted,
            last_dropped: last.dropped,
            last_reason: last.reason,
            last_relevant_tiers: last.relevant_tiers,
            last_emitted_tasks: last.emitted_tasks,
            last_prefiltered_tiers: last.prefiltered_tiers,
            last_discovery_cache: last.discovery_cache,
            last_dropped_findings: last.dropped_findings,
            last_cycle,
            last_decision,
        };
        let _ = write_activity(&self.path, &activity);
    }

    pub fn starting(&self) {
        self.write(PHASE_STARTING, (self.clock)(), None);
    }

    pub fn before_cycle(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.cycle_index += 1;
        }
        self.write(PHASE_RUNNING, (self.clock)(), None);
    }

    pub fn paused(&self) {
        let now = (self.clock)();
        let fresh = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.written.as_ref().is_some_and(|(phase, at)| {
                phase == PHASE_PAUSED && now - at < (self.interval + LIVENESS_GRACE_SECONDS) / 2.0
            })
        };
        if !fresh {
            self.write(PHASE_PAUSED, now, None);
        }
    }

    pub fn stopped(&self) {
        let now = (self.clock)();
        self.write_until(PHASE_STOPPED, now, None, now);
    }

    pub fn on_cycle(&self, result: &AutopilotPassResult) {
        let now = (self.clock)();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let last = LastCycle::from_result(result);
            let summary = last.summary(state.cycle_index, now);
            if summary.decided() {
                state.last_decision = Some(summary);
            }
            state.last_cycle = state.cycle_index;
            state.last = Some(last);
        }
        self.write(PHASE_IDLE, now, Some(now + self.interval));
    }
}

pub type SignalHandler = Arc<dyn Fn(i32) + Send + Sync>;

pub const SIGTERM: i32 = 15;
pub const SIGINT: i32 = 2;

#[cfg(unix)]
pub(crate) async fn watch_stop_signals(on_signal: SignalHandler, log: LogSink) {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(stream) => stream,
        Err(err) => {
            log(&format!("could not install the SIGTERM handler: {err}"));
            return;
        }
    };
    let mut int = match signal(SignalKind::interrupt()) {
        Ok(stream) => stream,
        Err(err) => {
            log(&format!("could not install the SIGINT handler: {err}"));
            return;
        }
    };
    loop {
        let signum = tokio::select! {
            _ = term.recv() => SIGTERM,
            _ = int.recv() => SIGINT,
        };
        on_signal(signum);
        flywheel_agents::process_groups::spawn_shutdown_sweep();
    }
}

#[cfg(not(unix))]
pub(crate) async fn watch_stop_signals(on_signal: SignalHandler, log: LogSink) {
    loop {
        if let Err(err) = tokio::signal::ctrl_c().await {
            log(&format!("could not install the interrupt handler: {err}"));
            return;
        }
        on_signal(SIGINT);
        flywheel_agents::process_groups::spawn_shutdown_sweep();
    }
}

pub trait AutopilotHost: Send + Sync {
    fn load_policy(
        &self,
        access: crate::config::Access,
    ) -> Result<Option<WorkPolicy>, crate::policy::PolicyError> {
        load_effective_policy(access)
    }

    fn stderr(&self) -> LogSink;

    fn repo_root(&self) -> Result<PathBuf, String>;

    fn queue_depth_store(
        &self,
        policy: Option<&WorkPolicy>,
        db_path: &Path,
        log: &LogSink,
    ) -> Option<Arc<dyn HarnessStore>> {
        open_queue_depth_store(
            policy,
            db_path,
            &default_store_registries(),
            &environ_from_process(),
            log,
        )
    }

    fn backoff_claims(
        &self,
        policy: Option<&WorkPolicy>,
        db_path: &Path,
        log: &LogSink,
    ) -> Option<Arc<dyn ClaimStore>> {
        open_backoff_claims(
            policy,
            db_path,
            &default_store_registries(),
            &environ_from_process(),
            log,
        )
    }

    fn run_cycle(
        &self,
        spec: &SinglePassSpec,
        queue_depth: Option<&QueueDepthFn<'_>>,
    ) -> Result<AutopilotPassResult, CycleError>;

    fn arm_stop_signals(&self, stop: &StopFlag, log: &LogSink);

    fn sleep(&self, stop: &StopFlag, seconds: f64) {
        interruptible_sleep(stop, seconds);
    }

    fn epoch_clock(&self) -> EpochClock {
        Arc::new(epoch_now)
    }

    fn utc_clock(&self) -> Clock {
        Arc::new(Utc::now)
    }
}

pub struct ProductionHost {
    runtime: Arc<tokio::runtime::Runtime>,
}

impl fmt::Debug for ProductionHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProductionHost").finish_non_exhaustive()
    }
}

impl ProductionHost {
    pub fn new() -> std::io::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            runtime: Arc::new(runtime),
        })
    }

    pub fn with_runtime(runtime: Arc<tokio::runtime::Runtime>) -> Self {
        Self { runtime }
    }
}

impl AutopilotHost for ProductionHost {
    fn stderr(&self) -> LogSink {
        Arc::new(|line: &str| eprintln!("{line}"))
    }

    fn repo_root(&self) -> Result<PathBuf, String> {
        resolve_repo_root()
    }

    fn run_cycle(
        &self,
        spec: &SinglePassSpec,
        queue_depth: Option<&QueueDepthFn<'_>>,
    ) -> Result<AutopilotPassResult, CycleError> {
        self.runtime
            .block_on(run_single_pass(spec, queue_depth))
            .map_err(|err| Box::new(err) as CycleError)
    }

    fn arm_stop_signals(&self, stop: &StopFlag, log: &LogSink) {
        let stop = stop.clone();
        let signal_log = log.clone();
        let on_signal: SignalHandler = Arc::new(move |signum: i32| {
            stop.set();
            signal_log(&format!(
                "stop signal {signum}; exiting after the current cycle"
            ));
        });
        let log = log.clone();
        self.runtime
            .spawn(async move { watch_stop_signals(on_signal, log).await });
    }
}

pub fn dry_run_pass(
    runtime: &ResolvedRuntime,
    queue_depth: Option<&QueueDepthFn<'_>>,
    log: &LogSink,
    stderr: &LogSink,
) -> i32 {
    let depth = match queue_depth {
        Some(probe) => probe(&runtime.tasks_dir),
        None => crate::autopilot::directory_queue_depth(&runtime.tasks_dir),
    };
    let depth = match depth {
        Ok(depth) => depth,
        Err(err) => {
            stderr(&format!(
                "flywheel autopilot: cannot measure the queue: {err}"
            ));
            return 1;
        }
    };
    let depth_i64 = i64::try_from(depth).unwrap_or(i64::MAX);
    let decision = if depth_i64 >= runtime.target_depth {
        "queue at or above target: nothing to author".to_owned()
    } else {
        format!(
            "would author up to {} task(s)",
            runtime.target_depth - depth_i64
        )
    };
    log(&format!(
        "dry run tasks={} queue_depth={depth} target_depth={} landing={}: {decision} \
         (dry run: no agent ran, nothing emitted)",
        python_path_str(&runtime.tasks_dir),
        runtime.target_depth,
        runtime.landing,
    ));
    0
}

pub fn main(argv: &[String]) -> i32 {
    match ProductionHost::new() {
        Ok(host) => run_main(argv, &host),
        Err(err) => {
            eprintln!("flywheel autopilot: cannot start the runtime: {err}");
            1
        }
    }
}

pub fn run_main(argv: &[String], host: &dyn AutopilotHost) -> i32 {
    let stderr = host.stderr();
    let args = match parse_args(argv) {
        Ok(args) => args,
        Err(message) => {
            stderr(USAGE);
            stderr(&format!("flywheel autopilot: error: {message}"));
            return 2;
        }
    };
    if args.help {
        println!("{HELP}");
        return 0;
    }
    let repo_root = match host.repo_root() {
        Ok(root) => root,
        Err(message) => {
            stderr(&message);
            return 1;
        }
    };
    let log = make_logger(LOG_PREFIX, stderr.clone());
    let access = if args.pause || args.resume {
        crate::config::Access::ReadOnly
    } else {
        crate::config::Access::Execute
    };
    let mut policy = match host.load_policy(access) {
        Ok(policy) => policy,
        Err(err) => {
            stderr(&format!("flywheel autopilot: policy error: {err}"));
            return 2;
        }
    };
    if let (Some(policy), Some(agent)) = (
        policy.as_mut(),
        args.agent.as_deref().filter(|a| !a.is_empty()),
    ) {
        policy.agent_id = Some(agent.to_owned());
    }
    if let Some(account) = &args.account {
        let bound = policy
            .as_mut()
            .ok_or_else(|| "--account needs a project policy".to_owned())
            .and_then(|policy| {
                policy.account = Some(account.clone());
                let home = crate::home::Home::from_env().map_err(|e| e.to_string())?;
                policy.bind_account(&home).map_err(|e| e.to_string())
            });
        if let Err(why) = bound {
            stderr(&format!("flywheel autopilot: {why}"));
            return 2;
        }
    }
    let policy = policy.as_ref();
    let log_dir = autopilot_log_dir(policy, &repo_root);
    let activity_path = match args.activity_file.as_deref().filter(|p| !p.is_empty()) {
        Some(path) => PathBuf::from(path),
        None => log_dir.join("activity.json"),
    };
    if args.pause || args.resume {
        return match set_paused(&activity_path, args.pause) {
            Ok(changed) => {
                let (verb, how) = if args.pause {
                    ("paused", "it finishes a running cycle, then holds")
                } else {
                    ("resumed", "it runs its next cycle within seconds")
                };
                let state = if changed { verb } else { "already" };
                let state = if changed {
                    state.to_owned()
                } else {
                    format!("{state} {verb}")
                };
                println!(
                    "autopilot {state} ({}); a running daemon picks it up: {how}",
                    python_path_str(&crate::autopilot_activity::pause_marker_path(
                        &activity_path
                    ))
                );
                0
            }
            Err(err) => {
                stderr(&format!(
                    "flywheel autopilot: cannot {} autopilot: {err}",
                    if args.pause { "pause" } else { "resume" }
                ));
                1
            }
        };
    }

    let runtime = resolve_runtime(&args, policy);
    let model = args
        .model
        .clone()
        .or_else(|| policy.and_then(|p| p.model.clone()));
    let db_path = resolve_daemon_db_path(policy, &repo_root);
    let depth_store = host.queue_depth_store(policy, &db_path, &log);
    let ledger = LedgerWriter {
        store: depth_store.clone(),
        log: log.clone(),
        now: host.utc_clock(),
    };
    let queue_depth = depth_store
        .map(|store| move |tasks_dir: &Path| actionable_queue_depth(tasks_dir, store.as_ref()));
    let queue_depth_probe: Option<&QueueDepthFn<'_>> = match &queue_depth {
        Some(probe) => Some(probe),
        None => None,
    };
    let spec = SinglePassSpec {
        repo_root: repo_root.clone(),
        tasks_dir: runtime.tasks_dir.clone(),
        target_depth: runtime.target_depth,
        landing: runtime.landing.clone(),
        weights: runtime.weights.clone(),
        model,
        deadlines: policy.map(|p| p.deadlines.clone()),
        agent_id: policy.and_then(|p| p.agent_id.clone()),
        effort: args.effort.clone(),
        agent_transport: None,
        credential: policy.and_then(|p| p.agent_credential.clone()),
        authoring_concurrency: policy
            .map_or(DEFAULT_AUTOPILOT_AUTHORING_CONCURRENCY, |p| {
                p.autopilot_authoring_concurrency
            })
            .try_into()
            .unwrap_or(1),
        discovery_cache: Some(log_dir.join(DISCOVERY_CACHE_FILENAME)),
        discovery_cache_ttl_seconds: policy
            .map_or(DEFAULT_AUTOPILOT_DISCOVERY_CACHE_TTL_SECONDS, |p| {
                p.autopilot_discovery_cache_ttl_seconds
            }),
    };
    let repo_text = python_path_str(&repo_root);
    let tasks_text = python_path_str(&runtime.tasks_dir);
    let mut run_cycle = || host.run_cycle(&spec, queue_depth_probe);

    if args.once && args.dry_run {
        return dry_run_pass(&runtime, queue_depth_probe, &log, &stderr);
    }
    if args.once {
        log(&format!(
            "single pass repo={repo_text} tasks={tasks_text} target_depth={} landing={}",
            runtime.target_depth, runtime.landing
        ));
        return match run_cycle() {
            Ok(result) => {
                log_result(&log, &result);
                ledger.pass(1, PassMode::Once, &result);
                0
            }
            Err(err) => {
                ledger.failed(1, PassMode::Once, &err);
                stderr(&format!("flywheel autopilot: {err}"));
                1
            }
        };
    }

    let interval = args.interval.unwrap_or_else(|| {
        policy
            .map(|p| p.autopilot_interval_seconds)
            .unwrap_or(DEFAULT_AUTOPILOT_INTERVAL_SECONDS)
    });
    log(&format!(
        "daemon started repo={repo_text} tasks={tasks_text} target_depth={} landing={} \
         interval={}s pid={}",
        runtime.target_depth,
        runtime.landing,
        py_float_repr(interval),
        std::process::id()
    ));

    let recorder =
        ActivityRecorder::new(activity_path.clone(), interval).with_clock(host.epoch_clock());
    recorder.starting();

    let stop = StopFlag::new();
    host.arm_stop_signals(&stop, &log);
    let gave_up = Cell::new(false);

    let backoff_claims = host.backoff_claims(policy, &db_path, &log);
    let backoff_unit = tasks_text.clone();
    let now_clock = host.utc_clock();

    let should_stop = || stop.is_set();
    let sleep = |seconds: f64, _should_stop: &dyn Fn() -> bool| host.sleep(&stop, seconds);
    let held = Cell::new(false);
    let cycle_index = Cell::new(0i64);
    let before_cycle = || {
        if held.replace(false) {
            log("resumed: the pause marker is gone");
        }
        cycle_index.set(cycle_index.get() + 1);
        recorder.before_cycle();
    };
    let paused = || is_paused(&activity_path);
    let on_paused = || {
        if !held.replace(true) {
            log(&format!(
                "paused by the operator ({} exists); no cycles until it is removed",
                python_path_str(&crate::autopilot_activity::pause_marker_path(
                    &activity_path
                ))
            ));
        }
        recorder.paused();
    };
    let last_noop: RefCell<Option<String>> = RefCell::new(None);
    let on_cycle = |result: &AutopilotPassResult| {
        if repeats_noop(&mut last_noop.borrow_mut(), result) {
        } else {
            log_result(&log, result);
        }
        recorder.on_cycle(result);
        ledger.pass(cycle_index.get(), PassMode::Daemon, result);
        if let Some(claims) = &backoff_claims {
            match apply_no_progress_backoff(
                result,
                claims.as_ref(),
                &backoff_unit,
                DEFAULT_NO_PROGRESS_BOUND,
                &now_clock,
                None,
            ) {
                Ok(outcome) if outcome.result == NoProgressResult::Queued => {
                    stop.set();
                    log(&format!(
                        "no progress for {} consecutive cycle(s); backed off and routed to the \
                         human-review queue (reason 'no-progress'); stopping.",
                        outcome.cycles
                    ));
                }
                Ok(_) => {}
                Err(err) => log(&format!(
                    "no-progress back-off failed ({}: {err}); continuing",
                    error_type_name(&err)
                )),
            }
        }
    };
    let on_cycle_failure = |err: &CycleError, consecutive: u32| {
        ledger.failed(cycle_index.get(), PassMode::Daemon, err);
        log(&format!(
            "cycle failed ({}: {err}) [{consecutive}/{MAX_CONSECUTIVE_CYCLE_FAILURES}]",
            error_type_name(err.as_ref())
        ));
    };
    let on_give_up = |consecutive: u32| {
        gave_up.set(true);
        log(&format!(
            "too many consecutive cycle failures ({consecutive}); exiting non-zero for \
             operator inspection."
        ));
    };
    let on_permanent_stop = |err: &CycleError| {
        ledger.failed(cycle_index.get(), PassMode::Daemon, err);
        gave_up.set(true);
        log(&format!(
            "permanent fault ({}: {err}); cannot succeed on retry; exiting non-zero for \
             operator inspection.",
            error_type_name(err.as_ref())
        ));
    };
    let cycles = run_daemon_loop(
        &mut run_cycle,
        interval,
        &should_stop,
        &sleep,
        DaemonHooks {
            before_cycle: Some(&before_cycle),
            on_cycle: Some(&on_cycle),
            on_cycle_failure: Some(&on_cycle_failure),
            on_give_up: Some(&on_give_up),
            on_permanent_stop: Some(&on_permanent_stop),
            max_cycles: None,
            paused: Some(&paused),
            on_paused: Some(&on_paused),
        },
    );
    recorder.stopped();
    log(&format!("daemon stopped after {cycles} cycle(s)"));
    if gave_up.get() { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autopilot::{DroppedFinding, EmittedTask, Finding, GraderSource, Tier};
    use crate::autopilot_activity::{is_record_live, read_activity, read_live_activity};
    use crate::claims::{InMemoryClaimStore, REASON_NO_PROGRESS, STOP_NO_PROGRESS};
    use flywheel_core::deadline_config::{DEFAULT_AUTOPILOT_AGENT_SECONDS, DeadlineClass};
    use flywheel_core::store_memory::InMemoryStore;
    use flywheel_core::task::{CommandGrader, Grader, Task};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU32, Ordering};
    use tempfile::TempDir;

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_string()).collect()
    }

    fn noop_sleep(_seconds: f64, _should_stop: &dyn Fn() -> bool) {}

    fn idle(reason: &str) -> AutopilotPassResult {
        AutopilotPassResult {
            reason: reason.to_owned(),
            target_depth: 5,
            queue_depth_before: 0,
            ..AutopilotPassResult::default()
        }
    }

    fn emitted_task(task_id: &str, tier: Tier) -> EmittedTask {
        let task = Task::new(
            "cover it",
            vec![Grader::Command(CommandGrader::new("pytest").unwrap())],
        )
        .with_id(task_id);
        EmittedTask::new(
            Finding::new(format!("find-{task_id}"), tier, task_id),
            task,
            "pytest",
            GraderSource::RepoCommand,
            "tests/x.py",
        )
    }

    fn result_with(
        emitted: Vec<EmittedTask>,
        dropped: Vec<DroppedFinding>,
        relevant: Vec<Tier>,
        reason: &str,
    ) -> AutopilotPassResult {
        AutopilotPassResult {
            emitted_paths: emitted
                .iter()
                .map(|e| PathBuf::from(format!("{}.json", e.task.id)))
                .collect(),
            emitted,
            dropped,
            relevant_tiers: relevant,
            reason: reason.to_owned(),
            target_depth: 5,
            ..AutopilotPassResult::default()
        }
    }

    #[derive(Debug, thiserror::Error)]
    #[error("{0}")]
    struct Boom(String);

    fn boom(message: &str) -> CycleError {
        Box::new(Boom(message.to_owned()))
    }

    fn orchestrator_schema_fault() -> CycleError {
        Box::new(RefillError::StopLedger(ClaimStoreError::Schema(
            OrchestratorSchemaError {
                observed: Some(99),
                expected: 1,
            },
        )))
    }

    fn dir_policy() -> WorkPolicy {
        WorkPolicy {
            tasks_dir: Some(PathBuf::from(".flywheel/tasks")),
            ..WorkPolicy::default()
        }
    }

    #[test]
    fn parse_args_mirrors_argparse() {
        assert_eq!(parse_args(&[]).unwrap(), AutopilotArgs::default());
        let parsed = parse_args(&argv(&[
            "--once",
            "--tasks-dir",
            "t",
            "--model",
            "m",
            "--target-depth",
            "8",
            "--interval",
            "2.5",
            "--activity-file",
            "a.json",
            "--agent",
            "codex",
            "--account",
            "work",
        ]))
        .unwrap();
        assert_eq!(
            parsed,
            AutopilotArgs {
                tasks_dir: Some("t".into()),
                model: Some("m".into()),
                target_depth: Some(8),
                interval: Some(2.5),
                once: true,
                activity_file: Some("a.json".into()),
                pause: false,
                resume: false,
                dry_run: false,
                agent: Some("codex".into()),
                account: Some("work".into()),
                effort: None,
                help: false,
            }
        );
        let parsed = parse_args(&argv(&["--model=a", "--model=b", "--interval=7"])).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("b"));
        assert_eq!(parsed.interval, Some(7.0));
        assert!(parse_args(&argv(&["-h"])).unwrap().help);
        assert!(parse_args(&argv(&["--help"])).unwrap().help);
        assert_eq!(
            parse_args(&argv(&["--interval", "-1"])).unwrap().interval,
            Some(-1.0)
        );
        assert_eq!(
            parse_args(&argv(&["--target-depth", " +1_000 "]))
                .unwrap()
                .target_depth,
            Some(1000)
        );
    }

    #[test]
    fn parse_args_accepts_unique_abbreviations_and_reports_ambiguity() {
        let parsed = parse_args(&argv(&["--targ", "3", "--inter=1", "--on"])).unwrap();
        assert_eq!(parsed.target_depth, Some(3));
        assert_eq!(parsed.interval, Some(1.0));
        assert!(parsed.once);
        assert_eq!(
            parse_args(&argv(&["--t", "1"])).unwrap_err(),
            "ambiguous option: --t could match --tasks-dir, --target-depth"
        );
        assert_eq!(
            parse_args(&argv(&["--t=1"])).unwrap_err(),
            "ambiguous option: --t=1 could match --tasks-dir, --target-depth"
        );
    }

    #[test]
    fn parse_args_errors_match_argparse_messages() {
        assert_eq!(
            parse_args(&argv(&["--interval", "x"])).unwrap_err(),
            "argument --interval: invalid float value: 'x'"
        );
        assert_eq!(
            parse_args(&argv(&["--target-depth", "1.5"])).unwrap_err(),
            "argument --target-depth: invalid int value: '1.5'"
        );
        assert_eq!(
            parse_args(&argv(&["--model"])).unwrap_err(),
            "argument --model: expected one argument"
        );
        assert_eq!(
            parse_args(&argv(&["--model", "--once"])).unwrap_err(),
            "argument --model: expected one argument"
        );
        assert_eq!(
            parse_args(&argv(&["--once=1"])).unwrap_err(),
            "argument --once: ignored explicit argument '1'"
        );
        assert_eq!(
            parse_args(&argv(&["--bogus", "foo", "-x"])).unwrap_err(),
            "unrecognized arguments: --bogus foo -x"
        );
        assert_eq!(
            parse_args(&argv(&["--bogus", "--interval", "x"])).unwrap_err(),
            "argument --interval: invalid float value: 'x'"
        );
    }

    #[test]
    fn negative_number_detection_matches_argparse() {
        assert!(looks_like_negative_number("-1"));
        assert!(looks_like_negative_number("-.5"));
        assert!(looks_like_negative_number("-10.25"));
        assert!(!looks_like_negative_number("-"));
        assert!(!looks_like_negative_number("-x"));
        assert!(!looks_like_negative_number("--1"));
        assert!(!looks_like_negative_number("1"));
    }

    #[test]
    fn resolve_runtime_prefers_flag_then_policy_then_default() {
        let policy = WorkPolicy {
            tasks_dir: Some(PathBuf::from("queue")),
            autopilot_target_depth: 7,
            autopilot_landing: "pr".into(),
            autopilot_weights: Some(crate::policy::AutopilotWeights {
                tier: 1.5,
                ..crate::policy::AutopilotWeights::default()
            }),
            ..WorkPolicy::default()
        };

        let defaults = resolve_runtime(&AutopilotArgs::default(), None);
        assert_eq!(defaults.tasks_dir, PathBuf::from(DEFAULT_TASKS_DIR));
        assert_eq!(defaults.target_depth, DEFAULT_TARGET_DEPTH);
        assert_eq!(defaults.landing, DEFAULT_LANDING);
        assert_eq!(defaults.weights, ScoreWeights::default());

        let from_policy = resolve_runtime(&AutopilotArgs::default(), Some(&policy));
        assert_eq!(from_policy.tasks_dir, PathBuf::from("queue"));
        assert_eq!(from_policy.target_depth, 7);
        assert_eq!(from_policy.landing, "pr");
        assert_eq!(from_policy.weights.tier, 1.5);

        let from_flags = resolve_runtime(
            &AutopilotArgs {
                tasks_dir: Some("flag-dir".into()),
                target_depth: Some(2),
                ..AutopilotArgs::default()
            },
            Some(&policy),
        );
        assert_eq!(from_flags.tasks_dir, PathBuf::from("flag-dir"));
        assert_eq!(from_flags.target_depth, 2);
        assert_eq!(from_flags.landing, "pr");
        assert_eq!(from_flags.weights.tier, 1.5);
        let empty = resolve_runtime(
            &AutopilotArgs {
                tasks_dir: Some(String::new()),
                ..AutopilotArgs::default()
            },
            Some(&policy),
        );
        assert_eq!(empty.tasks_dir, PathBuf::from("queue"));
    }

    #[test]
    fn daemon_db_path_anchors_relative_paths_under_the_repo() {
        let repo = Path::new("/repo");
        assert_eq!(
            resolve_daemon_db_path(None, repo),
            PathBuf::from("/repo/.flywheel/flywheel.sqlite")
        );
        let relative = WorkPolicy {
            db_path: Some(PathBuf::from("state/fw.sqlite")),
            ..WorkPolicy::default()
        };
        assert_eq!(
            resolve_daemon_db_path(Some(&relative), repo),
            PathBuf::from("/repo/state/fw.sqlite")
        );
        let absolute = WorkPolicy {
            db_path: Some(PathBuf::from("/var/fw.sqlite")),
            ..WorkPolicy::default()
        };
        assert_eq!(
            resolve_daemon_db_path(Some(&absolute), repo),
            PathBuf::from("/var/fw.sqlite")
        );
    }

    #[test]
    fn dry_run_requires_once() {
        assert_eq!(
            parse_args(&argv(&["--dry-run"])).unwrap_err(),
            "argument --dry-run: requires --once"
        );
        let parsed = parse_args(&argv(&["--once", "--dry-run"])).unwrap();
        assert!(parsed.once && parsed.dry_run);
    }

    #[test]
    fn a_dry_run_decides_from_the_queue_and_writes_nothing() {
        let dir = TempDir::new().unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(tasks.join("active")).unwrap();
        let runtime = ResolvedRuntime {
            tasks_dir: tasks.clone(),
            target_depth: 3,
            landing: "merge".into(),
            weights: ScoreWeights::default(),
        };
        let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        let log: LogSink = Arc::new(move |m: &str| sink.lock().unwrap().push(m.to_owned()));
        let probe = |_: &Path| -> Result<usize, crate::sources::WorkSourceError> { Ok(1) };
        assert_eq!(dry_run_pass(&runtime, Some(&probe), &log, &log), 0);
        let full = |_: &Path| -> Result<usize, crate::sources::WorkSourceError> { Ok(3) };
        assert_eq!(dry_run_pass(&runtime, Some(&full), &log, &log), 0);
        let logged = lines.lock().unwrap().join("\n");
        assert!(logged.contains("queue_depth=1 target_depth=3"), "{logged}");
        assert!(logged.contains("would author up to 2 task(s)"), "{logged}");
        assert!(logged.contains("nothing to author"), "{logged}");
        assert!(logged.contains("nothing emitted"), "{logged}");
        let entries: Vec<_> = std::fs::read_dir(&tasks).unwrap().collect();
        assert_eq!(entries.len(), 1);
    }

    #[test]
    fn progress_is_an_emit_or_a_full_queue() {
        assert!(!cycle_made_progress(&idle("nothing actionable")));
        assert!(cycle_made_progress(&result_with(
            vec![emitted_task("fix-a", Tier::CoreFeatureWork)],
            vec![],
            vec![],
            "emitted 1"
        )));
        let full = AutopilotPassResult {
            queue_depth_before: 5,
            target_depth: 5,
            ..AutopilotPassResult::default()
        };
        assert!(cycle_made_progress(&full));
    }

    #[test]
    fn backoff_queues_the_repo_after_the_bound_and_resets_on_progress() {
        let claims = InMemoryClaimStore::new();
        let now: Clock = Arc::new(Utc::now);
        let unit = "/repo/.flywheel/tasks";
        let first = apply_no_progress_backoff(&idle("idle"), &claims, unit, 3, &now, None).unwrap();
        assert_eq!(first.result, NoProgressResult::Waiting);
        assert_eq!(first.cycles, 1);
        let productive = result_with(
            vec![emitted_task("fix-a", Tier::CoreFeatureWork)],
            vec![],
            vec![],
            "emitted 1",
        );
        let reset = apply_no_progress_backoff(&productive, &claims, unit, 3, &now, None).unwrap();
        assert_eq!(reset.result, NoProgressResult::Progressed);
        for expected in 1..=2 {
            let outcome =
                apply_no_progress_backoff(&idle("idle"), &claims, unit, 3, &now, None).unwrap();
            assert_eq!(outcome.result, NoProgressResult::Waiting);
            assert_eq!(outcome.cycles, expected);
        }
        let queued =
            apply_no_progress_backoff(&idle("idle again"), &claims, unit, 3, &now, None).unwrap();
        assert_eq!(queued.result, NoProgressResult::Queued);
        assert_eq!(queued.cycles, 3);
        let queue = claims.list_human_review_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].reason, REASON_NO_PROGRESS);
        assert_eq!(queue[0].task_id, unit);
        let witnesses = claims
            .list_subject_stop_events(unit)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == STOP_NO_PROGRESS)
            .count();
        assert_eq!(witnesses, 4);
    }

    #[test]
    fn idle_cycle_does_not_exit_and_a_later_cycle_authors() {
        let calls = Cell::new(0u32);
        let results = Mutex::new(Vec::new());
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            let result = if calls.get() == 1 {
                idle("idle")
            } else {
                result_with(
                    vec![emitted_task("fix-a", Tier::CoreFeatureWork)],
                    vec![],
                    vec![Tier::CoreFeatureWork],
                    "emitted 1",
                )
            };
            results.lock().unwrap().push(result.clone());
            Ok(result)
        };
        let stop = Cell::new(false);
        let sleeps = Cell::new(0u32);
        let sleep = |_seconds: f64, _should_stop: &dyn Fn() -> bool| {
            sleeps.set(sleeps.get() + 1);
            if sleeps.get() >= 2 {
                stop.set(true);
            }
        };
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| stop.get(),
            &sleep,
            DaemonHooks {
                max_cycles: Some(10),
                ..DaemonHooks::default()
            },
        );
        assert!(cycles >= 2);
        let results = results.lock().unwrap();
        assert_eq!(results[0].emitted_count(), 0);
        assert!(results[1..].iter().any(|r| r.emitted_count() >= 1));
    }

    #[test]
    fn loop_runs_until_stop_signal_not_until_empty() {
        let calls = Cell::new(0u32);
        let stop = Cell::new(false);
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            Ok(idle("idle"))
        };
        let sleep = |_seconds: f64, _should_stop: &dyn Fn() -> bool| {
            if calls.get() >= 3 {
                stop.set(true);
            }
        };
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| stop.get(),
            &sleep,
            DaemonHooks {
                max_cycles: Some(50),
                ..DaemonHooks::default()
            },
        );
        assert!(cycles >= 3);
        assert_eq!(calls.get(), cycles);
    }

    #[test]
    fn stop_before_first_cycle_runs_nothing() {
        let mut run_cycle = || panic!("no cycle should run when stop is set up front");
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| true,
            &noop_sleep,
            DaemonHooks::default(),
        );
        assert_eq!(cycles, 0);
    }

    #[test]
    fn one_failing_cycle_is_contained_then_a_further_cycle_runs() {
        let calls = Cell::new(0u32);
        let failures = Mutex::new(Vec::new());
        let gave_up = Mutex::new(Vec::new());
        let stop = Cell::new(false);
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            if calls.get() == 1 {
                Err(boom("transient cycle failure"))
            } else {
                Ok(idle("recovered"))
            }
        };
        let sleep = |_seconds: f64, _should_stop: &dyn Fn() -> bool| {
            if calls.get() >= 2 {
                stop.set(true);
            }
        };
        let on_cycle_failure = |err: &CycleError, n: u32| {
            failures.lock().unwrap().push((err.to_string(), n));
        };
        let on_give_up = |n: u32| gave_up.lock().unwrap().push(n);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| stop.get(),
            &sleep,
            DaemonHooks {
                on_cycle_failure: Some(&on_cycle_failure),
                on_give_up: Some(&on_give_up),
                max_cycles: Some(50),
                ..DaemonHooks::default()
            },
        );
        assert!(calls.get() >= 2);
        assert!(gave_up.lock().unwrap().is_empty());
        assert_eq!(
            *failures.lock().unwrap(),
            [("transient cycle failure".to_owned(), 1)]
        );
        assert_eq!(cycles, 2);
    }

    #[test]
    fn every_cycle_failing_stops_bounded_and_surfaces_give_up() {
        let calls = Cell::new(0u32);
        let gave_up = Mutex::new(Vec::new());
        let backoffs = Mutex::new(Vec::new());
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            Err(boom("always fails"))
        };
        let sleep = |seconds: f64, _should_stop: &dyn Fn() -> bool| {
            backoffs.lock().unwrap().push(seconds);
        };
        let on_give_up = |n: u32| gave_up.lock().unwrap().push(n);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| false,
            &sleep,
            DaemonHooks {
                on_give_up: Some(&on_give_up),
                max_cycles: Some(10_000),
                ..DaemonHooks::default()
            },
        );
        assert_eq!(calls.get(), MAX_CONSECUTIVE_CYCLE_FAILURES);
        assert_eq!(cycles, MAX_CONSECUTIVE_CYCLE_FAILURES);
        assert_eq!(*gave_up.lock().unwrap(), [MAX_CONSECUTIVE_CYCLE_FAILURES]);
        let expected =
            vec![CYCLE_FAILURE_BACKOFF_SECONDS; (MAX_CONSECUTIVE_CYCLE_FAILURES - 1) as usize];
        assert_eq!(*backoffs.lock().unwrap(), expected);
    }

    #[test]
    fn consecutive_count_resets_across_an_intervening_success() {
        let calls = Cell::new(0u32);
        let gave_up = Mutex::new(Vec::new());
        let stop = Cell::new(false);
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            if calls.get() % 2 == 1 {
                Err(boom("odd cycle fails"))
            } else {
                Ok(idle("even ok"))
            }
        };
        let sleep = |_seconds: f64, _should_stop: &dyn Fn() -> bool| {
            if calls.get() >= 2 * MAX_CONSECUTIVE_CYCLE_FAILURES + 2 {
                stop.set(true);
            }
        };
        let on_give_up = |n: u32| gave_up.lock().unwrap().push(n);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| stop.get(),
            &sleep,
            DaemonHooks {
                on_give_up: Some(&on_give_up),
                max_cycles: Some(10_000),
                ..DaemonHooks::default()
            },
        );
        assert!(gave_up.lock().unwrap().is_empty());
        assert!(cycles >= 2 * MAX_CONSECUTIVE_CYCLE_FAILURES);
    }

    #[test]
    fn permanent_fault_stops_after_one_cycle_without_burning_strikes() {
        let calls = Cell::new(0u32);
        let failures = Mutex::new(Vec::new());
        let permanent = Mutex::new(Vec::new());
        let gave_up = Mutex::new(Vec::new());
        let slept = Cell::new(false);
        let mut run_cycle = || {
            calls.set(calls.get() + 1);
            Err(orchestrator_schema_fault())
        };
        let sleep = |_seconds: f64, _should_stop: &dyn Fn() -> bool| slept.set(true);
        let on_cycle_failure = |_err: &CycleError, n: u32| failures.lock().unwrap().push(n);
        let on_permanent_stop = |err: &CycleError| permanent.lock().unwrap().push(err.to_string());
        let on_give_up = |n: u32| gave_up.lock().unwrap().push(n);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            0.0,
            &|| false,
            &sleep,
            DaemonHooks {
                on_cycle_failure: Some(&on_cycle_failure),
                on_permanent_stop: Some(&on_permanent_stop),
                on_give_up: Some(&on_give_up),
                max_cycles: Some(10_000),
                ..DaemonHooks::default()
            },
        );
        assert_eq!(cycles, 1);
        assert_eq!(calls.get(), 1);
        assert!(failures.lock().unwrap().is_empty());
        assert!(gave_up.lock().unwrap().is_empty());
        assert!(!slept.get());
        let permanent = permanent.lock().unwrap();
        assert_eq!(permanent.len(), 1);
        assert!(permanent[0].contains("orchestrator_schema_version=99"));
    }

    #[test]
    fn cycle_fault_classification_recognizes_both_schema_markers() {
        let orchestrator = orchestrator_schema_fault();
        assert_eq!(
            classify_cycle_fault(orchestrator.as_ref()),
            Some(FaultClass::Permanent)
        );
        assert_eq!(
            error_type_name(orchestrator.as_ref()),
            "OrchestratorSchemaError"
        );
        let core: CycleError = Box::new(StoreError::Schema(StoreSchemaError {
            observed_version: Some(7),
            expected_version: 1,
        }));
        assert_eq!(
            classify_cycle_fault(core.as_ref()),
            Some(FaultClass::Permanent)
        );
        assert_eq!(error_type_name(core.as_ref()), "StoreSchemaError");
        let generic = boom("boom");
        assert_eq!(classify_cycle_fault(generic.as_ref()), None);
        assert_eq!(error_type_name(generic.as_ref()), "Exception");
        let io: CycleError = Box::new(std::io::Error::other("disk"));
        assert_eq!(error_type_name(io.as_ref()), "OSError");
    }

    fn recorder_at(path: &Path, interval: f64, pid: i64, ticks: &[f64]) -> ActivityRecorder {
        let ticks: Vec<f64> = ticks.to_vec();
        let index = AtomicU32::new(0);
        ActivityRecorder::new(path, interval)
            .with_pid(pid)
            .with_clock(Arc::new(move || {
                let i = index.fetch_add(1, Ordering::SeqCst) as usize;
                ticks[i.min(ticks.len() - 1)]
            }))
    }

    #[test]
    fn recorder_starting_then_running_then_idle() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("activity.json");
        let recorder = recorder_at(&path, 300.0, 999, &[10.0, 20.0, 30.0]);

        recorder.starting();
        let starting = read_activity(Some(&path)).unwrap();
        assert_eq!(starting.phase, PHASE_STARTING);
        assert_eq!(starting.pid, 999);
        assert_eq!(starting.cycle_index, 0);
        assert_eq!(
            starting.expires_at,
            Some(10.0 + 300.0 + LIVENESS_GRACE_SECONDS)
        );

        recorder.before_cycle();
        let running = read_activity(Some(&path)).unwrap();
        assert_eq!(running.phase, PHASE_RUNNING);
        assert_eq!(running.cycle_index, 1);
        assert_eq!(running.last_emitted, 0);
        assert_eq!(running.next_cycle_at, None);

        let result = result_with(
            vec![emitted_task("fix-a", Tier::ProductionDown)],
            vec![DroppedFinding {
                finding: Finding::new("d1", Tier::BrokenBuild, "x"),
                reason: "ungradeable".into(),
            }],
            vec![Tier::ProductionDown],
            "emitted 1, dropped 1",
        );
        recorder.on_cycle(&result);
        let idle = read_activity(Some(&path)).unwrap();
        assert_eq!(idle.phase, PHASE_IDLE);
        assert_eq!(idle.last_emitted, 1);
        assert_eq!(idle.last_dropped, 1);
        assert_eq!(idle.last_reason, "emitted 1, dropped 1");
        assert_eq!(idle.last_relevant_tiers, vec![1]);
        assert_eq!(
            idle.last_emitted_tasks,
            vec![EmittedSummary {
                task_id: "fix-a".into(),
                tier: 1
            }]
        );
        assert_eq!(idle.next_cycle_at, Some(330.0));
    }

    #[test]
    fn running_snapshot_carries_previous_cycle_summary() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("activity.json");
        let recorder = recorder_at(&path, 60.0, 1, &[0.0]);
        recorder.before_cycle();
        recorder.on_cycle(&result_with(
            vec![emitted_task("fix-a", Tier::ProductionDown)],
            vec![],
            vec![],
            "cycle 1",
        ));
        recorder.before_cycle();
        let running = read_activity(Some(&path)).unwrap();
        assert_eq!(running.phase, PHASE_RUNNING);
        assert_eq!(running.cycle_index, 2);
        assert_eq!(running.last_emitted, 1);
        assert_eq!(running.last_reason, "cycle 1");
        assert_eq!(running.last_discovery_cache, "not consulted");
        assert!(running.last_prefiltered_tiers.is_empty());
    }

    #[test]
    fn idle_snapshot_records_prefilter_skips_and_cache_use() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("activity.json");
        let recorder = recorder_at(&path, 60.0, 1, &[0.0]);
        recorder.before_cycle();
        recorder.on_cycle(&AutopilotPassResult {
            prefiltered: vec![crate::autopilot_context::TierPrefilterSkip {
                tier: Tier::ProductionDown,
                reason: "structural pre-filter: no deployment".to_owned(),
            }],
            discovery_cache: DiscoveryCacheStatus::Partial {
                reused: vec![Tier::TestCoverage],
            },
            ..idle("cycle 1")
        });
        let snapshot = read_activity(Some(&path)).unwrap();
        assert_eq!(snapshot.last_prefiltered_tiers, vec![1]);
        assert_eq!(snapshot.last_discovery_cache, "partial (reused tiers 6)");
    }

    #[test]
    fn recorder_drives_through_daemon_loop() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("activity.json");
        let recorder = recorder_at(&path, 42.0, 7, &[100.0]);
        let results = Mutex::new(VecDeque::from([
            idle("idle cycle"),
            result_with(
                vec![emitted_task("fix-z", Tier::ImminentSevereRisk)],
                vec![],
                vec![],
                "emitted 1",
            ),
        ]));
        let ran = Cell::new(0u32);
        let mut run_cycle = || {
            ran.set(ran.get() + 1);
            Ok(results.lock().unwrap().pop_front().unwrap())
        };
        let before_cycle = || recorder.before_cycle();
        let on_cycle = |result: &AutopilotPassResult| recorder.on_cycle(result);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            42.0,
            &|| ran.get() >= 2,
            &noop_sleep,
            DaemonHooks {
                before_cycle: Some(&before_cycle),
                on_cycle: Some(&on_cycle),
                max_cycles: Some(2),
                ..DaemonHooks::default()
            },
        );
        assert_eq!(cycles, 2);
        let last = read_activity(Some(&path)).unwrap();
        assert_eq!(last.phase, PHASE_IDLE);
        assert_eq!(last.cycle_index, 2);
        assert_eq!(last.last_emitted, 1);
        assert_eq!(last.last_reason, "emitted 1");
        assert_eq!(last.next_cycle_at, Some(142.0));
    }

    #[test]
    fn liveness_record_publishes_then_lapses() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("activity.json");
        let recorder = recorder_at(&path, 300.0, 4242, &[1000.0]);
        recorder.starting();
        let published = read_activity(Some(&path)).unwrap();
        let deadline = published.expires_at.unwrap();
        assert_eq!(deadline, 1000.0 + 300.0 + LIVENESS_GRACE_SECONDS);
        let adopted = read_live_activity(Some(&path), Some(1200.0)).unwrap();
        assert_eq!(adopted, published);
        assert_eq!(adopted.pid, 4242);
        assert!(read_live_activity(Some(&path), Some(deadline - 0.001)).is_some());
        assert!(read_live_activity(Some(&path), Some(deadline)).is_none());
        assert!(read_live_activity(Some(&path), Some(5000.0)).is_none());
        assert!(!is_record_live(Some(&published), deadline + 1.0));
        assert!(read_live_activity(Some(&dir.path().join("never.json")), Some(1.0)).is_none());
    }

    struct FakeHost {
        policy: Result<WorkPolicy, crate::policy::PolicyError>,
        stderr: Arc<Mutex<Vec<String>>>,
        root: PathBuf,
        specs: Mutex<Vec<SinglePassSpec>>,
        probed: Mutex<Vec<Option<usize>>>,
        outcomes: Mutex<VecDeque<Result<AutopilotPassResult, CycleError>>>,
        depth_store: Option<Arc<InMemoryStore>>,
        claims: Option<Arc<InMemoryClaimStore>>,
        armed: Mutex<Option<StopFlag>>,
        stop_after_cycles: Option<u32>,
        cycles: AtomicU32,
    }

    impl FakeHost {
        fn new(policy: Result<WorkPolicy, crate::policy::PolicyError>, root: PathBuf) -> Self {
            Self {
                policy,
                stderr: Arc::new(Mutex::new(Vec::new())),
                root,
                specs: Mutex::new(Vec::new()),
                probed: Mutex::new(Vec::new()),
                outcomes: Mutex::new(VecDeque::new()),
                depth_store: None,
                claims: None,
                armed: Mutex::new(None),
                stop_after_cycles: None,
                cycles: AtomicU32::new(0),
            }
        }

        fn script(self, outcomes: Vec<Result<AutopilotPassResult, CycleError>>) -> Self {
            *self.outcomes.lock().unwrap() = outcomes.into();
            self
        }

        fn stop_after(mut self, cycles: u32) -> Self {
            self.stop_after_cycles = Some(cycles);
            self
        }

        fn with_claims(mut self, claims: Arc<InMemoryClaimStore>) -> Self {
            self.claims = Some(claims);
            self
        }

        fn with_depth_store(mut self, store: Arc<InMemoryStore>) -> Self {
            self.depth_store = Some(store);
            self
        }

        fn lines(&self) -> Vec<String> {
            self.stderr.lock().unwrap().clone()
        }

        fn err_text(&self) -> String {
            self.lines().join("\n")
        }
    }

    impl AutopilotHost for FakeHost {
        fn load_policy(
            &self,
            _access: crate::config::Access,
        ) -> Result<Option<WorkPolicy>, crate::policy::PolicyError> {
            self.policy.clone().map(Some)
        }

        fn stderr(&self) -> LogSink {
            let lines = self.stderr.clone();
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()))
        }

        fn repo_root(&self) -> Result<PathBuf, String> {
            if self.root.as_os_str().is_empty() {
                return Err("ERROR: not inside a git repository.".to_owned());
            }
            Ok(self.root.clone())
        }

        fn queue_depth_store(
            &self,
            _policy: Option<&WorkPolicy>,
            _db_path: &Path,
            _log: &LogSink,
        ) -> Option<Arc<dyn HarnessStore>> {
            self.depth_store.clone().map(|s| s as Arc<dyn HarnessStore>)
        }

        fn backoff_claims(
            &self,
            _policy: Option<&WorkPolicy>,
            _db_path: &Path,
            _log: &LogSink,
        ) -> Option<Arc<dyn ClaimStore>> {
            self.claims.clone().map(|c| c as Arc<dyn ClaimStore>)
        }

        fn run_cycle(
            &self,
            spec: &SinglePassSpec,
            queue_depth: Option<&QueueDepthFn<'_>>,
        ) -> Result<AutopilotPassResult, CycleError> {
            self.specs.lock().unwrap().push(spec.clone());
            self.probed
                .lock()
                .unwrap()
                .push(queue_depth.map(|probe| probe(&spec.tasks_dir).unwrap()));
            let count = self.cycles.fetch_add(1, Ordering::SeqCst) + 1;
            if self.stop_after_cycles.is_some_and(|n| count >= n)
                && let Some(stop) = self.armed.lock().unwrap().as_ref()
            {
                stop.set();
            }
            match self.outcomes.lock().unwrap().pop_front() {
                Some(outcome) => outcome,
                None => {
                    if self.stop_after_cycles.is_none()
                        && let Some(stop) = self.armed.lock().unwrap().as_ref()
                    {
                        stop.set();
                    }
                    Ok(idle("idle"))
                }
            }
        }

        fn arm_stop_signals(&self, stop: &StopFlag, _log: &LogSink) {
            *self.armed.lock().unwrap() = Some(stop.clone());
        }

        fn sleep(&self, _stop: &StopFlag, _seconds: f64) {}

        fn epoch_clock(&self) -> EpochClock {
            Arc::new(|| 1000.0)
        }
    }

    fn host(dir: &TempDir, policy: WorkPolicy) -> FakeHost {
        FakeHost::new(Ok(policy), dir.path().to_path_buf())
    }

    #[test]
    fn bad_argument_prints_usage_and_exits_2() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy());
        assert_eq!(run_main(&argv(&["--bogus"]), &host), 2);
        assert_eq!(
            host.lines(),
            vec![
                USAGE.to_owned(),
                "flywheel autopilot: error: unrecognized arguments: --bogus".to_owned()
            ]
        );
        assert!(host.specs.lock().unwrap().is_empty());
    }

    #[test]
    fn help_exits_0_without_running() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy());
        assert_eq!(run_main(&argv(&["--help"]), &host), 0);
        assert!(host.specs.lock().unwrap().is_empty());
    }

    #[test]
    fn missing_repo_root_exits_1_with_the_message() {
        let host = FakeHost::new(Ok(dir_policy()), PathBuf::new());
        assert_eq!(run_main(&argv(&["--once"]), &host), 1);
        assert_eq!(host.lines(), vec!["ERROR: not inside a git repository."]);
    }

    #[test]
    fn policy_error_exits_2_before_any_pass() {
        let dir = TempDir::new().unwrap();
        let host = FakeHost::new(
            Err(crate::policy::PolicyError::Invalid("bad config".into())),
            dir.path().to_path_buf(),
        );
        assert_eq!(run_main(&argv(&["--once"]), &host), 2);
        let text = host.err_text();
        assert!(
            text.starts_with("flywheel autopilot: policy error: "),
            "{text}"
        );
        assert!(host.specs.lock().unwrap().is_empty());
    }

    #[test]
    fn once_runs_one_pass_logs_the_result_and_exits_0() {
        let dir = TempDir::new().unwrap();
        let result = result_with(
            vec![emitted_task("fix-a", Tier::CoreFeatureWork)],
            vec![DroppedFinding {
                finding: Finding::new("d1", Tier::TechDebt, "x"),
                reason: "ungradeable".into(),
            }],
            vec![Tier::CoreFeatureWork],
            "emitted 1, dropped 1",
        );
        let host = host(
            &dir,
            WorkPolicy {
                autopilot_target_depth: 3,
                autopilot_landing: "pr".into(),
                ..dir_policy()
            },
        )
        .script(vec![Ok(result)]);
        assert_eq!(run_main(&argv(&["--once", "--model", "m"]), &host), 0);
        let root = python_path_str(dir.path());
        assert_eq!(
            host.lines(),
            vec![
                format!(
                    "[autopilot] single pass repo={root} tasks=.flywheel/tasks target_depth=3 landing=pr"
                ),
                "[autopilot] emitted 1, dropped 1".to_owned(),
                "[autopilot] emitted fix-a.json".to_owned(),
                "[autopilot] dropped d1: ungradeable".to_owned(),
            ]
        );
        let specs = host.specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].model.as_deref(), Some("m"));
        assert_eq!(specs[0].landing, "pr");
        assert_eq!(specs[0].target_depth, 3);
        assert_eq!(specs[0].repo_root, dir.path());
        assert_eq!(*host.probed.lock().unwrap(), vec![None]);
    }

    #[test]
    fn once_failing_pass_exits_1() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy()).script(vec![Err(boom("agent unreachable"))]);
        assert_eq!(run_main(&argv(&["--once"]), &host), 1);
        assert_eq!(
            host.lines().last().map(String::as_str),
            Some("flywheel autopilot: agent unreachable")
        );
    }

    #[test]
    fn once_threads_the_policy_deadline_override_to_the_pass() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, deadline_policy(0.05));
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        let specs = host.specs.lock().unwrap();
        let deadlines = specs[0].deadlines.clone().unwrap();
        assert_eq!(
            deadlines.for_class(DeadlineClass::AutopilotAgent),
            Some(0.05)
        );
        assert_ne!(
            deadlines.for_class(DeadlineClass::AutopilotAgent),
            Some(DEFAULT_AUTOPILOT_AGENT_SECONDS)
        );
        let host = host_with(&dir, deadline_policy(0.0));
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        let specs = host.specs.lock().unwrap();
        let deadlines = specs[0].deadlines.clone().unwrap();
        assert_eq!(deadlines.for_class(DeadlineClass::AutopilotAgent), None);
    }

    #[test]
    fn once_threads_the_cycle_cost_controls_to_the_pass() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy());
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        {
            let specs = host.specs.lock().unwrap();
            assert_eq!(specs[0].authoring_concurrency, 3);
            assert_eq!(specs[0].discovery_cache_ttl_seconds, 21_600.0);
            assert_eq!(
                specs[0].discovery_cache.as_deref(),
                Some(
                    dir.path()
                        .join(".flywheel/logs/autopilot/discovery-cache.json")
                        .as_path()
                )
            );
        }
        let host = host_with(
            &dir,
            WorkPolicy {
                autopilot_authoring_concurrency: 1,
                autopilot_discovery_cache_ttl_seconds: 0.0,
                ..dir_policy()
            },
        );
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        let specs = host.specs.lock().unwrap();
        assert_eq!(specs[0].authoring_concurrency, 1);
        assert_eq!(specs[0].discovery_cache_ttl_seconds, 0.0);
    }

    #[test]
    fn an_identical_noop_cycle_is_logged_once() {
        let mut last = None;
        let noop = idle("queue depth 1 already at or above target 1; nothing emitted");
        assert!(!repeats_noop(&mut last, &noop));
        assert!(repeats_noop(&mut last, &noop));
        assert!(repeats_noop(&mut last, &noop));
        let other = idle("queue depth 0; nothing actionable");
        assert!(!repeats_noop(&mut last, &other));
        let decided = AutopilotPassResult {
            discovery_cache: DiscoveryCacheStatus::Hit,
            ..idle("queue depth 0; nothing actionable")
        };
        assert!(!repeats_noop(&mut last, &decided));
        assert!(
            !repeats_noop(&mut last, &noop),
            "a decision in between resets it"
        );
    }

    #[test]
    fn log_result_reports_prefilter_skips_cache_use_and_suppressed_findings() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink_lines = lines.clone();
        let log: LogSink =
            Arc::new(move |line: &str| sink_lines.lock().unwrap().push(line.to_owned()));
        let result = AutopilotPassResult {
            prefiltered: vec![crate::autopilot_context::TierPrefilterSkip {
                tier: Tier::ProductionDown,
                reason: "structural pre-filter: no deployment".to_owned(),
            }],
            discovery_cache: DiscoveryCacheStatus::Hit,
            already_authored: vec!["t5-a".to_owned()],
            notes: vec!["discovery cache write failed (x): denied".to_owned()],
            ..idle("idle")
        };
        log_result(&log, &result);
        assert_eq!(
            *lines.lock().unwrap(),
            vec![
                "tier 1 skipped: structural pre-filter: no deployment",
                "discovery cache: hit",
                "skipped 1 finding(s) already authored at this repo state: t5-a",
                "discovery cache write failed (x): denied",
                "idle",
            ]
        );
    }

    fn host_with(dir: &TempDir, policy: WorkPolicy) -> FakeHost {
        host(dir, policy)
    }

    fn deadline_policy(seconds: f64) -> WorkPolicy {
        let mut policy = dir_policy();
        policy.deadlines.autopilot_agent_seconds = (seconds > 0.0).then_some(seconds);
        policy
    }

    #[test]
    fn no_policy_spec_forwards_none_deadlines_and_defaults() {
        let args = AutopilotArgs::default();
        let runtime = resolve_runtime(&args, None);
        let spec = SinglePassSpec {
            tasks_dir: runtime.tasks_dir,
            target_depth: runtime.target_depth,
            landing: runtime.landing,
            weights: runtime.weights,
            ..SinglePassSpec::new("/repo", "/repo/.flywheel/tasks")
        };
        assert_eq!(spec.deadlines, None);
        assert_eq!(
            DeadlineConfig::default().for_class(DeadlineClass::AutopilotAgent),
            Some(DEFAULT_AUTOPILOT_AGENT_SECONDS)
        );
        assert_eq!(spec.target_depth, DEFAULT_TARGET_DEPTH);
        assert_eq!(spec.landing, DEFAULT_LANDING);
    }

    #[test]
    fn daemon_uses_the_store_backed_actionable_depth_probe() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy()).with_depth_store(Arc::new(InMemoryStore::new()));
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        assert_eq!(*host.probed.lock().unwrap(), vec![Some(0)]);
    }

    #[test]
    fn every_pass_records_its_decisions_in_the_store_ledger() {
        use crate::autopilot_ledger::{KIND_CYCLE, KIND_DECISION, KIND_PREFIX};
        use flywheel_core::store::{LedgerFilter, LedgerStore};
        let dir = TempDir::new().unwrap();
        let store = Arc::new(InMemoryStore::new());
        let tier = Tier::try_from(5).unwrap();
        let emitted = result_with(
            vec![emitted_task("t1", tier)],
            vec![DroppedFinding {
                finding: Finding::new("d1", tier, "vague"),
                reason: "ungradeable".into(),
            }],
            vec![tier],
            "emitted 1",
        );
        let host = host(&dir, dir_policy())
            .with_depth_store(store.clone())
            .script(vec![Ok(emitted)]);
        assert_eq!(run_main(&argv(&["--once"]), &host), 0);
        let rows = store
            .list_ledger_entries(&LedgerFilter::kind_prefix(KIND_PREFIX))
            .unwrap();
        let kinds: Vec<&str> = rows.iter().map(|r| r.kind.as_str()).collect();
        assert_eq!(kinds, [KIND_CYCLE, KIND_DECISION, KIND_DECISION]);
        assert_eq!(rows[0].payload["mode"], "once");
        assert_eq!(rows[2].payload["reason"], "ungradeable");

        let store = Arc::new(InMemoryStore::new());
        let host = host_with(&dir, dir_policy())
            .with_depth_store(store.clone())
            .script(vec![Err(boom("agent unreachable"))]);
        assert_eq!(run_main(&argv(&["--once"]), &host), 1);
        let rows = store.list_ledger_entries(&LedgerFilter::default()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, KIND_CYCLE);
        assert_eq!(rows[0].payload["outcome"], "error");
        assert_eq!(rows[0].payload["error"], "agent unreachable");

        let store = Arc::new(InMemoryStore::new());
        let activity = dir.path().join("logs").join("ledger-act.json");
        let host = host_with(&dir, dir_policy())
            .with_depth_store(store.clone())
            .stop_after(2);
        let code = run_main(
            &argv(&["--activity-file", activity.to_str().unwrap()]),
            &host,
        );
        assert_eq!(code, 0);
        let cycles: Vec<i64> = store
            .list_ledger_entries(&LedgerFilter::kind_prefix(KIND_CYCLE))
            .unwrap()
            .iter()
            .map(|r| r.payload["cycle"].as_i64().unwrap())
            .collect();
        assert_eq!(cycles, [1, 2]);
    }

    #[test]
    fn daemon_returns_non_zero_when_it_gives_up() {
        let dir = TempDir::new().unwrap();
        let outcomes = (0..MAX_CONSECUTIVE_CYCLE_FAILURES)
            .map(|_| Err(boom("cycle blew up")))
            .collect();
        let activity = dir.path().join("act.json");
        let host = host(&dir, dir_policy()).script(outcomes);
        let code = run_main(
            &argv(&[
                "--interval",
                "0",
                "--activity-file",
                activity.to_str().unwrap(),
            ]),
            &host,
        );
        assert_eq!(code, 1);
        let root = python_path_str(dir.path());
        let lines = host.lines();
        assert_eq!(
            lines[0],
            format!(
                "[autopilot] daemon started repo={root} tasks=.flywheel/tasks target_depth=5 \
                 landing=merge interval=0.0s pid={}",
                std::process::id()
            )
        );
        assert_eq!(
            lines[1],
            "[autopilot] cycle failed (Exception: cycle blew up) [1/5]"
        );
        assert_eq!(
            lines[5],
            "[autopilot] cycle failed (Exception: cycle blew up) [5/5]"
        );
        assert_eq!(
            lines[6],
            "[autopilot] too many consecutive cycle failures (5); exiting non-zero for \
             operator inspection."
        );
        assert_eq!(lines[7], "[autopilot] daemon stopped after 5 cycle(s)");
        let activity = read_activity(Some(&activity)).unwrap();
        assert_eq!(activity.phase, PHASE_STOPPED);
        assert!(!is_record_live(Some(&activity), activity.updated_at));
        assert_eq!(activity.cycle_index, 5);
        assert_eq!(activity.pid, i64::from(std::process::id()));
    }

    #[test]
    fn daemon_permanent_fault_exits_non_zero_after_one_cycle() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy()).script(vec![Err(orchestrator_schema_fault())]);
        let activity = dir.path().join("act.json");
        let code = run_main(
            &argv(&["--activity-file", activity.to_str().unwrap()]),
            &host,
        );
        assert_eq!(code, 1);
        let text = host.err_text();
        assert!(
            text.contains("[autopilot] permanent fault (OrchestratorSchemaError: stop ledger: "),
            "{text}"
        );
        assert!(
            text.contains("cannot succeed on retry; exiting non-zero"),
            "{text}"
        );
        assert!(
            text.ends_with("[autopilot] daemon stopped after 1 cycle(s)"),
            "{text}"
        );
        assert!(!text.contains("cycle failed ("));
    }

    #[test]
    fn daemon_stops_on_the_armed_signal_after_the_current_cycle() {
        let dir = TempDir::new().unwrap();
        let activity = dir.path().join("logs").join("act.json");
        let host = host(&dir, dir_policy()).stop_after(2);
        let code = run_main(
            &argv(&[
                "--interval",
                "42",
                "--activity-file",
                activity.to_str().unwrap(),
            ]),
            &host,
        );
        assert_eq!(code, 0);
        let lines = host.lines();
        assert!(lines[0].contains("interval=42.0s"), "{}", lines[0]);
        assert_eq!(
            lines.last().unwrap(),
            "[autopilot] daemon stopped after 2 cycle(s)"
        );
        let activity = read_activity(Some(&activity)).unwrap();
        assert_eq!(activity.phase, PHASE_STOPPED);
        assert_eq!(activity.cycle_index, 2);
        assert_eq!(activity.interval_seconds, 42.0);
        assert_eq!(activity.next_cycle_at, None);
        assert_eq!(activity.expires_at, Some(activity.updated_at));
        assert!(!is_record_live(Some(&activity), activity.updated_at));
    }

    #[test]
    fn a_paused_loop_runs_no_cycle_until_resumed() {
        let ran = Cell::new(0u32);
        let checks = Cell::new(0u32);
        let held_for = Cell::new(0u32);
        let mut run_cycle = || {
            ran.set(ran.get() + 1);
            Ok(idle("nothing"))
        };
        let paused = || {
            checks.set(checks.get() + 1);
            checks.get() <= 3
        };
        let on_paused = || held_for.set(held_for.get() + 1);
        let slept = Mutex::new(Vec::new());
        let sleep = |seconds: f64, _: &dyn Fn() -> bool| slept.lock().unwrap().push(seconds);
        let cycles = run_daemon_loop(
            &mut run_cycle,
            300.0,
            &|| ran.get() >= 1,
            &sleep,
            DaemonHooks {
                paused: Some(&paused),
                on_paused: Some(&on_paused),
                ..DaemonHooks::default()
            },
        );
        assert_eq!(cycles, 1, "held checks are not cycles");
        assert_eq!(held_for.get(), 3);
        assert_eq!(
            *slept.lock().unwrap(),
            vec![PAUSE_POLL_SECONDS; 3],
            "a held loop polls the marker, never waits a whole interval"
        );
    }

    #[test]
    fn pause_and_resume_write_and_remove_the_marker_and_exit() {
        let dir = TempDir::new().unwrap();
        let activity = dir.path().join("logs").join("act.json");
        let marker = crate::autopilot_activity::pause_marker_path(&activity);
        let file = activity.to_str().unwrap();
        let host = host(&dir, dir_policy());
        assert_eq!(
            run_main(&argv(&["--pause", "--activity-file", file]), &host),
            0
        );
        assert!(marker.is_file());
        assert_eq!(
            run_main(&argv(&["--pause", "--activity-file", file]), &host),
            0
        );
        assert_eq!(
            run_main(&argv(&["--resume", "--activity-file", file]), &host),
            0
        );
        assert!(!marker.exists());
        assert!(!activity.exists(), "no daemon ran");
        assert!(parse_args(&argv(&["--pause", "--once"])).is_err());
        assert!(parse_args(&argv(&["--pause", "--resume"])).is_err());
    }

    #[test]
    fn the_recorder_marks_paused_live_and_stopped_lapsed() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("act.json");
        let recorder = ActivityRecorder::new(&path, 30.0).with_clock(Arc::new(|| 500.0));
        recorder.before_cycle();
        recorder.paused();
        let paused = read_activity(Some(&path)).unwrap();
        assert_eq!(paused.phase, PHASE_PAUSED);
        assert_eq!(paused.cycle_index, 1);
        assert!(is_record_live(Some(&paused), 500.0));
        recorder.stopped();
        let stopped = read_activity(Some(&path)).unwrap();
        assert_eq!(stopped.phase, PHASE_STOPPED);
        assert!(!is_record_live(Some(&stopped), 500.0));
    }

    #[test]
    fn the_record_names_the_cycle_its_summary_came_from() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("act.json");
        let recorder = recorder_at(&path, 5.0, 1, &[10.0, 20.0, 30.0, 40.0, 50.0, 60.0]);
        recorder.before_cycle();
        let decided = AutopilotPassResult {
            discovery_cache: DiscoveryCacheStatus::Miss,
            ..idle("emitted 1 task(s)")
        };
        recorder.on_cycle(&decided);
        recorder.before_cycle();
        recorder.before_cycle();
        let running = read_activity(Some(&path)).unwrap();
        assert_eq!(running.cycle_index, 3);
        assert_eq!(running.last_cycle, 1, "a failed cycle records no summary");
        recorder.stopped();
        assert_eq!(read_activity(Some(&path)).unwrap().last_cycle, 1);
    }

    #[test]
    fn a_noop_cycle_keeps_the_last_decision() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("act.json");
        let recorder = recorder_at(&path, 5.0, 1, &[10.0, 20.0, 30.0, 40.0]);
        recorder.before_cycle();
        let decided = AutopilotPassResult {
            discovery_cache: DiscoveryCacheStatus::Miss,
            ..idle("emitted 1 task(s)")
        };
        recorder.on_cycle(&decided);
        recorder.before_cycle();
        recorder.on_cycle(&idle("queue at target; nothing emitted"));
        let record = read_activity(Some(&path)).unwrap();
        assert_eq!(record.last_cycle, 2);
        assert_eq!(record.last_reason, "queue at target; nothing emitted");
        let kept = record.last_decision.expect("the decision survives");
        assert_eq!(kept.cycle, 1);
        assert_eq!(kept.reason, "emitted 1 task(s)");
        assert_eq!(kept.at, 20.0);
    }

    #[test]
    fn a_paused_daemon_rewrites_its_record_only_to_stay_live() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("act.json");
        let clock = Arc::new(Mutex::new(100.0_f64));
        let read = clock.clone();
        let recorder =
            ActivityRecorder::new(&path, 4.0).with_clock(Arc::new(move || *read.lock().unwrap()));
        let window = 4.0 + LIVENESS_GRACE_SECONDS;
        recorder.paused();
        let first = read_activity(Some(&path)).unwrap().updated_at;
        *clock.lock().unwrap() = 102.0;
        recorder.paused();
        assert_eq!(read_activity(Some(&path)).unwrap().updated_at, first);
        *clock.lock().unwrap() = 100.0 + window / 2.0;
        recorder.paused();
        let again = read_activity(Some(&path)).unwrap();
        assert_eq!(again.updated_at, 100.0 + window / 2.0);
        assert!(is_record_live(
            Some(&again),
            again.updated_at + window / 2.0
        ));
    }

    #[test]
    fn daemon_backs_off_a_never_progressing_repo_and_stops() {
        let dir = TempDir::new().unwrap();
        let claims = Arc::new(InMemoryClaimStore::new());
        let host = host(&dir, dir_policy())
            .with_claims(claims.clone())
            .script(vec![
                Ok(idle("idle 1")),
                Ok(idle("idle 2")),
                Ok(idle("idle 3")),
            ]);
        let code = run_main(
            &argv(&[
                "--activity-file",
                dir.path().join("act.json").to_str().unwrap(),
            ]),
            &host,
        );
        assert_eq!(code, 0);
        assert_eq!(host.cycles.load(Ordering::SeqCst), 3);
        let text = host.err_text();
        assert!(
            text.contains(
                "[autopilot] no progress for 3 consecutive cycle(s); backed off and routed to \
                 the human-review queue (reason 'no-progress'); stopping."
            ),
            "{text}"
        );
        assert!(
            text.ends_with("[autopilot] daemon stopped after 3 cycle(s)"),
            "{text}"
        );
        let queue = claims.list_human_review_queue().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].reason, REASON_NO_PROGRESS);
        assert_eq!(queue[0].task_id, ".flywheel/tasks");
    }

    #[test]
    fn daemon_default_activity_path_lands_under_the_repo_logs() {
        let dir = TempDir::new().unwrap();
        let host = host(&dir, dir_policy()).stop_after(1);
        assert_eq!(run_main(&[], &host), 0);
        let expected = dir
            .path()
            .join(".flywheel")
            .join("logs")
            .join("autopilot")
            .join("activity.json");
        assert!(read_activity(Some(&expected)).is_some());
    }
}
