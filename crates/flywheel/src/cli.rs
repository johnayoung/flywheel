use crate::autopilot_supervisor::AutopilotSupervisor;
use crate::docs;
use crate::exec;
use crate::tui::{
    self, DAEMON_AUTOPILOT, DAEMON_WORKER, DaemonControl, DaemonError, DaemonFactory,
    DaemonSpawnSpec, DaemonStatus, open_store_bundle, resolve_tasks_dir_for_worker,
};
use crate::worker_supervisor::{DEFAULT_STOP_TIMEOUT, WorkerSupervisor};
use flywheel_container::spawn_container_orphan_reap;
use flywheel_core::audit::{
    AuditArgs, DEFAULT_POLL_INTERVAL, PolicyError as AuditPolicyError, StopFlag, logs_root_for_db,
    resolve_db_path as resolve_audit_db_path, resolve_policy, run_audit,
    validate_flag_combinations,
};
use flywheel_core::harness::{DEFAULT_AGENT_ID, ShutdownSignal};
use flywheel_core::lifecycle::Status;
use flywheel_core::store::DEFAULT_PARTITION;
use flywheel_core::store_sqlite::SqliteStore;
use flywheel_core::workflow::{self as core_workflow, RunStore};
use flywheel_orchestrator::autopilot_run::{
    self, looks_like_negative_number, match_long_option, parse_float_arg,
};
use flywheel_orchestrator::autopilot_supervised_run::{
    self, DEFAULT_MAX_RESPAWNS, DEFAULT_WINDOW_SECONDS,
};
use flywheel_orchestrator::held_out_gate::HeldOutGraderSource;
use flywheel_orchestrator::orchestrate::OrchestratorReport;
use flywheel_orchestrator::policy::{WorkPolicy, resolve_grader_env};
use flywheel_orchestrator::store_factory::build_store;
use flywheel_orchestrator::store_registry::environ_from_process;
use flywheel_orchestrator::supervision_policy::{SupervisionBudget, SupervisionPolicy};
use flywheel_orchestrator::triage_run;
use flywheel_orchestrator::workflow::{
    self as orchestrator_workflow, Access, ArchiveRequest, ArchiveRunner, OrchestrateRequest,
    OrchestrateRunner, Verbs, default_store_registries, load_effective_policy, python_path_str,
    resolve_db_path, store_config_for, store_partition,
};
use flywheel_worktree::daemon::{
    self, LandingLayout, RunOnceError, RunOnceRequest, arm_signals, build_held_out_source,
    make_agents_resolve_conflict, make_logger, resolve_landing_base, resolve_model, run_once,
    strategy_name_for, worker_registry, wrap_for_backend,
};
use flywheel_worktree::phase::{ArchiveOptions, archive_completed_phases};
use flywheel_worktree::submit_registry::SubmitBuildRequest;
use flywheel_worktree::submitter::{LandingLedger, Logger};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub const PROG: &str = "fw";

pub const ORCHESTRATOR_VERBS: [&str; 11] = [
    "init",
    "status",
    "live",
    "history",
    "show",
    "archive",
    "recover",
    "resolve",
    "recheck-blocked",
    "validate",
    "pauses",
];

pub const CORE_VERBS: [&str; 3] = ["interrupt", "approve", "reject"];
pub const SAY_VERB: &str = "say";
pub const CORE_STEER_VERB: &str = "steer";

pub const WORKER_VERB: &str = "worker";
pub const AUTOPILOT_VERB: &str = "autopilot";
pub const AUTOPILOT_SUPERVISED_VERB: &str = "autopilot-supervised";
pub const TRIAGE_VERB: &str = "triage";
pub const AUDIT_VERB: &str = "audit";
pub const HIDDEN_ORCHESTRATOR_VERBS: [&str; 2] = ["next", "orchestrate"];
pub const WORKFLOW_VERB: &str = "workflow";
pub const DOCS_VERB: &str = "docs";
pub const HUB_VERB: &str = "hub";

pub const USAGE: &str = "usage: flywheel [--json] [--help] [--version] <verb> [args...]
       fw [--json] [--help] [--version] <verb> [args...]

'flywheel' and 'fw' are byte-identical entries on one implementation.
Bare invocation opens the operator console in a TTY; '--json' (or any
invocation whose stdout is not a TTY) prints one JSON snapshot and
exits 0.

Verbs:
  init             set up this repo's project (writes nothing into the repo)
  worker [--once]  run the worktree daemon loop (--once: one drain; --task ID)
  autopilot        keep the queue full (neverending; --once for one pass)
  triage           triage the intake board (neverending; --once for one pass)
  status [--json]  print every active task's state
  live [--watch N] print one line per in-flight run (optionally tailing)
  history [--json] list finished runs, one line per task, newest first
  show ID [--json] show one run in full (accepts a run_id or task id)
  say RUN_ID MSG   inject an operator message into a live run
  interrupt RUN_ID interrupt a live run
  approve RUN_ID   approve a parked manual-approval gate
  reject RUN_ID    reject a parked manual-approval gate (--feedback TEXT)
  archive          move done phases out of active/
  recover          finalize stranded lifecycles
  resolve ID        abandon a strand (--reason TEXT) so its phase archives
  pauses [--json]  list session-limit pauses; pauses clear SEL --reason TEXT
  reland TASK_ID   retry a parked task's landing on its branch head (--db PATH)
  land BRANCH      land a branch's head as a task (--task ID; --db PATH)
  recheck-blocked  re-evaluate blocked lifecycles' requires
  validate         statically validate active tasks' graders (lint)
  audit RUN_ID     stream the totally-ordered audit records for a run
  audit --project  print this project's audit rows, newest last (--json: NDJSON)
  purge            delete this project's transcript bodies (--project: the whole project dir)
  docs [TOPIC]     print a curated operator doc (bare: list the topics)
  hub serve        run the web workspace of agent terminals (hub url: login links + QR)
  hub commands S   print / copy (OSC 52) the code blocks an agent session suggested
  exec [PROMPT]    run one agent call (no tasks, store, worktree, or config)
  project ls       list known projects (--json); also: project prune, project relink [PATH]
  project path     print this repo's project dir (--specs, --tasks, --logs, --root, ...)
  spec export DIR  copy this repo's specs (incl. archive/) into DIR (--force); also: spec ls
  config [--json]  print the effective config, each key with its source
  trust            approve this repo's .flywheel.toml (--revoke to withdraw)
  db upgrade       migrate the store in place to this build's schema
  eval set|...     build task sets from past work; replay them under agent-setup variants
  self-update      build a landed checkout and install fw + flywheel in place (--dry-run, --json)

Store verbs work in any git repo: state lives under
$FLYWHEEL_HOME/projects/<id>/ (default ~/.flywheel), keyed by the id in
the repo's .git/config. A directory outside a git repo is refused.
Settings: $FLYWHEEL_HOME/config.toml, the repo's .flywheel.toml (once
trusted), and $FLYWHEEL_HOME/projects/<id>/config.toml; see 'fw config'.

Each verb forwards its own --help to the underlying implementation,
so 'flywheel <verb> --help' (equivalently 'fw <verb> --help') lists
that verb's specific flags.
";

pub type WorkerMain = fn(&[String]) -> i32;

#[derive(Clone, Default)]
pub struct ShellBindings {
    pub worker: Option<WorkerMain>,
    pub orchestrate: Option<OrchestrateRunner>,
}

impl std::fmt::Debug for ShellBindings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellBindings")
            .field("worker", &self.worker.is_some())
            .field("orchestrate", &self.orchestrate.is_some())
            .finish()
    }
}

