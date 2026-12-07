mod drive;
mod heartbeat;
mod land;
mod prereqs;
mod primitives;
mod redrive;
mod reland;
mod run_task;
mod scope;
mod sweep;
#[cfg(test)]
mod tests;

pub use drive::{ProgressProbeFactory, final_grader_receipts};
pub use heartbeat::ClaimHeartbeat;
pub use land::{LandOutcome, land};
pub use prereqs::{
    DEFAULT_MAX_RETRIES, DEFAULT_MAX_TURNS, LandingRecordError, LatestLifecycleRow,
    STRANDED_STATUSES, UnlandedPrerequisite, latest_lifecycle_row, reachability_held_prerequisites,
    resolved_since_latest_park, stranded_run_ids, unlanded_prerequisite,
    unlanded_prerequisite_holds, unlanded_prerequisites_of,
};
pub use primitives::{
    AttemptBudgetPrimitives, SandboxLimitPrimitives, attempt_budget_primitives,
    checkpoint_nudge_seconds, harness_config_from_policy, sandbox_agent_primitives,
    sandbox_limit_primitives,
};
pub use redrive::{
    DEFAULT_ESCALATION_BOUND, DEFAULT_LANDING_REDRIVE_BOUND, DEFAULT_NO_PROGRESS_BOUND,
    DEFAULT_PREREQ_REDRIVE_BOUND, EscalationContext, EscalationDriver, EscalationOutcome,
    EscalationRequest, EscalationResult, HumanGateOutcome, HumanGateRequest, HumanGateResult,
    LandingRedriveContext, NoProgressObservation, NoProgressOutcome, NoProgressResult,
    PrereqRedriveOutcome, PrereqRedriveResult, RedriveOutcome, RedriveResult, classify_human_gate,
    is_retry_exhausted, landing_parks, no_progress_streak, probe_landability,
    redrive_exhausted_retries, redrive_human_gates, redrive_missing_prerequisites,
    redrive_no_progress, redrive_parked_landings,
};
pub use reland::{RelandContext, RelandOutcome, RelandRefusal, RelandWorkspace, reland};
pub use run_task::{
    AgentPrimitives, RunMode, RunTask, RunTaskError, RunTaskFuture, RunTaskRequest, SharedRunTask,
};
pub use scope::{
    PREPARE_SKIPS_TO_SETTLE, ScopeEnv, ScopeError, ScopeOutcome, ScopePlan, ScopeRequest,
    ScopeVerdict, TaskScope, UnmetPrerequisite, evaluate_scope, plan_scope,
};
pub use sweep::{
    assemble_graph_snapshot_items, reconcile_live_runs, recover_claimable_stranded,
    sweep_expired_leases, sync_work_source,
};

use crate::claims::{ClaimStore, ClaimStoreError, TaskClaim};
use crate::held_out_gate::{GateOptions, GateOutcome, HeldOutGraderSource, gate_landing_on};
use crate::policy::WorkPolicy;
use crate::rollup::{
    TaskState, TaskStatusRow, satisfied_prerequisites_from_store, status_rows_for_items, task_state,
};
use crate::sources::{LogSink, WorkItem, WorkSource};
use crate::strategy::{
    PlainDirectoryStrategy, SandboxHandle, SandboxRequest, SubmitRequest, SubmitStrategy,
    prepare_sandbox_guarded, submit_guarded,
};
use crate::work_graph::{ReadySetQuery, WorkGraph};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use drive::{DriveContext, DriveDisposition, drive_or_relinquish};
use flywheel_core::agents_invoke::InvokeFn;
use flywheel_core::deadline_config::DeadlineClass;
use flywheel_core::harness::{
    RecheckOptions, ResolveApprovalOptions, SharedSink, ShutdownSignal, recheck_blocked_lifecycle,
    resolve_manual_approval,
};
use flywheel_core::invoker_client::Clock;
use flywheel_core::lifecycle::Status;
use flywheel_core::store::{HarnessStore, StoreConflictError, StoreError};
use flywheel_core::telemetry_file::FileTelemetrySink;
use flywheel_core::validation::validate_task;
use scope::{failed_under_scope, in_scope};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use sweep::emit;

pub const DEFAULT_LEASE_SECONDS: f64 = 300.0;

pub const DEFAULT_RECONCILE_SECONDS: f64 = 15.0;

pub const DEFAULT_SWEEP_SECONDS: f64 = 15.0;