impl ShellBindings {
    pub fn verbs(&self) -> Verbs {
        Verbs {
            orchestrate: self.orchestrate.clone(),
            archive: Some(archive_runner()),
        }
    }
}

pub fn default_bindings() -> ShellBindings {
    ShellBindings {
        worker: Some(daemon::main),
        orchestrate: Some(orchestrate_runner()),
    }
}

pub fn run(argv: Vec<String>) -> i32 {
    run_with(argv, default_bindings())
}

pub fn run_with(argv: Vec<String>, bindings: ShellBindings) -> i32 {
    let args = argv.get(1..).unwrap_or(&[]);
    let mut out = std::io::stdout();
    let mut err = std::io::stderr();
    let code = route(args, &bindings, &mut out, &mut err);
    let _ = out.flush();
    let _ = err.flush();
    code
}

const READ_ONLY_VERBS: [&str; 8] = [
    "status",
    "live",
    "history",
    "show",
    "validate",
    AUDIT_VERB,
    DOCS_VERB,
    crate::config_verbs::CONFIG_VERB,
];

fn exit_quietly_on_closed_stdout() {
    #[cfg(unix)]
    // SAFETY: resetting a signal disposition to its default has no
    // preconditions; no handler is installed for SIGPIPE.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

pub fn route(
    args: &[String],
    bindings: &ShellBindings,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let Some(first) = args.first() else {
        return tui::main_with(&[], Some(daemon_factory()));
    };
    if first == "-h" || first == "--help" {
        let _ = out.write_all(USAGE.as_bytes());
        return 0;
    }
    if first == "-V" || first == "--version" {
        let _ = writeln!(out, "{PROG} {}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    if first.starts_with('-') {
        return tui::main_with(args, Some(daemon_factory()));
    }
    let verb = first.as_str();
    let rest = &args[1..];
    if READ_ONLY_VERBS.contains(&verb) {
        exit_quietly_on_closed_stdout();
    }

    if ORCHESTRATOR_VERBS.contains(&verb) || HIDDEN_ORCHESTRATOR_VERBS.contains(&verb) {
        return orchestrator_workflow::main(args, &bindings.verbs());
    }
    if verb == WORKFLOW_VERB {
        return match rest.first() {
            Some(sub) if !sub.starts_with('-') => delegate_producer(rest.to_vec(), err),
            _ => core_workflow::main(rest),
        };
    }
    if CORE_VERBS.contains(&verb) {
        return delegate_producer(args.to_vec(), err);
    }
    if verb == SAY_VERB {
        let mut core_argv = vec![CORE_STEER_VERB.to_owned()];
        core_argv.extend_from_slice(rest);
        return delegate_producer(core_argv, err);
    }
    if verb == WORKER_VERB {
        return match bindings.worker {
            Some(worker_main) => worker_main(rest),
            None => {
                let _ = writeln!(err, "error: {WORKER_VERB} is not available in this build");
                2
            }
        };
    }
    if verb == flywheel_worktree::reland::RELAND_VERB {
        return flywheel_worktree::reland::main_with(rest, out, err);
    }
    if verb == flywheel_worktree::land::LAND_VERB {
        return flywheel_worktree::land::main_with(rest, out, err);
    }
    if verb == AUTOPILOT_VERB {
        return autopilot_run::main(rest);
    }
    if verb == AUTOPILOT_SUPERVISED_VERB {
        return autopilot_supervised_run::main(rest);
    }
    if verb == TRIAGE_VERB {
        return triage_run::main(rest);
    }
    if verb == AUDIT_VERB {
        if rest.iter().any(|a| a == "--project") {
            return crate::ledger_verbs::run_audit_project(rest, out, err);
        }
        return delegate_audit(rest, out, err);
    }
    if verb == crate::ledger_verbs::PURGE_VERB {
        return crate::ledger_verbs::run_purge(rest, out, err);
    }
    if verb == DOCS_VERB {
        return docs::run_with(rest, out, err);
    }
    if verb == HUB_VERB {
        let extensions = flywheel_hub::cli::HubExtensions {
            flywheel: Some(std::sync::Arc::new(
                crate::hub_flywheel::HubFlywheel::for_current_exe(),
            )),
            graders: Some(std::sync::Arc::new(crate::hub_graders::CoreGraderRunner)),
            audit: Some(std::sync::Arc::new(crate::hub_audit::HubAudit::new())),
        };
        return flywheel_hub::cli::run_with(rest, out, err, &extensions);
    }
    if verb == crate::project::PROJECT_VERB {
        return crate::project::run_with(rest, out, err);
    }
    if verb == crate::spec::SPEC_VERB {
        return crate::spec::run_with(rest, out, err);
    }
    if verb == crate::config_verbs::CONFIG_VERB {
        return crate::config_verbs::run_config(rest, out, err);
    }
    if verb == crate::config_verbs::TRUST_VERB {
        return crate::config_verbs::run_trust(rest, out, err);
    }
    if verb == crate::eval_verbs::EVAL_VERB {
        return crate::eval_verbs::run_eval(rest, out, err);
    }
    if verb == crate::harness_verbs::HARNESS_VERB {
        return crate::harness_verbs::run_harness(rest, out, err);
    }
    if verb == crate::db_verbs::DB_VERB {
        return crate::db_verbs::run_db(rest, out, err);
    }
    #[cfg(unix)]
    if verb == crate::self_update::SELF_UPDATE_VERB {
        return crate::self_update::run_with(rest, out, err);
    }
    #[cfg(not(unix))]
    if verb == "self-update" {
        let _ = writeln!(
            err,
            "fw self-update is unix-only; on Windows reinstall with `cargo install --path crates/flywheel --locked`"
        );
        return 2;
    }
    if verb == exec::EXEC_VERB {
        return exec::run_with(rest, out, err);
    }

    let _ = writeln!(err, "{PROG}: unknown command: {verb}");
    let _ = writeln!(err, "  see '{PROG} --help' for the verb list");
    2
}

fn delegate_producer(core_argv: Vec<String>, err: &mut dyn Write) -> i32 {
    if core_argv.iter().skip(1).any(|a| a == "-h" || a == "--help") {
        return core_workflow::main(&core_argv);
    }
    let explicit_db = core_argv
        .iter()
        .skip(1)
        .any(|a| a == "--db" || a.starts_with("--db="));
    let loaded = if explicit_db {
        Ok(None)
    } else {
        load_effective_policy(Access::ReadOnly)
    };
    let policy = match loaded {
        Ok(policy) => policy,
        Err(failure) => {
            let _ = writeln!(err, "{PROG}: policy error: {failure}");
            return 2;
        }
    };
    let backend = policy
        .as_ref()
        .map_or("sqlite", |p| p.store_backend.as_str());
    let home_project = !explicit_db && policy.as_ref().is_some_and(|p| p.project.is_some());
    if backend == "sqlite" && !home_project {
        return core_workflow::main(&core_argv);
    }
    let db_path = resolve_db_path(None, policy.as_ref());
    let bundle = match open_store_bundle(policy.as_ref(), &db_path) {
        Ok(bundle) => bundle,
        Err(failure) => {
            let _ = writeln!(err, "{PROG}: {failure}");
            return 2;
        }
    };
    let mut argv = core_argv;
    if home_project {
        argv.splice(
            1..1,
            ["--db".to_owned(), db_path.to_string_lossy().into_owned()],
        );
    }
    let store: Arc<dyn RunStore> = Arc::new(bundle.core);
    core_workflow::main_with_store(&argv, Some(store))
}

fn delegate_audit(rest: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    let explicit_db = rest.iter().any(|a| a == "--db" || a.starts_with("--db="));
    let help = rest.iter().any(|a| a == "-h" || a == "--help");
    if explicit_db || help {
        return audit_main(rest, out, err);
    }
    let policy = match load_effective_policy(Access::ReadOnly) {
        Ok(policy) => policy,
        Err(failure) => {
            let _ = writeln!(err, "{PROG}: policy error: {failure}");
            return 2;
        }
    };
    let db_path = resolve_db_path(None, policy.as_ref());
    let mut argv = vec!["--db".to_owned(), db_path.to_string_lossy().into_owned()];
    argv.extend_from_slice(rest);
    audit_main_in(&argv, &store_partition(policy.as_ref()), out, err)
}

pub const AUDIT_PROG: &str = "flywheel audit";

pub const AUDIT_USAGE: &str =
    "usage: flywheel audit [-h] [--db DB] [--logs-root LOGS_ROOT] [--json]
                      [--follow] [--poll-interval POLL_INTERVAL] [--redact]
                      [--redact-policy NAME] [--raw] [--dry-run]
                      [--redact-salt SALT]
                      run_id
";

pub const AUDIT_HELP: &str = "usage: flywheel audit [-h] [--db DB] [--logs-root LOGS_ROOT] [--json]
                      [--follow] [--poll-interval POLL_INTERVAL] [--redact]
                      [--redact-policy NAME] [--raw] [--dry-run]
                      [--redact-salt SALT]
                      run_id

Print the totally-ordered audit stream for one run. Default output is a human-readable one-line-per-record view; --json switches to NDJSON; --follow tails until the lifecycle reaches a terminal status (Ctrl-C exits cleanly with code 130).

Redaction is on by default: payloads pass through a best-effort policy before display so the output is safe to paste into tickets or chats. Use --raw to opt out for authorized forensics. Redaction is best-effort -- unmatched secrets can still pass through, and the store remains the unredacted source of truth.

positional arguments:
  run_id                The run_id whose audit stream to read.

options:
  -h, --help            show this help message and exit
  --db DB               SQLite database path (default: $FLYWHEEL_DB or
                        flywheel.db).
  --logs-root LOGS_ROOT
                        Telemetry logs root holding runs/<run_id>.jsonl
                        (default: the 'logs' directory next to the database).
  --json                Emit one JSON object per record (NDJSON) instead of
                        the text view.
  --follow              Tail the audit stream live; exits when the lifecycle
                        reaches a terminal status (DONE, FAILED,
                        INTERNAL_ERROR, INTERRUPTED).
  --poll-interval POLL_INTERVAL
                        Polling interval for --follow in seconds (default:
                        0.25).
  --redact              Explicitly enable redaction (already on by default).
                        Useful in scripts that want unambiguous intent.
  --redact-policy NAME  Select a redaction policy: 'default' (pattern set +
                        env-value redactor seeded from ANTHROPIC_API_KEY) or
                        'strict' (default + denylist for credential-reading
                        tools Read/Bash). Any other value fails fast before
                        streaming.
  --raw                 Disable redaction and emit verbatim payloads exactly
                        as stored. Use only for authorized forensics on
                        trusted output sinks.
  --dry-run             Stream the run through the selected policy and emit a
                        coverage report (records scanned, records redacted,
                        hits per label) without printing any payload content.
                        Useful for verifying a policy catches the secrets you
                        expect before relying on it.
  --redact-salt SALT    Salt for stable [REDACTED:label:digest] tokens (HMAC-
                        SHA256). Identical secrets render to the same token
                        across records so a consumer can correlate
                        occurrences; the cleartext is never recoverable from a
                        token. Default: no salt -> bare [REDACTED:label]
                        tokens.

Redaction usage (on by default; best-effort -- the store remains the unredacted source of truth):
  --redact                   explicit opt-in (already the default)
  --redact-policy NAME       'default' | 'strict'
  --redact-salt SALT         stable [REDACTED:label:digest] tokens for correlation
  --dry-run                  coverage report only; no payload content printed
  --raw                      verbatim output for authorized forensics (disables redaction)
";

const AUDIT_OPTIONS: [&str; 11] = [
    "--help",
    "--db",
    "--logs-root",
    "--json",
    "--follow",
    "--poll-interval",
    "--redact",
    "--redact-policy",
    "--raw",
    "--dry-run",
    "--redact-salt",
];

#[derive(Debug, Clone)]
pub struct AuditCommand {
    pub args: AuditArgs,
    pub db: Option<String>,
    pub logs_root: Option<String>,
}

#[derive(Debug, Clone)]
pub enum AuditParsed {
    Command(AuditCommand),
    Help,
}

fn take_value(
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

fn reject_inline(flag: &str, inline: Option<&str>) -> Result<(), String> {
    match inline {
        Some(value) => Err(format!(
            "argument {flag}: ignored explicit argument '{value}'"
        )),
        None => Ok(()),
    }
}

pub fn parse_audit_args(argv: &[String]) -> Result<AuditParsed, String> {
    let mut run_id: Option<String> = None;
    let mut extras: Vec<String> = Vec::new();
    let mut db: Option<String> = None;
    let mut logs_root: Option<String> = None;
    let mut json = false;
    let mut follow = false;
    let mut poll_interval = DEFAULT_POLL_INTERVAL;
    let mut redact = false;
    let mut redact_policy: Option<String> = None;
    let mut raw = false;
    let mut dry_run = false;
    let mut redact_salt: Option<String> = None;
    let mut only_positionals = false;
    let mut iter = argv.iter();
    while let Some(token) = iter.next() {
        if only_positionals
            || !token.starts_with('-')
            || token == "-"
            || looks_like_negative_number(token)
        {
            if run_id.is_none() {
                run_id = Some(token.clone());
            } else {
                extras.push(token.clone());
            }
            continue;
        }
        if token == "--" {
            only_positionals = true;
            continue;
        }
        if token == "-h" {
            return Ok(AuditParsed::Help);
        }
        if !token.starts_with("--") {
            extras.push(token.clone());
            continue;
        }
        let (flag, inline) = match token.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (token.as_str(), None),
        };
        let Some(option) = match_long_option(token, flag, &AUDIT_OPTIONS)? else {
            extras.push(token.clone());
            continue;
        };
        match option {
            "--help" => return Ok(AuditParsed::Help),
            "--db" => db = Some(take_value(option, inline, &mut iter)?),
            "--logs-root" => logs_root = Some(take_value(option, inline, &mut iter)?),
            "--json" => {
                reject_inline(option, inline)?;
                json = true;
            }
            "--follow" => {
                reject_inline(option, inline)?;
                follow = true;
            }
            "--poll-interval" => {
                let value = take_value(option, inline, &mut iter)?;
                let seconds = parse_float_arg(option, &value)?;
                poll_interval =
                    Duration::try_from_secs_f64(seconds.max(0.0)).unwrap_or(DEFAULT_POLL_INTERVAL);
            }
            "--redact" => {
                reject_inline(option, inline)?;
                redact = true;
            }
            "--redact-policy" => redact_policy = Some(take_value(option, inline, &mut iter)?),
            "--raw" => {
                reject_inline(option, inline)?;
                raw = true;
            }
            "--dry-run" => {
                reject_inline(option, inline)?;
                dry_run = true;
            }
            "--redact-salt" => redact_salt = Some(take_value(option, inline, &mut iter)?),
            other => extras.push(other.to_owned()),
        }
    }
    let Some(run_id) = run_id else {
        return Err("the following arguments are required: run_id".to_owned());
    };
    if !extras.is_empty() {
        return Err(format!("unrecognized arguments: {}", extras.join(" ")));
    }
    let mut args = AuditArgs::new(run_id);
    args.json = json;
    args.follow = follow;
    args.poll_interval = poll_interval;
    args.redact = redact;
    args.redact_policy = redact_policy;
    args.raw = raw;
    args.dry_run = dry_run;
    args.redact_salt = redact_salt;
    Ok(AuditParsed::Command(AuditCommand {
        args,
        db,
        logs_root,
    }))
}

fn arm_audit_interrupt(flag: StopFlag) {
    let _ = std::thread::Builder::new()
        .name("audit-interrupt".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    flag.set();
                }
            });
        });
}

pub fn audit_main(argv: &[String], out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    audit_main_in(argv, DEFAULT_PARTITION, out, err)
}

pub fn audit_main_in(
    argv: &[String],
    partition: &str,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let command = match parse_audit_args(argv) {
        Ok(AuditParsed::Command(command)) => command,
        Ok(AuditParsed::Help) => {
            let _ = out.write_all(AUDIT_HELP.as_bytes());
            return 0;
        }
        Err(message) => {
            let _ = writeln!(err, "{AUDIT_USAGE}{AUDIT_PROG}: error: {message}");
            return 2;
        }
    };
    let mut args = command.args;
    if let Some(message) = validate_flag_combinations(&args) {
        let _ = writeln!(err, "error: {message}");
        return 2;
    }
    if !args.raw
        && let Err(AuditPolicyError(message)) = resolve_policy(&args)
    {
        let _ = writeln!(err, "error: {message}");
        return 2;
    }
    let db_path = resolve_audit_db_path(command.db.as_deref());
    if !db_path.exists() {
        let _ = writeln!(
            err,
            "error: no store at {} (pass --db or set $FLYWHEEL_DB)",
            python_path_str(&db_path)
        );
        return 2;
    }
    let store = match SqliteStore::open_partition(&db_path, partition) {
        Ok(store) => store,
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
            return 1;
        }
    };
    let logs_root = command
        .logs_root
        .map_or_else(|| logs_root_for_db(&db_path), PathBuf::from);
    if args.follow {
        let flag = StopFlag::new();
        arm_audit_interrupt(flag.clone());
        args.interrupt = Some(flag);
    }
    match run_audit(&args, &store, &logs_root, out, err) {
        Ok(code) => code,
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
            1
        }
    }
}