pub const DEFAULT_SESSION_PAUSE_CEILING_SECONDS: f64 =
    crate::policy::DEFAULT_SESSION_PAUSE_CEILING_SECONDS;

pub const DEFAULT_WORKER_CONCURRENCY: i64 = crate::policy::DEFAULT_WORKER_CONCURRENCY;

pub const APPROVAL_SWEEP_MARK_TTL_SECONDS: f64 = 30.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    pub task_id: String,
    pub run_id: String,
    pub status: Status,
    pub mode: RunMode,
    pub worker_id: String,
    pub gate: Option<GateOutcome>,
    #[serde(default)]
    pub gate_reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OrchestratorReport {
    pub worker_id: String,
    pub recovered: Vec<String>,
    pub runs: Vec<RunRecord>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GraphSnapshotPolicy {
    #[default]
    EveryPass,
    SkipUnchanged,
}

#[derive(Debug, thiserror::Error)]
pub enum OrchestrateError {
    #[error("orchestrate interrupted after {} run(s)", report.runs.len())]
    Interrupted { report: OrchestratorReport },
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Claims(#[from] ClaimStoreError),
    #[error("run task: {0}")]
    RunTask(RunTaskError),
    #[error("orchestrate config: {0}")]
    Config(String),
    #[error("orchestrate io: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
pub struct OrchestrateRequest {
    pub source: Arc<dyn WorkSource>,
    pub control: Arc<dyn HarnessStore>,
    pub claims: Arc<dyn ClaimStore>,
    pub run_task: Arc<dyn RunTask>,
    pub sandbox_root: PathBuf,
    pub policy: Option<WorkPolicy>,
    pub invoke: Option<InvokeFn>,
    pub model: Option<String>,
    pub max_turns: u32,
    pub max_retries: u32,
    pub worker_id: Option<String>,
    pub lease_seconds: f64,
    pub steal_grace_seconds: Option<f64>,
    pub log: Option<LogSink>,
    pub now: Option<Clock>,
    pub strategy: Option<Arc<dyn SubmitStrategy>>,
    pub reconcile_seconds: Option<f64>,
    pub sweep_seconds: Option<f64>,
    pub landing_redrive_bound: Option<u32>,
    pub prereq_redrive_bound: u32,
    pub session_pause_ceiling_seconds: f64,
    pub repo_root: Option<PathBuf>,
    pub held_out_source: Option<Arc<dyn HeldOutGraderSource>>,
    pub progress_probe_factory: Option<ProgressProbeFactory>,
    pub telemetry_root: Option<PathBuf>,
    pub sink: Option<SharedSink>,
    pub shutdown: Option<ShutdownSignal>,
    pub snapshot_policy: GraphSnapshotPolicy,
    pub environ: Option<BTreeMap<String, String>>,
    pub scope: Option<TaskScope>,
}

impl fmt::Debug for OrchestrateRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OrchestrateRequest")
            .field("sandbox_root", &self.sandbox_root)
            .field("worker_id", &self.worker_id)
            .field("lease_seconds", &self.lease_seconds)
            .field("max_turns", &self.max_turns)
            .field("max_retries", &self.max_retries)
            .field("reconcile_seconds", &self.reconcile_seconds)
            .field("sweep_seconds", &self.sweep_seconds)
            .field("landing_redrive_bound", &self.landing_redrive_bound)
            .field("prereq_redrive_bound", &self.prereq_redrive_bound)
            .field(
                "session_pause_ceiling_seconds",
                &self.session_pause_ceiling_seconds,
            )
            .field("snapshot_policy", &self.snapshot_policy)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl OrchestrateRequest {
    pub fn new(
        source: Arc<dyn WorkSource>,
        control: Arc<dyn HarnessStore>,
        claims: Arc<dyn ClaimStore>,
        run_task: Arc<dyn RunTask>,
        sandbox_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            source,
            control,
            claims,
            run_task,
            sandbox_root: sandbox_root.into(),
            policy: None,
            invoke: None,
            model: None,
            max_turns: DEFAULT_MAX_TURNS,
            max_retries: DEFAULT_MAX_RETRIES,
            worker_id: None,
            lease_seconds: DEFAULT_LEASE_SECONDS,
            steal_grace_seconds: None,
            log: None,
            now: None,
            strategy: None,
            reconcile_seconds: None,
            sweep_seconds: None,
            landing_redrive_bound: None,
            prereq_redrive_bound: DEFAULT_PREREQ_REDRIVE_BOUND,
            session_pause_ceiling_seconds: 0.0,
            repo_root: None,
            held_out_source: None,
            progress_probe_factory: None,
            telemetry_root: None,
            sink: None,
            shutdown: None,
            snapshot_policy: GraphSnapshotPolicy::EveryPass,
            environ: None,
            scope: None,
        }
    }
}

pub(crate) fn acquire_with_grace(
    claims: &dyn ClaimStore,
    task_id: &str,
    worker_id: &str,
    now: DateTime<Utc>,
    lease_seconds: f64,
    conflict_keys: &BTreeSet<String>,
    steal_grace_seconds: f64,
) -> Result<Option<TaskClaim>, ClaimStoreError> {
    if steal_grace_seconds > 0.0
        && let Some(existing) = claims.load_claim(task_id)?
        && existing.worker_id != worker_id
        && existing.lease_expires_at <= now
    {
        let grace = ChronoDuration::milliseconds((steal_grace_seconds * 1000.0) as i64);
        if now < existing.lease_expires_at + grace {
            return Ok(None);
        }
    }
    claims.acquire_claim(task_id, worker_id, now, lease_seconds, conflict_keys)
}

fn is_blocked_interrupted(row: &TaskStatusRow) -> bool {
    row.latest_status == Some(Status::Interrupted) && row.blocked_requires.is_some()
}

fn is_awaiting_approval(row: &TaskStatusRow) -> bool {
    row.latest_status == Some(Status::AwaitingApproval)
}

fn state_values(states: &HashMap<String, TaskState>) -> HashMap<String, &'static str> {
    states
        .iter()
        .map(|(id, state)| (id.clone(), state.as_str()))
        .collect()
}

fn is_optimistic_conflict(err: &StoreError) -> bool {
    matches!(
        err,
        StoreError::Conflict(StoreConflictError::OptimisticConcurrency { .. })
    )
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

pub async fn orchestrate(
    request: OrchestrateRequest,
) -> Result<OrchestratorReport, OrchestrateError> {
    if request.lease_seconds <= 0.0 || !request.lease_seconds.is_finite() {
        return Err(OrchestrateError::Config(format!(
            "lease_seconds must be a positive number, got {}",
            request.lease_seconds
        )));
    }
    let clock: Clock = request.now.clone().unwrap_or_else(|| Arc::new(Utc::now));
    if crate::claims::lease_expiry(clock(), request.lease_seconds).is_none() {
        return Err(OrchestrateError::Config(format!(
            "lease_seconds {} puts the lease expiry past the representable timestamp range",
            request.lease_seconds
        )));
    }
    let wid = request
        .worker_id
        .clone()
        .unwrap_or_else(|| format!("worker-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
    let log = request.log.clone();
    let policy = request.policy.as_ref();
    let pause_account = crate::policy::pause_account_of(policy).to_owned();
    let worker_capabilities: BTreeSet<String> = policy
        .map(|p| p.execution_capabilities.clone())
        .unwrap_or_default();
    let heartbeat_interval = (request.lease_seconds / 3.0).max(0.001);
    let steal_grace = request
        .steal_grace_seconds
        .unwrap_or(heartbeat_interval)
        .max(0.0);
    let environ: BTreeMap<String, String> = request
        .environ
        .clone()
        .unwrap_or_else(|| std::env::vars().collect());
    let agent = sandbox_agent_primitives(policy, &environ);
    let base_config =
        harness_config_from_policy(policy, request.max_retries, agent.grader_env.clone());
    let gate_options = GateOptions {
        env: agent.grader_env.clone(),
        per_grader_timeout: base_config
            .deadlines
            .duration_for_class(DeadlineClass::CommandGrader),
    };

    let has_strategy = request.strategy.is_some();
    let strategy: Arc<dyn SubmitStrategy> = match request.strategy.clone() {
        Some(strategy) => strategy,
        None => Arc::new(PlainDirectoryStrategy::new(request.sandbox_root.clone())),
    };
    let landability_probe = request.strategy.clone();

    std::fs::create_dir_all(&request.sandbox_root)?;
    let sink: Option<SharedSink> = match (&request.sink, &request.telemetry_root) {
        (Some(sink), _) => Some(sink.clone()),
        (None, Some(root)) => Some(Arc::new(FileTelemetrySink::new(root)) as SharedSink),
        (None, None) => None,
    };

    let control = request.control.clone();
    let claims = request.claims.clone();
    let source = request.source.clone();
    let shutdown = request.shutdown.clone();
    let scope = request.scope.clone();
    let scope = scope.as_ref();

    let ctx = DriveContext {
        control: control.clone(),
        claims: claims.clone(),
        run_task: request.run_task.clone(),
        strategy: strategy.clone(),
        landability_probe,
        source: source.clone(),
        held_out_source: request.held_out_source.clone(),
        gate_options: gate_options.clone(),
        progress_probe_factory: request.progress_probe_factory.clone(),
        base_config,
        agent,
        invoke: request.invoke.clone(),
        model: request.model.clone(),
        max_turns: request.max_turns,
        max_retries: request.max_retries,
        worker_id: wid.clone(),
        lease_seconds: request.lease_seconds,
        heartbeat_interval,
        session_pause_ceiling_seconds: request.session_pause_ceiling_seconds,
        pause_account: pause_account.clone(),
        telemetry_root: request.telemetry_root.clone(),
        sink: sink.clone(),
        shutdown: shutdown.clone(),
        now: clock.clone(),
        log: log.clone(),
    };

    let recovered = recover_claimable_stranded(
        &control,
        claims.as_ref(),
        &wid,
        request.lease_seconds,
        steal_grace,
        &clock,
        sink.clone(),
        scope,
    )?;

    let _reconciler = request
        .reconcile_seconds
        .filter(|s| *s > 0.0)
        .map(|interval| {
            AbortOnDrop(tokio::spawn(sweep::source_reconcile_loop(
                source.clone(),
                control.clone(),
                interval,
                clock.clone(),
                log.clone(),
                scope.cloned(),
            )))
        });
    let _sweeper = request.sweep_seconds.filter(|s| *s > 0.0).map(|interval| {
        AbortOnDrop(tokio::spawn(sweep::lease_sweep_loop(
            control.clone(),
            claims.clone(),
            format!("{wid}-sweeper"),
            request.lease_seconds,
            steal_grace,
            interval,
            clock.clone(),
            sink.clone(),
            log.clone(),
            scope.cloned(),
        )))
    });

    let mut runs: Vec<RunRecord> = Vec::new();
    let mut attempted_fresh: HashSet<String> = HashSet::new();
    let mut attempted_resume: HashSet<String> = HashSet::new();
    let mut attempted_approve: HashMap<String, DateTime<Utc>> = HashMap::new();
    let mut never_parked: BTreeSet<String> = BTreeSet::new();
    let mut routed_gates: BTreeSet<(String, String, String)> = BTreeSet::new();
    let scheduling_true_base: Option<String> = request.repo_root.as_ref().map(|_| {
        policy
            .and_then(|p| p.submit_base.clone())
            .unwrap_or_else(|| "HEAD".to_owned())
    });
    let report = |wid: &str, recovered: &[String], runs: &[RunRecord]| OrchestratorReport {
        worker_id: wid.to_owned(),
        recovered: recovered.to_vec(),
        runs: runs.to_vec(),
    };

    loop {
        if shutdown.as_ref().is_some_and(ShutdownSignal::is_triggered) {
            return Err(OrchestrateError::Interrupted {
                report: report(&wid, &recovered, &runs),
            });
        }
        let items: Vec<WorkItem> = match source.list_work() {
            Ok(items) => items,
            Err(err) => {
                emit(
                    log.as_ref(),
                    format!(
                        "[orchestrate] work-source listing failed (WorkSourceError: {err}); no work this pass, ending the session without touching in-flight state"
                    ),
                );
                break;
            }
        };
        let rows = status_rows_for_items(&items, control.as_ref())?;
        let validation = WorkGraph::build(items.iter().cloned());
        for excluded in &validation.excluded {
            emit(
                log.as_ref(),
                format!(
                    "[orchestrate] {}: isolated from this pass's graph ({}); skipping",
                    excluded.task_id, excluded.reason
                ),
            );
        }
        let graph = &validation.graph;
        let satisfied_prereqs = satisfied_prerequisites_from_store(&rows, control.as_ref())?;
        let reachability_held: BTreeSet<String> = reachability_held_prerequisites(
            &rows,
            request.repo_root.as_deref(),
            scheduling_true_base.as_deref(),
        )
        .into_keys()
        .collect();
        let landing_held =
            unlanded_prerequisite_holds(control.as_ref(), claims.as_ref(), &rows, clock())?;
        for (dependent, unlanded) in &landing_held {
            if !in_scope(scope, dependent) || attempted_fresh.contains(dependent) {
                continue;
            }
            let names: Vec<String> = unlanded
                .iter()
                .map(UnlandedPrerequisite::describe)
                .collect();
            emit(
                log.as_ref(),
                format!(
                    "[orchestrate] {dependent}: waits on unlanded prerequisite{} {}; not selecting",
                    if names.len() == 1 { "" } else { "s" },
                    names.join(", ")
                ),
            );
        }
        let dangling: Vec<_> = validation
            .issues
            .iter()
            .filter(|issue| !satisfied_prereqs.contains(&issue.missing_id))
            .filter(|issue| in_scope(scope, issue.task_id()))
            .cloned()
            .collect();
        redrive_missing_prerequisites(
            claims.as_ref(),
            &dangling,
            request.prereq_redrive_bound,
            &clock,
            log.as_ref(),
        )?;
        let gate_requests: Vec<HumanGateRequest> = rows
            .iter()
            .filter(|r| {
                matches!(
                    r.latest_status,
                    Some(Status::AwaitingApproval) | Some(Status::Failed)
                )
            })
            .filter(|r| in_scope(scope, &r.task_id))
            .filter_map(|r| {
                r.latest_run_id.as_ref().map(|run_id| HumanGateRequest {
                    task_id: r.task_id.clone(),
                    run_id: run_id.clone(),
                })
            })
            .collect();
        redrive_human_gates(
            control.as_ref(),
            claims.as_ref(),
            &gate_requests,
            &clock,
            log.as_ref(),
            &mut routed_gates,
        )?;

        let mut states: HashMap<String, TaskState> =
            rows.iter().map(|r| (r.task_id.clone(), r.state)).collect();
        let item_by_id: HashMap<String, &WorkItem> =
            items.iter().map(|i| (i.task.id.clone(), i)).collect();
        let row_by_id: HashMap<String, &TaskStatusRow> =
            rows.iter().map(|r| (r.task_id.clone(), r)).collect();
        let blocked_ids: HashSet<String> = rows
            .iter()
            .filter(|r| is_blocked_interrupted(r))
            .map(|r| r.task_id.clone())
            .collect();

        let snapshot_items = assemble_graph_snapshot_items(
            graph.items(),
            graph,
            &states,
            &worker_capabilities,
            claims.as_ref(),
            &satisfied_prereqs,
        )?;
        let record_snapshot = match request.snapshot_policy {
            GraphSnapshotPolicy::EveryPass => true,
            GraphSnapshotPolicy::SkipUnchanged => {
                let mut sorted = snapshot_items.clone();
                sorted.sort_by(|a, b| a.task_id.cmp(&b.task_id));
                match claims.latest_graph_snapshot()? {
                    Some(latest) => claims.list_graph_snapshot_items(latest.id)? != sorted,
                    None => true,
                }
            }
        };
        if record_snapshot {
            claims.record_graph_snapshot(&snapshot_items, clock())?;
        }

        let mut claim_pause_until: Option<DateTime<Utc>> = None;
        if request.session_pause_ceiling_seconds > 0.0 {
            claim_pause_until = claims.session_pause_until(clock(), &pause_account)?;
            if let Some(until) = claim_pause_until {
                emit(
                    log.as_ref(),
                    format!(
                        "[orchestrate] session-limit pause active until {} ({}); declining fresh and resume claims this pass",
                        until.to_rfc3339(),
                        crate::workflow::pause_label(Some(&pause_account))
                    ),
                );
            }
        }

        let mut progressed = false;
        for row in &rows {
            if claim_pause_until.is_some() {
                break;
            }
            if !is_blocked_interrupted(row) || !in_scope(scope, &row.task_id) {
                continue;
            }
            let Some(run_id) = row.latest_run_id.clone() else {
                continue;
            };
            if attempted_resume.contains(&run_id) {
                continue;
            }
            let item = item_by_id[&row.task_id];
            let Some(claim) = acquire_with_grace(
                claims.as_ref(),
                &row.task_id,
                &wid,
                clock(),
                request.lease_seconds,
                &item.conflict_keys,
                steal_grace,
            )?
            else {
                continue;
            };
            let handle = match prepare_sandbox_guarded(
                strategy.as_ref(),
                &SandboxRequest::resume(item, run_id.clone()),
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    attempted_resume.insert(run_id.clone());
                    emit(
                        log.as_ref(),
                        format!(
                            "[orchestrate] {}: prepare failed (PrepareError: {err}); skipping",
                            row.task_id
                        ),
                    );
                    claims.record_prepare_skip(&claim, &format!("PrepareError: {err}"), clock())?;
                    continue;
                }
            };
            let recheck = recheck_blocked_lifecycle(
                control.clone(),
                &run_id,
                &item.task,
                RecheckOptions {
                    cwd: Some(handle.path.clone()),
                    sink: sink.clone(),
                    now: Some(clock.clone()),
                    ..RecheckOptions::default()
                },
            );
            let applied = match recheck {
                Ok(outcome) => outcome.applied,
                Err(err) if is_optimistic_conflict(&err) => false,
                Err(err) => {
                    release_after_prepare(&claims, &claim, &handle, &clock, log.as_ref());
                    return Err(err.into());
                }
            };
            if !applied {
                release_after_prepare(&claims, &claim, &handle, &clock, log.as_ref());
                continue;
            }
            attempted_resume.insert(run_id.clone());
            match drive_or_relinquish(&ctx, claim, item, handle, Some(&run_id)).await? {
                DriveDisposition::Recorded(record) => runs.push(record),
                DriveDisposition::Relinquished => {}
                DriveDisposition::Shutdown => {
                    return Err(OrchestrateError::Interrupted {
                        report: report(&wid, &recovered, &runs),
                    });
                }
            }
            progressed = true;
            break;
        }
        if progressed {
            continue;
        }

        for row in &rows {
            if !is_awaiting_approval(row) || !in_scope(scope, &row.task_id) {
                continue;
            }
            let Some(run_id) = row.latest_run_id.clone() else {
                continue;
            };
            if let Some(marked_until) = attempted_approve.get(&run_id)
                && clock() < *marked_until
            {
                continue;
            }
            let item = item_by_id[&row.task_id];
            let Some(claim) = acquire_with_grace(
                claims.as_ref(),
                &row.task_id,
                &wid,
                clock(),
                request.lease_seconds,
                &BTreeSet::new(),
                steal_grace,
            )?
            else {
                continue;
            };
            let mark_ttl =
                ChronoDuration::milliseconds((APPROVAL_SWEEP_MARK_TTL_SECONDS * 1000.0) as i64);
            let Some(mut lifecycle) = control.load_lifecycle(&run_id)? else {
                attempted_approve.insert(run_id.clone(), clock() + mark_ttl);
                claims.release_claim(&claim, Some(clock()))?;
                continue;
            };
            let resolved = resolve_manual_approval(
                &mut lifecycle,
                control.clone(),
                &item.task,
                ResolveApprovalOptions {
                    max_retries: request.max_retries,
                    sink: sink.clone(),
                    now: Some(clock.clone()),
                },
            );
            let outcome = match resolved {
                Ok(outcome) => outcome,
                Err(err) if is_optimistic_conflict(&err) => {
                    claims.release_claim(&claim, Some(clock()))?;
                    continue;
                }
                Err(err) => {
                    claims.release_claim(&claim, Some(clock()))?;
                    return Err(err.into());
                }
            };
            if !outcome.applied {
                attempted_approve.insert(run_id.clone(), clock() + mark_ttl);
                claims.release_claim(&claim, Some(clock()))?;
                continue;
            }
            if outcome.reason == "approved_done" && has_strategy {
                let heartbeat = match ClaimHeartbeat::start(
                    claims.clone(),
                    claim.clone(),
                    request.lease_seconds,
                    heartbeat_interval,
                    clock.clone(),
                ) {
                    Ok(heartbeat) => heartbeat,
                    Err(err) => {
                        claims.release_claim(&claim, Some(clock()))?;
                        return Err(err.into());
                    }
                };
                let land_request = SubmitRequest::new(
                    item.task.clone(),
                    run_id.clone(),
                    Status::Done,
                    request.sandbox_root.join(&row.task_id),
                )
                .with_item(item);
                let mut log_line = |line: &str| emit(log.as_ref(), line);
                let decision = gate_landing_on(
                    control.as_ref(),
                    request.held_out_source.as_deref(),
                    &land_request,
                    &gate_options,
                    || clock(),
                    &mut log_line,
                    || {
                        redrive::probe_landability(Some(strategy.as_ref()), &land_request)
                            .map(|verdict| verdict.tree)
                            .unwrap_or_default()
                    },
                )
                .await;
                if decision.lands() {
                    submit_guarded(strategy.as_ref(), &land_request);
                }
                let latest = heartbeat.stop();
                claims.release_claim(&latest, Some(clock()))?;
            } else {
                claims.release_claim(&claim, Some(clock()))?;
            }
            progressed = true;
            break;
        }
        if progressed {
            continue;
        }

        for row in &rows {
            if claim_pause_until.is_some() {
                break;
            }
            if row.latest_status != Some(Status::Ready) || !in_scope(scope, &row.task_id) {
                continue;
            }
            let Some(run_id) = row.latest_run_id.clone() else {
                continue;
            };
            if attempted_resume.contains(&run_id) {
                continue;
            }
            let Some(item) = item_by_id.get(&row.task_id).copied() else {
                continue;
            };
            let Some(claim) = acquire_with_grace(
                claims.as_ref(),
                &row.task_id,
                &wid,
                clock(),
                request.lease_seconds,
                &item.conflict_keys,
                steal_grace,
            )?
            else {
                continue;
            };
            if control.load_lifecycle(&run_id)?.map(|lc| lc.status) != Some(Status::Ready) {
                claims.release_claim(&claim, Some(clock()))?;
                continue;
            }
            attempted_resume.insert(run_id.clone());
            let handle = match prepare_sandbox_guarded(
                strategy.as_ref(),
                &SandboxRequest::resume(item, run_id.clone()),
            ) {
                Ok(handle) => handle,
                Err(err) => {
                    emit(
                        log.as_ref(),
                        format!(
                            "[orchestrate] {}: prepare failed (PrepareError: {err}); skipping",
                            row.task_id
                        ),
                    );
                    claims.record_prepare_skip(&claim, &format!("PrepareError: {err}"), clock())?;
                    continue;
                }
            };
            emit(
                log.as_ref(),
                format!("[orchestrate] {}: resuming ready run {run_id}", row.task_id),
            );
            match drive_or_relinquish(&ctx, claim, item, handle, Some(&run_id)).await? {
                DriveDisposition::Recorded(record) => runs.push(record),
                DriveDisposition::Relinquished => {}
                DriveDisposition::Shutdown => {
                    return Err(OrchestrateError::Interrupted {
                        report: report(&wid, &recovered, &runs),
                    });
                }
            }
            progressed = true;
            break;
        }
        if progressed {
            continue;
        }

        if let Some(bound) = request.landing_redrive_bound.filter(|b| *b > 0)
            && has_strategy
        {
            let redrive_requests: Vec<SubmitRequest> = rows
                .iter()
                .filter(|r| r.latest_status == Some(Status::Done))
                .filter(|r| in_scope(scope, &r.task_id))
                .filter_map(|r| {
                    let run_id = r.latest_run_id.clone()?;
                    let item = item_by_id[&r.task_id];
                    Some(
                        SubmitRequest::new(
                            item.task.clone(),
                            run_id,
                            Status::Done,
                            request.sandbox_root.join(&r.task_id),
                        )
                        .with_item(item),
                    )
                })
                .collect();
            let redrive_ctx = LandingRedriveContext {
                control: &control,
                claims: &claims,
                strategy: strategy.as_ref(),
                worker_id: &wid,
                bound,
                held_out_source: request.held_out_source.as_deref(),
                gate_options: &gate_options,
                lease_seconds: request.lease_seconds,
                heartbeat_interval,
                steal_grace_seconds: steal_grace,
                now: &clock,
                log: log.as_ref(),
            };
            let outcomes =
                redrive_parked_landings(&redrive_ctx, &redrive_requests, &mut never_parked).await?;
            if outcomes.iter().any(|o| o.result == RedriveResult::Landed) {
                continue;
            }
        }

        let mut held: HashSet<String> = HashSet::new();
        let mut ran_fresh = false;
        let mut out_of_scope: HashSet<String> = HashSet::new();
        if let Some(scope) = scope {
            for row in &rows {
                if !scope.contains(&row.task_id)
                    || failed_under_scope(control.as_ref(), row, scope)?
                {
                    out_of_scope.insert(row.task_id.clone());
                }
            }
        }
        loop {
            if claim_pause_until.is_some() {
                break;
            }
            if shutdown.as_ref().is_some_and(ShutdownSignal::is_triggered) {
                return Err(OrchestrateError::Interrupted {
                    report: report(&wid, &recovered, &runs),
                });
            }
            let exclude: HashSet<String> = attempted_fresh
                .iter()
                .chain(blocked_ids.iter())
                .chain(held.iter())
                .chain(landing_held.keys())
                .chain(reachability_held.iter())
                .chain(out_of_scope.iter())
                .cloned()
                .collect();
            let query = ReadySetQuery {
                excluded: exclude.clone(),
                worker_capabilities: worker_capabilities.clone(),
                satisfied_prerequisites: satisfied_prereqs.iter().cloned().collect(),
            };
            let pick_id = graph
                .ready_set(&state_values(&states), &query)
                .first()
                .map(|item| item.task.id.clone());
            let Some(pick_id) = pick_id else {
                break;
            };
            let pick = row_by_id[&pick_id];
            let item = item_by_id[&pick_id];
            if let Some(repo_root) = &request.repo_root {
                let defects = validate_task(&item.task, repo_root);
                if !defects.is_empty() {
                    attempted_fresh.insert(pick_id.clone());
                    for defect in defects {
                        emit(
                            log.as_ref(),
                            format!(
                                "[orchestrate] {pick_id}: invalid task definition ({}); skipping",
                                defect.detail
                            ),
                        );
                    }
                    continue;
                }
            }
            let Some(claim) = acquire_with_grace(
                claims.as_ref(),
                &pick_id,
                &wid,
                clock(),
                request.lease_seconds,
                &item.conflict_keys,
                steal_grace,
            )?
            else {
                held.insert(pick_id);
                continue;
            };
            let refreshed = task_state(control.as_ref(), &pick_id)?;
            states.insert(pick_id.clone(), refreshed.state);
            let still_ready = graph
                .ready_set(&state_values(&states), &query)
                .iter()
                .any(|i| i.task.id == pick_id);
            let failed_meanwhile = match scope {
                Some(scope) => failed_under_scope(control.as_ref(), &refreshed, scope)?,
                None => false,
            };
            if !still_ready || failed_meanwhile {
                claims.release_claim(&claim, Some(clock()))?;
                attempted_fresh.insert(pick_id);
                continue;
            }
            attempted_fresh.insert(pick_id.clone());
            let resume_run_id = if refreshed.state == TaskState::Interrupted {
                refreshed
                    .latest_run_id
                    .clone()
                    .or_else(|| pick.latest_run_id.clone())
            } else {
                None
            };
            let sandbox_request = match &resume_run_id {
                Some(run_id) => SandboxRequest::resume(item, run_id.clone()),
                None => SandboxRequest::fresh(item),
            };
            let handle = match prepare_sandbox_guarded(strategy.as_ref(), &sandbox_request) {
                Ok(handle) => handle,
                Err(err) => {
                    claims.record_prepare_skip(&claim, &format!("PrepareError: {err}"), clock())?;
                    emit(
                        log.as_ref(),
                        format!(
                            "[orchestrate] {pick_id}: prepare failed (PrepareError: {err}); skipping"
                        ),
                    );
                    continue;
                }
            };
            match drive_or_relinquish(&ctx, claim, item, handle, resume_run_id.as_deref()).await? {
                DriveDisposition::Recorded(record) => runs.push(record),
                DriveDisposition::Relinquished => {}
                DriveDisposition::Shutdown => {
                    return Err(OrchestrateError::Interrupted {
                        report: report(&wid, &recovered, &runs),
                    });
                }
            }
            ran_fresh = true;
            break;
        }
        if ran_fresh {
            continue;
        }

        break;
    }

    Ok(report(&wid, &recovered, &runs))
}

fn release_after_prepare(
    claims: &Arc<dyn ClaimStore>,
    claim: &TaskClaim,
    handle: &SandboxHandle,
    clock: &Clock,
    log: Option<&LogSink>,
) {
    if let Err(err) = handle.run_teardown() {
        emit(
            log,
            format!(
                "[orchestrate] {}: sandbox teardown failed ({err}); continuing",
                claim.task_id
            ),
        );
    }
    if let Err(err) = claims.release_claim(claim, Some(clock())) {
        emit(
            log,
            format!(
                "[orchestrate] {}: lease release failed ({err}); the lease lapses on its own",
                claim.task_id
            ),
        );
    }
}