pub fn archive_runner() -> ArchiveRunner {
    Arc::new(
        |request: ArchiveRequest<'_>, sink: &mut dyn Write| -> Result<Vec<PathBuf>, String> {
            let lines: Arc<Mutex<Vec<String>>> = Arc::default();
            let collector = Arc::clone(&lines);
            let logger: Logger = Arc::new(move |message: &str| {
                collector
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(message.to_owned());
            });
            let options = ArchiveOptions {
                repo_root: Some(&request.repo_root),
                log: Some(&logger),
                phase_verify: request.phase_verify.as_deref(),
                landing_base: Some(&request.landing_base),
                claims: Some(request.claims.as_ref()),
                ..ArchiveOptions::default()
            };
            let result = archive_completed_phases(&request.tasks_dir, &request.store, &options)
                .map_err(|failure| failure.to_string());
            for line in lines
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .drain(..)
            {
                let _ = writeln!(sink, "{line}");
            }
            result
        },
    )
}

pub fn orchestrate_runner() -> OrchestrateRunner {
    Arc::new(
        |request: OrchestrateRequest<'_>, _out: &mut dyn Write, err: &mut dyn Write| -> i32 {
            run_orchestrate_pass(request, err)
        },
    )
}

fn clamp_u32(value: i64) -> u32 {
    u32::try_from(value.max(0)).unwrap_or(u32::MAX)
}

fn run_orchestrate_pass(request: OrchestrateRequest<'_>, err: &mut dyn Write) -> i32 {
    let repo_root = match daemon::repo_root() {
        Ok(root) => root,
        Err(failure) => {
            let _ = writeln!(err, "{failure}");
            return 1;
        }
    };
    let log = make_logger("[orchestrate]");
    let policy: Option<Arc<WorkPolicy>> = request.policy.cloned().map(Arc::new);
    let phase_base = match resolve_landing_base(&repo_root, policy.as_deref(), Some(&log)) {
        Ok(base) => base,
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
            return 2;
        }
    };
    let args = request.args;
    let model = resolve_model(args.model.as_deref(), policy.as_deref());
    let Some(tasks_dir) =
        resolve_tasks_dir_for_worker(args.common.tasks_dir.as_deref(), policy.as_deref())
    else {
        let _ = writeln!(
            err,
            "error: orchestrate needs --tasks-dir outside a git repo"
        );
        return 2;
    };
    let db_path = request.db_path.clone();
    let worktrees_dir = request.sandbox_root.clone();
    let db_parent = db_path
        .parent()
        .map_or_else(|| PathBuf::from("."), std::path::Path::to_path_buf);
    let lock_path =
        flywheel_orchestrator::workflow::resolve_merge_lock_path(policy.as_deref(), &db_path);
    if let Err(failure) =
        std::fs::create_dir_all(&worktrees_dir).and_then(|()| std::fs::create_dir_all(&db_parent))
    {
        let _ = writeln!(err, "error: {failure}");
        return 1;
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
            let _ = writeln!(err, "error: store error: {failure}");
            return 1;
        }
    };
    let held_out_source = build_held_out_source(policy.as_deref(), &repo_root).map(Arc::new);
    if let Some(source) = &held_out_source {
        if let Err(failure) = source.check_root() {
            let _ = writeln!(err, "error: held-out gate unusable: {failure}");
            return 1;
        }
        log(&format!(
            "held-out gate active root={}",
            source.root.display()
        ));
    }
    let held_out: Option<Arc<dyn HeldOutGraderSource>> =
        held_out_source.map(|source| source as Arc<dyn HeldOutGraderSource>);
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
    .with_resolve_conflict(make_agents_resolve_conflict(
        policy
            .as_deref()
            .and_then(|p| p.agent_id.as_deref())
            .unwrap_or(DEFAULT_AGENT_ID),
        None,
        None,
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
    let strategy_name = strategy_name_for(policy.as_deref()).to_owned();
    let submitter = match worker_registry().build(&strategy_name, &build_request) {
        Ok(strategy) => strategy,
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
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
            let _ = writeln!(err, "error: {failure}");
            return 2;
        }
    };
    let layout = LandingLayout {
        repo_root,
        lock_path,
        phase_base,
        log: Arc::clone(&log),
    };
    let _orphan_reap = spawn_container_orphan_reap(Arc::clone(&log));
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => Arc::new(runtime),
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
            return 1;
        }
    };
    let shutdown = ShutdownSignal::new();
    arm_signals(
        &runtime,
        StopFlag::new(),
        shutdown.clone(),
        Arc::clone(&log),
    );

    let mut pass = RunOnceRequest::new(run_strategy, layout, tasks_dir, db_path, worktrees_dir);
    pass.model = model;
    pass.max_turns = clamp_u32(args.max_turns);
    pass.max_retries = clamp_u32(args.max_retries);
    pass.worker_id = args.worker_id.clone();
    pass.lease_seconds = args.lease_seconds;
    pass.reconcile_seconds = Some(args.reconcile_seconds).filter(|s| *s != 0.0);
    pass.policy = policy;
    pass.held_out_source = held_out;
    pass.shutdown = Some(shutdown);
    pass.runtime = Some(runtime);
    match run_once(pass) {
        Ok(report) => print_orchestrate_report(&report, err),
        Err(RunOnceError::Interrupted(report)) => {
            print_orchestrate_report(&report, err);
            130
        }
        Err(failure) => {
            let _ = writeln!(err, "error: {failure}");
            1
        }
    }
}

pub fn print_orchestrate_report(report: &OrchestratorReport, err: &mut dyn Write) -> i32 {
    for run_id in &report.recovered {
        let _ = writeln!(err, "[orchestrate] recovered: {run_id}");
    }
    for record in &report.runs {
        let _ = writeln!(
            err,
            "[orchestrate] {:<6} {} -> {}  ({})",
            record.mode.as_str(),
            record.task_id,
            record.status.as_str(),
            record.run_id
        );
    }
    if report.runs.iter().all(|r| r.status == Status::Done) {
        0
    } else {
        1
    }
}

pub fn supervision_policy() -> Option<SupervisionPolicy> {
    SupervisionBudget::new(DEFAULT_MAX_RESPAWNS, DEFAULT_WINDOW_SECONDS)
        .ok()
        .map(SupervisionPolicy::new)
}

pub struct ConsoleDaemons {
    worker: Mutex<WorkerSupervisor>,
    autopilot: Mutex<AutopilotSupervisor>,
}

impl std::fmt::Debug for ConsoleDaemons {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsoleDaemons").finish_non_exhaustive()
    }
}

impl ConsoleDaemons {
    pub fn new(spec: &DaemonSpawnSpec) -> Self {
        let worker = WorkerSupervisor::new(&spec.db_path)
            .with_partition(spec.partition.clone())
            .with_tasks_dir(spec.tasks_dir.clone())
            .with_model(spec.model.clone());
        let worker = match supervision_policy() {
            Some(policy) => worker.with_policy(policy),
            None => worker,
        };
        let autopilot = AutopilotSupervisor::new()
            .with_tasks_dir(spec.tasks_dir.clone())
            .with_model(spec.model.clone());
        let autopilot = match supervision_policy() {
            Some(policy) => autopilot.with_policy(policy),
            None => autopilot,
        };
        let (worker, autopilot) = match &spec.project {
            Some(project) => (
                worker.with_log_dir(project.worker_logs()),
                autopilot.with_log_dir(project.autopilot_logs()),
            ),
            None => {
                let logs = spec
                    .db_path
                    .parent()
                    .map_or_else(|| PathBuf::from("logs"), |dir| dir.join("logs"));
                (
                    worker.with_log_dir(logs.join("worker")),
                    autopilot.with_log_dir(logs.join("autopilot")),
                )
            }
        };
        Self::with_supervisors(worker, autopilot)
    }

    pub fn with_supervisors(worker: WorkerSupervisor, autopilot: AutopilotSupervisor) -> Self {
        Self {
            worker: Mutex::new(worker),
            autopilot: Mutex::new(autopilot),
        }
    }

    fn worker(&self) -> std::sync::MutexGuard<'_, WorkerSupervisor> {
        self.worker.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn autopilot(&self) -> std::sync::MutexGuard<'_, AutopilotSupervisor> {
        self.autopilot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

impl DaemonControl for ConsoleDaemons {
    fn status(&self, name: &str) -> Result<DaemonStatus, DaemonError> {
        match name {
            DAEMON_WORKER => self.worker().status().map_err(DaemonError::Supervisor),
            DAEMON_AUTOPILOT => Ok(self.autopilot().status()),
            other => Err(DaemonError::Unknown(other.to_owned())),
        }
    }

    fn start(&mut self, name: &str) -> Result<DaemonStatus, DaemonError> {
        match name {
            DAEMON_WORKER => self.worker().start().map_err(DaemonError::Supervisor),
            DAEMON_AUTOPILOT => Ok(self.autopilot().start()),
            other => Err(DaemonError::Unknown(other.to_owned())),
        }
    }

    fn stop(&mut self, name: &str) -> Result<bool, DaemonError> {
        match name {
            DAEMON_WORKER => Ok(self.worker().stop(DEFAULT_STOP_TIMEOUT)),
            DAEMON_AUTOPILOT => Ok(self.autopilot().stop(DEFAULT_STOP_TIMEOUT)),
            other => Err(DaemonError::Unknown(other.to_owned())),
        }
    }

    fn detach(&mut self, name: &str) {
        match name {
            DAEMON_WORKER => self.worker().detach(),
            DAEMON_AUTOPILOT => self.autopilot().detach(),
            _ => {}
        }
    }

    fn death_reason(&self, name: &str) -> Option<String> {
        match name {
            DAEMON_WORKER => self.worker().death_reason(),
            DAEMON_AUTOPILOT => self.autopilot().death_reason(),
            _ => None,
        }
    }
}

pub fn daemon_factory() -> DaemonFactory {
    Box::new(|spec: &DaemonSpawnSpec| Box::new(ConsoleDaemons::new(spec)) as Box<dyn DaemonControl>)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::DaemonState;
    use crate::worker_supervisor::test_support::sleep_argv;
    use chrono::Utc;
    use flywheel_core::lifecycle::{Attempt, Lifecycle, Outcome};
    use flywheel_core::store::{AttemptStore, ControlCommandStore, LifecycleStore};
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

    fn run(parts: &[&str], bindings: &ShellBindings) -> (i32, String, String) {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = route(&argv(parts), bindings, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    fn unbound() -> ShellBindings {
        ShellBindings::default()
    }

    fn fresh_store(path: &Path) {
        SqliteStore::open(path).unwrap();
    }

    fn seed(db: &Path, task_id: &str, run_id: &str, statuses: &[Status]) {
        let store = SqliteStore::open(db).unwrap();
        let now = Utc::now();
        let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
        for status in statuses {
            lc.transition_to(*status, "", Some(now)).unwrap();
        }
        store.create_lifecycle(&lc).unwrap();
    }

    fn seed_running(db: &Path, task_id: &str) -> String {
        let run_id = format!("run-{task_id}-running");
        seed(db, task_id, &run_id, &[Status::Ready, Status::Running]);
        run_id
    }

    fn seed_awaiting(db: &Path, task_id: &str) -> String {
        let run_id = format!("run-{task_id}-awaiting");
        let store = SqliteStore::open(db).unwrap();
        let now = Utc::now();
        let mut lc = Lifecycle::new(task_id).with_run_id(&run_id);
        for status in [
            Status::Ready,
            Status::Running,
            Status::Validating,
            Status::AwaitingApproval,
        ] {
            lc.transition_to(status, "", Some(now)).unwrap();
        }
        lc.awaiting_manual_ordinal = Some(1);
        store.create_lifecycle(&lc).unwrap();
        let mut attempt = Attempt::new(1, now, &run_id);
        attempt.outcome = Some(Outcome::Succeeded);
        store.save_attempt(&run_id, &attempt, None).unwrap();
        run_id
    }

    fn claimed(db: &Path, run_id: &str) -> Vec<(String, serde_json::Value)> {
        let store = SqliteStore::open(db).unwrap();
        store
            .claim_commands(run_id, Utc::now())
            .unwrap()
            .into_iter()
            .map(|c| (c.kind, serde_json::Value::Object(c.payload)))
            .collect()
    }

    #[test]
    fn reland_is_listed_and_routes_help_and_usage() {
        assert!(USAGE.contains("\n  reland TASK_ID"));
        let (code, out, err) = run(&["reland", "--help"], &unbound());
        assert_eq!(code, 0, "{err}");
        assert!(out.contains("fw reland TASK_ID [--db PATH]"), "{out}");
        let (code, out, err) = run(&["reland"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert!(err.contains("TASK_ID"), "{err}");
        let (code, _out, _err) = run(&["reland", "a", "b"], &unbound());
        assert_eq!(code, 2);
    }

    #[test]
    fn land_is_listed_and_routes_help_and_usage() {
        assert!(USAGE.contains("\n  land BRANCH"));
        let (code, out, err) = run(&["land", "--help"], &unbound());
        assert_eq!(code, 0, "{err}");
        assert!(
            out.contains("fw land BRANCH --task ID [--db PATH]"),
            "{out}"
        );
        let (code, out, err) = run(&["land", "b"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert!(err.contains("--task"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn help_prints_the_verb_list_and_exits_zero() {
        let (code, out, err) = run(&["--help"], &unbound());
        assert_eq!(code, 0);
        assert_eq!(out, USAGE);
        assert_eq!(err, "");
        for verb in [
            "init",
            "worker",
            "autopilot",
            "triage",
            "status",
            "live",
            "history",
            "show",
            "say",
            "interrupt",
            "approve",
            "reject",
            "archive",
            "recover",
            "resolve",
            "recheck-blocked",
            "validate",
            "audit",
            "docs",
            "hub",
            "self-update",
        ] {
            assert!(out.contains(&format!("\n  {verb}")), "verb {verb} missing");
        }
        assert_eq!(run(&["-h"], &unbound()).0, 0);
    }

    #[cfg(unix)]
    #[test]
    fn self_update_routes_help_and_refuses_unknown_flags() {
        let (code, out, err) = run(&["self-update", "--help"], &unbound());
        assert_eq!(code, 0, "{err}");
        assert_eq!(out, crate::self_update::SELF_UPDATE_USAGE);
        let (code, out, err) = run(&["self-update", "--no-such-flag"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert!(
            err.contains("unrecognized argument: --no-such-flag"),
            "{err}"
        );
    }

    #[test]
    fn version_prints_the_crate_version_and_exits_zero() {
        for flag in ["--version", "-V"] {
            let (code, out, err) = run(&[flag], &unbound());
            assert_eq!(code, 0, "{flag}");
            assert_eq!(out, format!("fw {}\n", env!("CARGO_PKG_VERSION")), "{flag}");
            assert_eq!(err, "");
        }
    }

    #[test]
    fn hub_verb_routes_to_the_hub_cli() {
        let (code, out, _) = run(&["hub", "--help"], &unbound());
        assert_eq!(code, 0);
        assert!(out.contains("serve") && out.contains("token"), "{out}");
        let tmp = TempDir::new().unwrap();
        let state = tmp.path().join("hub");
        let (code, out, err) = run(
            &["hub", "token", "--state-dir", state.to_str().unwrap()],
            &unbound(),
        );
        assert_eq!(code, 0, "{err}");
        assert_eq!(out.trim().len(), 64);
        assert_eq!(run(&["hub", "nope"], &unbound()).0, 2);
    }

    #[test]
    fn unknown_verb_exits_two_pointing_at_help() {
        let (code, out, err) = run(&["does-not-exist"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert_eq!(
            err,
            "fw: unknown command: does-not-exist\n  see 'fw --help' for the verb list\n"
        );
    }

    #[test]
    fn run_with_strips_the_program_name() {
        assert_eq!(run_with(argv(&["fw", "--help"]), unbound()), 0);
        assert_eq!(run_with(argv(&["flywheel", "nope"]), unbound()), 2);
        assert_eq!(
            run_with(argv(&["fw", "docs", "no-such-topic"]), unbound()),
            2
        );
    }

    #[test]
    fn json_flag_emits_a_snapshot_without_the_supervisors() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        seed_running(&db, "beta");
        let tasks = tmp.path().join("tasks");
        std::fs::create_dir_all(tasks.join("active")).unwrap();
        let (code, _out, err) = run(
            &[
                "--json",
                "--db",
                db.to_str().unwrap(),
                "--tasks-dir",
                tasks.to_str().unwrap(),
            ],
            &unbound(),
        );
        assert_eq!(code, 0, "stderr: {err}");
    }

    #[test]
    fn worker_is_unavailable_when_unbound_and_delegates_when_bound() {
        let (code, _out, err) = run(&["worker", "--once"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(err, "error: worker is not available in this build\n");
        assert_eq!(run(&["worker", "--help"], &default_bindings()).0, 0);
    }

    #[test]
    fn default_bindings_bind_both_seams() {
        let bindings = default_bindings();
        assert!(bindings.worker.is_some());
        assert!(bindings.orchestrate.is_some());
        let verbs = bindings.verbs();
        assert!(verbs.orchestrate.is_some());
        assert!(verbs.archive.is_some());
        assert_eq!(
            format!("{bindings:?}"),
            "ShellBindings { worker: true, orchestrate: true }"
        );
    }

    #[test]
    fn hidden_plumbing_verbs_route_but_stay_out_of_usage() {
        for verb in ["next", "orchestrate", "workflow"] {
            assert!(!USAGE.contains(&format!("\n  {verb}")), "{verb} leaked");
        }
        assert_eq!(run(&["next", "--help"], &unbound()).0, 0);
        assert_eq!(run(&["orchestrate", "--help"], &unbound()).0, 0);
        assert_eq!(run(&["workflow", "--help"], &unbound()).0, 0);
        for sub in ["run", "is-done", "set-model", "steer"] {
            assert_eq!(run(&["workflow", sub, "--help"], &unbound()).0, 0, "{sub}");
        }
        assert_eq!(run(&["workflow"], &unbound()).0, 2);

        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let tasks = tmp.path().join("tasks");
        fs::create_dir_all(tasks.join("active")).unwrap();
        fresh_store(&db);
        let db_str = db.to_str().unwrap();
        assert_eq!(
            run(
                &[
                    "next",
                    "--db",
                    db_str,
                    "--tasks-dir",
                    tasks.to_str().unwrap()
                ],
                &unbound()
            )
            .0,
            1,
            "an empty queue has no next task"
        );
        let run_id = seed_running(&db, "gamma");
        assert_eq!(
            run(
                &["workflow", "set-model", "--db", db_str, &run_id, "claude-x"],
                &unbound()
            )
            .0,
            0
        );
        assert_eq!(
            claimed(&db, &run_id),
            vec![(
                "set_model".to_owned(),
                serde_json::json!({"model": "claude-x"})
            )]
        );
        let task_file = tmp.path().join("t.json");
        fs::write(
            &task_file,
            r#"{"id": "never-run", "goal": "g", "graders": [{"type": "command", "run": "true"}]}"#,
        )
        .unwrap();
        assert_eq!(
            run(
                &[
                    "workflow",
                    "is-done",
                    "--db",
                    db_str,
                    task_file.to_str().unwrap()
                ],
                &unbound()
            )
            .0,
            1
        );
    }

    #[test]
    fn orchestrate_reports_unavailable_when_unbound() {
        let (code, _out, _err) = run(&["orchestrate"], &unbound());
        assert_eq!(code, 2);
    }

    #[test]
    fn status_live_history_and_show_delegate_to_the_orchestrator() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let tasks = tmp.path().join("tasks");
        fs::create_dir_all(tasks.join("active")).unwrap();
        fresh_store(&db);
        let db = db.to_str().unwrap();
        let tasks = tasks.to_str().unwrap();
        assert_eq!(
            run(
                &["status", "--json", "--db", db, "--tasks-dir", tasks],
                &unbound()
            )
            .0,
            0
        );
        assert_eq!(run(&["live", "--db", db], &unbound()).0, 0);
        assert_eq!(
            run(&["history", "--db", db, "--tasks-dir", tasks], &unbound()).0,
            0
        );
        assert_eq!(
            run(
                &["show", "nope", "--db", db, "--tasks-dir", tasks],
                &unbound()
            )
            .0,
            1
        );
        assert_eq!(run(&["status", "--help"], &unbound()).0, 0);
    }

    #[test]
    fn interrupt_enqueues_kind_interrupt() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let run_id = seed_running(&db, "task-i");
        assert_eq!(
            run(
                &["interrupt", &run_id, "--db", db.to_str().unwrap()],
                &unbound()
            )
            .0,
            0
        );
        let rows = claimed(&db, &run_id);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "interrupt");
    }

    #[test]
    fn say_aliases_to_steer_and_persists_the_text() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let run_id = seed_running(&db, "task-s");
        let message = "double-check the rubric finding";
        assert_eq!(
            run(
                &["say", &run_id, message, "--db", db.to_str().unwrap()],
                &unbound()
            )
            .0,
            0
        );
        let rows = claimed(&db, &run_id);
        assert_eq!(rows, vec![("say".to_owned(), json!({"text": message}))]);
    }

    #[test]
    fn approve_and_reject_refuse_a_run_still_validating() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let run_id = "run-task-v-validating";
        seed(
            &db,
            "task-v",
            run_id,
            &[Status::Ready, Status::Running, Status::Validating],
        );
        let db_arg = db.to_str().unwrap();
        for verb in [
            &["approve", run_id, "--db", db_arg][..],
            &["reject", run_id, "--feedback", "no", "--db", db_arg][..],
        ] {
            assert_eq!(run(verb, &unbound()).0, 1, "{verb:?}");
        }
        assert!(claimed(&db, run_id).is_empty());
    }

    #[test]
    fn approve_and_reject_enqueue_against_a_parked_gate() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let approve_run = seed_awaiting(&db, "task-a");
        assert_eq!(
            run(
                &["approve", &approve_run, "--db", db.to_str().unwrap()],
                &unbound()
            )
            .0,
            0
        );
        assert_eq!(claimed(&db, &approve_run)[0].0, "approve");

        let reject_run = seed_awaiting(&db, "task-r");
        let feedback = "rollback strategy is missing";
        assert_eq!(
            run(
                &[
                    "reject",
                    &reject_run,
                    "--feedback",
                    feedback,
                    "--db",
                    db.to_str().unwrap()
                ],
                &unbound()
            )
            .0,
            0
        );
        assert_eq!(
            claimed(&db, &reject_run),
            vec![(
                "reject".to_owned(),
                json!({"feedback": feedback, "awaiting_ordinal": 1, "attempt_number": 1})
            )]
        );
        assert_eq!(run(&["approve", "--help"], &unbound()).0, 0);
    }

    #[test]
    fn a_gate_pinned_decision_is_refused_once_that_gate_has_resolved() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        let db_arg = db.to_str().unwrap();
        let run_id = seed_awaiting(&db, "task-g");
        let approve_gate_1 = ["approve", &run_id, "--gate", "1", "--db", db_arg];
        assert_eq!(run(&approve_gate_1, &unbound()).0, 0);
        let bound_1 = json!({"awaiting_ordinal": 1, "attempt_number": 1});
        assert_eq!(claimed(&db, &run_id), vec![("approve".to_owned(), bound_1)]);

        let store = SqliteStore::open(&db).unwrap();
        let mut lc = store.load_lifecycle(&run_id).unwrap().unwrap();
        let version = lc.version;
        lc.awaiting_manual_ordinal = Some(2);
        store.update_lifecycle(&lc, version).unwrap();
        drop(store);

        assert_eq!(run(&approve_gate_1, &unbound()).0, 1);
        let reject_stale = [
            "reject",
            &run_id,
            "--gate",
            "2",
            "--attempt",
            "7",
            "--db",
            db_arg,
        ];
        assert_eq!(run(&reject_stale, &unbound()).0, 1);
        assert!(claimed(&db, &run_id).is_empty());

        let approve_gate_2 = [
            "approve",
            &run_id,
            "--gate",
            "2",
            "--attempt",
            "1",
            "--db",
            db_arg,
        ];
        assert_eq!(run(&approve_gate_2, &unbound()).0, 0);
        assert_eq!(
            claimed(&db, &run_id),
            vec![(
                "approve".to_owned(),
                json!({"awaiting_ordinal": 2, "attempt_number": 1})
            )]
        );
        let bad = ["approve", &run_id, "--gate", "two", "--db", db_arg];
        assert_eq!(run(&bad, &unbound()).0, 2);
    }

    #[test]
    fn audit_unknown_run_exits_zero_with_a_stderr_notice() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("db.sqlite");
        fresh_store(&db);
        let (code, out, err) = run(
            &["audit", "run-ghost", "--db", db.to_str().unwrap()],
            &unbound(),
        );
        assert_eq!(code, 0);
        assert_eq!(out, "");
        assert_eq!(err, "no records for run_id run-ghost\n");
    }

    #[test]
    fn audit_help_and_argparse_errors_are_byte_identical() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        assert_eq!(audit_main(&argv(&["--help"]), &mut out, &mut err), 0);
        assert_eq!(String::from_utf8(out).unwrap(), AUDIT_HELP);
        assert!(err.is_empty());
        assert_eq!(
            audit_main(&argv(&["run-1", "-h"]), &mut Vec::new(), &mut Vec::new()),
            0
        );

        let error = |parts: &[&str]| -> String {
            let mut out = Vec::new();
            let mut err = Vec::new();
            assert_eq!(audit_main(&argv(parts), &mut out, &mut err), 2);
            assert!(out.is_empty());
            String::from_utf8(err).unwrap()
        };
        let expect = |message: &str| format!("{AUDIT_USAGE}{AUDIT_PROG}: error: {message}\n");
        assert_eq!(
            error(&[]),
            expect("the following arguments are required: run_id")
        );
        assert_eq!(
            error(&["-x"]),
            expect("the following arguments are required: run_id")
        );
        assert_eq!(
            error(&["run-1", "--bogus"]),
            expect("unrecognized arguments: --bogus")
        );
        assert_eq!(
            error(&["run-1", "extra"]),
            expect("unrecognized arguments: extra")
        );
        assert_eq!(
            error(&["run-1", "--poll-interval", "abc"]),
            expect("argument --poll-interval: invalid float value: 'abc'")
        );
        assert_eq!(
            error(&["run-1", "--db"]),
            expect("argument --db: expected one argument")
        );
        assert_eq!(
            error(&["run-1", "--redact-salt"]),
            expect("argument --redact-salt: expected one argument")
        );
        assert_eq!(
            error(&["run-1", "--json=1"]),
            expect("argument --json: ignored explicit argument '1'")
        );
        assert_eq!(
            error(&["run-1", "--re"]),
            expect("ambiguous option: --re could match --redact, --redact-policy, --redact-salt")
        );
        assert_eq!(
            error(&["run-1", "--raw", "--dry-run"]),
            "error: --raw cannot be combined with --dry-run (redaction is either fully off or \
             fully on)\n"
        );
        assert_eq!(
            error(&["run-1", "--redact-pol", "x", "--js"]),
            "error: unknown built-in policy 'x'; expected one of ['default', 'strict'] or a \
             registered custom policy\n"
        );
        assert!(AUDIT_HELP.starts_with("usage: flywheel audit [-h]"));
    }

    #[test]
    fn audit_parser_accepts_abbreviations_inline_values_and_dashdash() {
        let parsed = parse_audit_args(&argv(&[
            "--js",
            "--poll-interval=1.5",
            "--follow",
            "--db=/tmp/x.sqlite",
            "--logs-root",
            "/tmp/logs",
            "--redact-policy",
            "strict",
            "--redact-salt=pepper",
            "--",
            "-run-1",
        ]))
        .unwrap();
        let AuditParsed::Command(command) = parsed else {
            panic!("expected a command");
        };
        assert_eq!(command.args.run_id, "-run-1");
        assert!(command.args.json);
        assert!(command.args.follow);
        assert_eq!(command.args.poll_interval, Duration::from_millis(1500));
        assert_eq!(command.db.as_deref(), Some("/tmp/x.sqlite"));
        assert_eq!(command.logs_root.as_deref(), Some("/tmp/logs"));
        assert_eq!(command.args.redact_policy.as_deref(), Some("strict"));
        assert_eq!(command.args.redact_salt.as_deref(), Some("pepper"));
        assert!(!command.args.raw && !command.args.dry_run && !command.args.redact);

        let AuditParsed::Command(negative) =
            parse_audit_args(&argv(&["-1", "--poll-interval", "-2"])).unwrap()
        else {
            panic!("expected a command");
        };
        assert_eq!(negative.args.run_id, "-1");
        assert_eq!(negative.args.poll_interval, Duration::ZERO);
    }

    #[test]
    fn audit_with_an_explicit_missing_db_exits_two_without_touching_the_policy() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("nope").join("db.sqlite");
        let (code, _out, err) = run(
            &["audit", "run-1", "--db", missing.to_str().unwrap()],
            &unbound(),
        );
        assert_eq!(code, 2);
        assert_eq!(
            err,
            format!(
                "error: no store at {} (pass --db or set $FLYWHEEL_DB)\n",
                missing.display()
            )
        );
        assert!(!missing.exists());
        assert_eq!(run(&["audit", "--help"], &unbound()).0, 0);
    }

    #[test]
    fn autopilot_and_triage_forward_help_to_their_parsers() {
        assert_eq!(run(&["autopilot", "--help"], &unbound()).0, 0);
        assert_eq!(run(&["triage", "--help"], &unbound()).0, 0);
        assert_eq!(run(&["autopilot-supervised", "--help"], &unbound()).0, 0);
    }

    #[test]
    fn docs_lists_topics_and_rejects_an_unknown_one() {
        let (code, out, err) = run(&["docs"], &unbound());
        assert_eq!(code, 0);
        assert!(!out.is_empty());
        assert_eq!(err, "");
        let (code, out, err) = run(&["docs", "no-such-topic"], &unbound());
        assert_eq!(code, 2);
        assert_eq!(out, "");
        assert!(err.contains("no-such-topic"));
    }

    fn console(tmp: &TempDir) -> ConsoleDaemons {
        let worker = WorkerSupervisor::new(tmp.path().join("absent.sqlite"))
            .with_log_dir(tmp.path().join("worker"))
            .with_spawn_argv(sleep_argv(60));
        let autopilot = AutopilotSupervisor::new()
            .with_log_dir(tmp.path().join("autopilot"))
            .with_spawn_argv(sleep_argv(60));
        ConsoleDaemons::with_supervisors(worker, autopilot)
    }

    #[test]
    fn console_daemons_route_by_name_and_reject_unknown_names() {
        let tmp = TempDir::new().unwrap();
        let mut control = console(&tmp);
        assert_eq!(
            control.status("other"),
            Err(DaemonError::Unknown("other".to_owned()))
        );
        assert_eq!(
            control.start("other"),
            Err(DaemonError::Unknown("other".to_owned()))
        );
        assert_eq!(
            control.stop("other"),
            Err(DaemonError::Unknown("other".to_owned()))
        );
        assert_eq!(control.death_reason("other"), None);
        control.detach("other");

        assert_eq!(
            control.status(DAEMON_WORKER).unwrap().state,
            DaemonState::None
        );
        assert_eq!(
            control.status(DAEMON_AUTOPILOT).unwrap().state,
            DaemonState::None
        );
        assert_eq!(control.stop(DAEMON_WORKER), Ok(false));
        assert_eq!(control.stop(DAEMON_AUTOPILOT), Ok(false));
    }

    #[test]
    fn console_daemons_supervise_both_children_independently() {
        let tmp = TempDir::new().unwrap();
        let mut control = console(&tmp);
        let worker = control.start(DAEMON_WORKER).unwrap();
        assert_eq!(worker.state, DaemonState::Supervised);
        assert_eq!(
            control.status(DAEMON_AUTOPILOT).unwrap().state,
            DaemonState::None,
            "starting the worker never touches autopilot"
        );
        let autopilot = control.start(DAEMON_AUTOPILOT).unwrap();
        assert_eq!(autopilot.state, DaemonState::Supervised);
        assert_ne!(worker.pid, autopilot.pid);

        assert_eq!(control.stop(DAEMON_AUTOPILOT), Ok(true));
        assert_eq!(
            control.status(DAEMON_WORKER).unwrap().state,
            DaemonState::Supervised,
            "stopping autopilot never touches the worker"
        );
        assert_eq!(
            control.status(DAEMON_AUTOPILOT).unwrap().state,
            DaemonState::Dead
        );
        assert_eq!(
            control.death_reason(DAEMON_AUTOPILOT).as_deref(),
            Some("exit=-15")
        );
        assert_eq!(control.stop(DAEMON_WORKER), Ok(true));
        assert_eq!(
            control.death_reason(DAEMON_WORKER).as_deref(),
            Some("exit=-15")
        );
        control.detach(DAEMON_WORKER);
        assert_eq!(
            control.status(DAEMON_WORKER).unwrap().state,
            DaemonState::None
        );
    }

    #[test]
    fn production_factory_builds_supervisors_for_the_spec() {
        let tmp = TempDir::new().unwrap();
        let spec = DaemonSpawnSpec {
            project: None,
            db_path: tmp.path().join("db.sqlite"),
            partition: DEFAULT_PARTITION.to_owned(),
            tasks_dir: Some(tmp.path().join("tasks")),
            model: Some("claude-opus-4".to_owned()),
            auto_start_worker: false,
        };
        let control = daemon_factory()(&spec);
        assert_eq!(
            control.status(DAEMON_WORKER).unwrap().state,
            DaemonState::None
        );
        assert_eq!(
            control.status(DAEMON_AUTOPILOT).unwrap().state,
            DaemonState::None
        );
        assert!(supervision_policy().is_some());
    }

    #[test]
    fn orchestrate_report_prints_the_pinned_lines_and_exit_code() {
        use flywheel_orchestrator::orchestrate::{RunMode, RunRecord};
        let report = OrchestratorReport {
            worker_id: "w".to_owned(),
            recovered: vec!["run-old".to_owned()],
            runs: vec![
                RunRecord {
                    task_id: "alpha".to_owned(),
                    run_id: "run-a".to_owned(),
                    status: Status::Done,
                    mode: RunMode::Fresh,
                    worker_id: "w".to_owned(),
                    gate: None,
                    gate_reason: String::new(),
                },
                RunRecord {
                    task_id: "beta".to_owned(),
                    run_id: "run-b".to_owned(),
                    status: Status::Failed,
                    mode: RunMode::Resume,
                    worker_id: "w".to_owned(),
                    gate: None,
                    gate_reason: String::new(),
                },
            ],
        };
        let mut err = Vec::new();
        assert_eq!(print_orchestrate_report(&report, &mut err), 1);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "[orchestrate] recovered: run-old\n[orchestrate] fresh  alpha -> done  (run-a)\n\
             [orchestrate] resume beta -> failed  (run-b)\n"
        );
        let done_only = OrchestratorReport {
            runs: vec![report.runs[0].clone()],
            ..report
        };
        assert_eq!(print_orchestrate_report(&done_only, &mut Vec::new()), 0);
    }
}
