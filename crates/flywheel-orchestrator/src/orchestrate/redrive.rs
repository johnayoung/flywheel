use crate::claims::{
    ClaimStore, ClaimStoreError, REASON_ABORTED, REASON_AWAITING_APPROVAL, REASON_BUDGET_CEILING,
    REASON_NO_PROGRESS, REASON_PREREQUISITE_MISSING, REASON_RETRIES_EXHAUSTED_AFTER_ESCALATION,
    STOP_DANGLING_PREREQUISITE, STOP_NO_PROGRESS, STOP_NO_PROGRESS_RESET, STOP_RETRIES_ESCALATED,
    TaskClaim,
};
use crate::held_out_gate::{GateOptions, HeldOutGraderSource, LandingDecision, gate_landing_on};
use crate::landing_queue::LandingTicket;
use crate::sources::LogSink;
use crate::strategy::{
    CandidateTree, LandabilityVerdict, SubmitOutcome, SubmitRequest, SubmitStrategy, panic_message,
    submit_guarded,
};
use crate::work_graph::GraphValidationIssue;
use flywheel_core::events::{
    DomainEvent, DomainEventPayload, LANDING_PARK_KINDS, LandingParked, LandingRedriven,
    PARK_KIND_HELD_OUT_GATE, REDRIVE_RESULT_LANDED, REDRIVE_RESULT_REPARKED, REDRIVE_RESULT_ROUTED,
};
use flywheel_core::harness::BUDGET_CEILING_ERROR_PREFIX;
use flywheel_core::invoker_client::Clock;
use flywheel_core::lifecycle::{Lifecycle, Outcome, Status};
use flywheel_core::store::HarnessStore;
use flywheel_core::task::Task;
use std::collections::BTreeSet;
use std::convert::Infallible;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::Arc;

use super::OrchestrateError;
use super::heartbeat::ClaimHeartbeat;
use super::sweep::emit;

pub const DEFAULT_LANDING_REDRIVE_BOUND: u32 = 3;
pub const DEFAULT_ESCALATION_BOUND: u32 = 1;
pub const DEFAULT_PREREQ_REDRIVE_BOUND: u32 = 3;
pub const DEFAULT_NO_PROGRESS_BOUND: u32 = 3;

pub fn probe_landability(
    strategy: Option<&dyn SubmitStrategy>,
    request: &SubmitRequest,
) -> Result<LandabilityVerdict, String> {
    let Some(strategy) = strategy else {
        return Ok(LandabilityVerdict::landable());
    };
    catch_unwind(AssertUnwindSafe(|| strategy.is_landable(request)))
        .map_err(|payload| panic_message(payload.as_ref()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedriveResult {
    Landed,
    Queued,
    InProgress,
    Skipped,
}

impl RedriveResult {
    pub const fn as_str(self) -> &'static str {
        match self {
            RedriveResult::Landed => "landed",
            RedriveResult::Queued => "queued",
            RedriveResult::InProgress => "in-progress",
            RedriveResult::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedriveOutcome {
    pub run_id: String,
    pub task_id: String,
    pub result: RedriveResult,
    pub attempts: u32,
    pub park_kind: String,
}

fn unchanged_since_confirmed(
    strategy: &dyn SubmitStrategy,
    request: &SubmitRequest,
    park: &LandingParked,
) -> Option<String> {
    let confirmed = park.receipts.iter().any(|r| r.reran && !r.passed);
    if !confirmed || park.tree.is_empty() {
        return None;
    }
    let now = probe_landability(Some(strategy), request).ok()?;
    (now.landable && now.tree == park.tree).then_some(now.tree)
}

pub fn landing_parks(
    control: &dyn HarnessStore,
    run_id: &str,
) -> Result<Vec<LandingParked>, OrchestrateError> {
    Ok(control
        .list_domain_events(run_id)?
        .into_iter()
        .filter_map(|event| match event.payload {
            DomainEventPayload::LandingParked(parked) => Some(parked),
            _ => None,
        })
        .collect())
}

fn landing_already_queued(
    claims: &dyn ClaimStore,
    task_id: &str,
    run_id: &str,
) -> Result<bool, ClaimStoreError> {
    Ok(claims
        .list_subject_stop_events(task_id)?
        .iter()
        .any(|event| event.run_id == run_id && LANDING_PARK_KINDS.contains(&event.kind.as_str())))
}

pub(super) fn resolved_since_latest_park(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    task_id: &str,
    run_id: &str,
) -> Result<bool, OrchestrateError> {
    Ok(super::prereqs::resolved_since_latest_park(
        control, claims, task_id, run_id,
    )?)
}

const AUTOMATIC_REDRIVE: &str = "";

pub(super) fn redrive_record(result: &str, park_kind: &str, initiator: &str) -> LandingRedriven {
    LandingRedriven {
        result: result.to_owned(),
        park_kind: park_kind.to_owned(),
        initiator: initiator.to_owned(),
    }
}

pub(super) fn record_landing_redrive(
    control: &dyn HarnessStore,
    run_id: &str,
    record: LandingRedriven,
    task_id: &str,
    now: &Clock,
    log: Option<&LogSink>,
) {
    let recorded = control.load_lifecycle(run_id).and_then(|lifecycle| {
        let Some(lifecycle) = lifecycle else {
            return Ok(());
        };
        let event = DomainEvent::new(run_id, now(), DomainEventPayload::LandingRedriven(record));
        control
            .append_domain_event(&event, lifecycle.version)
            .map(|_| ())
    });
    if let Err(err) = recorded {
        emit(
            log,
            format!("[orchestrate] {task_id}: failed to record landing-redrive event ({err})"),
        );
    }
}

pub(super) struct LandingPath<'a> {
    pub control: &'a Arc<dyn HarnessStore>,
    pub claims: &'a Arc<dyn ClaimStore>,
    pub strategy: &'a dyn SubmitStrategy,
    pub worker_id: &'a str,
    pub held_out_source: Option<&'a dyn HeldOutGraderSource>,
    pub gate_options: &'a GateOptions,
    pub lease_seconds: f64,
    pub heartbeat_interval: f64,
    pub now: &'a Clock,
    pub log: Option<&'a LogSink>,
}

pub(super) enum LandingAttempt<E> {
    Submitted(SubmitOutcome),
    LeaseLost,
    Unprepared(E),
}

pub(super) async fn land_once<E>(
    path: &LandingPath<'_>,
    claim: TaskClaim,
    request: &SubmitRequest,
    prepare: impl FnOnce() -> Result<Option<CandidateTree>, E>,
) -> Result<LandingAttempt<E>, OrchestrateError> {
    let heartbeat = match ClaimHeartbeat::start(
        path.claims.clone(),
        claim.clone(),
        path.lease_seconds,
        path.heartbeat_interval,
        path.now.clone(),
    ) {
        Ok(heartbeat) => heartbeat,
        Err(err) => {
            path.claims.release_claim(&claim, Some((path.now)()))?;
            return Err(err.into());
        }
    };
    let candidate = match prepare() {
        Ok(candidate) => candidate,
        Err(err) => {
            let latest = heartbeat.stop();
            path.claims.release_claim(&latest, Some((path.now)()))?;
            return Ok(LandingAttempt::Unprepared(err));
        }
    };
    let graded = candidate.as_ref().map(|tree| SubmitRequest {
        sandbox: tree.path().to_path_buf(),
        ..request.clone()
    });
    let mut log_line = |line: &str| emit(path.log, line);
    let decision = gate_landing_on(
        path.control.as_ref(),
        path.held_out_source,
        graded.as_ref().unwrap_or(request),
        path.gate_options,
        || (path.now)(),
        &mut log_line,
        || {
            probe_landability(Some(path.strategy), request)
                .map(|verdict| verdict.tree)
                .unwrap_or_default()
        },
    )
    .await;
    drop(candidate);
    match heartbeat.confirm() {
        Ok(true) => {}
        Ok(false) => {
            let latest = heartbeat.stop();
            path.claims.release_claim(&latest, Some((path.now)()))?;
            return Ok(LandingAttempt::LeaseLost);
        }
        Err(err) => {
            let latest = heartbeat.stop();
            path.claims.release_claim(&latest, Some((path.now)()))?;
            return Err(err.into());
        }
    }
    let outcome = match &decision {
        LandingDecision::Land { .. } => {
            let queued = request.clone().queued_by(LandingTicket::new(
                path.worker_id.to_owned(),
                Arc::clone(path.claims),
                path.now.clone(),
            ));
            submit_guarded(path.strategy, &queued)
        }
        LandingDecision::Park { detail, .. } => {
            SubmitOutcome::parked(PARK_KIND_HELD_OUT_GATE, detail.clone())
        }
    };
    let latest = heartbeat.stop();
    path.claims.release_claim(&latest, Some((path.now)()))?;
    Ok(LandingAttempt::Submitted(outcome))
}

pub struct LandingRedriveContext<'a> {
    pub control: &'a Arc<dyn HarnessStore>,
    pub claims: &'a Arc<dyn ClaimStore>,
    pub strategy: &'a dyn SubmitStrategy,
    pub worker_id: &'a str,
    pub bound: u32,
    pub held_out_source: Option<&'a dyn HeldOutGraderSource>,
    pub gate_options: &'a GateOptions,
    pub lease_seconds: f64,
    pub heartbeat_interval: f64,
    pub steal_grace_seconds: f64,
    pub now: &'a Clock,
    pub log: Option<&'a LogSink>,
}

impl LandingRedriveContext<'_> {
    fn landing_path(&self) -> LandingPath<'_> {
        LandingPath {
            control: self.control,
            claims: self.claims,
            strategy: self.strategy,
            worker_id: self.worker_id,
            held_out_source: self.held_out_source,
            gate_options: self.gate_options,
            lease_seconds: self.lease_seconds,
            heartbeat_interval: self.heartbeat_interval,
            now: self.now,
            log: self.log,
        }
    }
}

pub async fn redrive_parked_landings(
    ctx: &LandingRedriveContext<'_>,
    requests: &[SubmitRequest],
    never_parked: &mut BTreeSet<String>,
) -> Result<Vec<RedriveOutcome>, OrchestrateError> {
    let mut outcomes = Vec::new();
    for request in requests {
        let run_id = request.run_id.clone();
        let task_id = request.task_id.clone();
        if never_parked.contains(&run_id) {
            continue;
        }
        let mut parks = landing_parks(ctx.control.as_ref(), &run_id)?;
        if parks.is_empty() {
            never_parked.insert(run_id);
            continue;
        }
        if landing_already_queued(ctx.claims.as_ref(), &task_id, &run_id)? {
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Queued,
                attempts: 0,
                park_kind: parks
                    .last()
                    .map(|p| p.park_kind.clone())
                    .unwrap_or_default(),
            });
            continue;
        }
        if resolved_since_latest_park(ctx.control.as_ref(), ctx.claims.as_ref(), &task_id, &run_id)?
        {
            emit(
                ctx.log,
                format!(
                    "[orchestrate] {task_id}: parked landing was resolved after its latest park; not re-driving"
                ),
            );
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Skipped,
                attempts: 0,
                park_kind: parks
                    .last()
                    .map(|p| p.park_kind.clone())
                    .unwrap_or_default(),
            });
            continue;
        }
        let landable = match probe_landability(Some(ctx.strategy), request) {
            Ok(verdict) => verdict.landable,
            Err(message) => {
                emit(
                    ctx.log,
                    format!(
                        "[orchestrate] {task_id}: landability probe failed during re-drive (panic: {message}); skipping"
                    ),
                );
                false
            }
        };
        if !landable {
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Skipped,
                attempts: 0,
                park_kind: parks
                    .last()
                    .map(|p| p.park_kind.clone())
                    .unwrap_or_default(),
            });
            continue;
        }
        let mut made = saturating_count(parks.len() - 1);
        let baseline = made;
        let mut attempts = 0u32;
        let mut landed = false;
        let mut no_op = false;
        let mut unrecorded: Option<(String, String)> = None;
        let mut unrecorded_count = 0u32;
        let mut confirmed: Option<String> = None;
        while made < ctx.bound {
            if unrecorded.is_none()
                && let Some(last) = parks.last()
                && let Some(tree) = unchanged_since_confirmed(ctx.strategy, request, last)
            {
                confirmed = Some(tree);
                break;
            }
            let Some(claim) = super::acquire_with_grace(
                ctx.claims.as_ref(),
                &task_id,
                ctx.worker_id,
                (ctx.now)(),
                ctx.lease_seconds,
                &BTreeSet::new(),
                ctx.steal_grace_seconds,
            )?
            else {
                break;
            };
            let submit_outcome = match land_once(&ctx.landing_path(), claim, request, || {
                Ok::<_, Infallible>(None)
            })
            .await?
            {
                LandingAttempt::Submitted(outcome) => outcome,
                LandingAttempt::LeaseLost => break,
                LandingAttempt::Unprepared(never) => match never {},
            };
            attempts += 1;
            match submit_outcome {
                SubmitOutcome::Landed { .. } => {
                    landed = true;
                    record_landing_redrive(
                        ctx.control.as_ref(),
                        &run_id,
                        redrive_record(
                            REDRIVE_RESULT_LANDED,
                            &parks
                                .last()
                                .map(|p| p.park_kind.clone())
                                .unwrap_or_default(),
                            AUTOMATIC_REDRIVE,
                        ),
                        &task_id,
                        ctx.now,
                        ctx.log,
                    );
                    break;
                }
                SubmitOutcome::NoOp { reason } => {
                    emit(
                        ctx.log,
                        format!(
                            "[orchestrate] {task_id}: landing re-drive was a no-op ({reason}); nothing recorded"
                        ),
                    );
                    no_op = true;
                    break;
                }
                SubmitOutcome::Parked { park_kind, detail } => {
                    let recorded_before = parks.len();
                    parks = landing_parks(ctx.control.as_ref(), &run_id)?;
                    if parks.len() > recorded_before {
                        unrecorded = None;
                    } else {
                        emit(
                            ctx.log,
                            format!(
                                "[orchestrate] {task_id}: landing re-attempt parked ({park_kind}) but no landing-parked event was recorded; counting it against the re-drive bound"
                            ),
                        );
                        unrecorded_count += 1;
                        unrecorded = Some((park_kind, detail));
                    }
                    made = saturating_count(parks.len() - 1).max(baseline.saturating_add(attempts));
                    let kind = match &unrecorded {
                        Some((kind, _)) => kind.clone(),
                        None => parks
                            .last()
                            .map(|p| p.park_kind.clone())
                            .unwrap_or_default(),
                    };
                    record_landing_redrive(
                        ctx.control.as_ref(),
                        &run_id,
                        redrive_record(REDRIVE_RESULT_REPARKED, &kind, AUTOMATIC_REDRIVE),
                        &task_id,
                        ctx.now,
                        ctx.log,
                    );
                }
            }
        }
        if landed {
            emit(
                ctx.log,
                format!(
                    "[orchestrate] {task_id}: re-drove parked landing to a merge after {attempts} re-attempt(s)"
                ),
            );
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Landed,
                attempts,
                park_kind: String::new(),
            });
            continue;
        }
        let (park_kind, last_detail) = match unrecorded {
            Some(cause) => cause,
            None => parks
                .last()
                .map(|p| (p.park_kind.clone(), p.detail.clone()))
                .unwrap_or_default(),
        };
        if no_op {
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Skipped,
                attempts,
                park_kind,
            });
            continue;
        }
        if made >= ctx.bound || confirmed.is_some() {
            let mut detail = match &confirmed {
                Some(tree) => format!(
                    "a rerun on the same tree confirmed the failure and nothing it lands on has \
                     moved ({tree}); not re-driven ({attempts} re-attempt(s) made); park cause \
                     {park_kind:?}: {last_detail}"
                ),
                None => format!(
                    "landing re-drive exhausted {} re-attempt(s) without landing; last park cause {:?}: {}",
                    ctx.bound, park_kind, last_detail
                ),
            };
            if unrecorded_count > 0 {
                detail = format!(
                    "{detail} ({unrecorded_count} re-attempt(s) parked without a recorded landing-parked event)"
                );
            }
            ctx.claims
                .record_human_review(&park_kind, &task_id, (ctx.now)(), &run_id, &detail)?;
            record_landing_redrive(
                ctx.control.as_ref(),
                &run_id,
                redrive_record(REDRIVE_RESULT_ROUTED, &park_kind, AUTOMATIC_REDRIVE),
                &task_id,
                ctx.now,
                ctx.log,
            );
            emit(
                ctx.log,
                format!(
                    "[orchestrate] {task_id}: parked landing routed to the human-review queue after {attempts} re-attempt(s) (reason {park_kind:?})"
                ),
            );
            outcomes.push(RedriveOutcome {
                run_id,
                task_id,
                result: RedriveResult::Queued,
                attempts,
                park_kind,
            });
            continue;
        }
        outcomes.push(RedriveOutcome {
            run_id,
            task_id,
            result: RedriveResult::InProgress,
            attempts,
            park_kind,
        });
    }
    Ok(outcomes)
}

const RETRY_EXHAUSTION_OUTCOMES: [Outcome; 2] = [Outcome::ValidationFailed, Outcome::InternalError];

#[derive(Debug, Clone, PartialEq)]
pub struct EscalationRequest {
    pub task_id: String,
    pub task: Task,
    pub run_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationResult {
    Escalated,
    Queued,
    InProgress,
}

impl EscalationResult {
    pub const fn as_str(self) -> &'static str {
        match self {
            EscalationResult::Escalated => "escalated",
            EscalationResult::Queued => "queued",
            EscalationResult::InProgress => "in-progress",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationOutcome {
    pub run_id: String,
    pub task_id: String,
    pub result: EscalationResult,
    pub escalations: u32,
    pub escalated_run_id: String,
}

pub fn is_retry_exhausted(lifecycle: &Lifecycle, max_retries: u32) -> bool {
    if lifecycle.status != Status::Failed || lifecycle.retries < max_retries {
        return false;
    }
    lifecycle
        .attempts
        .last()
        .and_then(|a| a.outcome)
        .is_some_and(|outcome| RETRY_EXHAUSTION_OUTCOMES.contains(&outcome))
}

fn saturating_count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

fn escalation_count(claims: &dyn ClaimStore, task_id: &str) -> Result<u32, ClaimStoreError> {
    let count = claims
        .list_subject_stop_events(task_id)?
        .iter()
        .filter(|event| event.kind == STOP_RETRIES_ESCALATED)
        .count();
    Ok(saturating_count(count))
}

fn already_queued_after_escalation(
    claims: &dyn ClaimStore,
    task_id: &str,
) -> Result<bool, ClaimStoreError> {
    Ok(claims
        .list_subject_stop_events(task_id)?
        .iter()
        .any(|event| event.kind == REASON_RETRIES_EXHAUSTED_AFTER_ESCALATION))
}

pub type EscalationDriver = Arc<
    dyn Fn(
            EscalationRequest,
            Option<String>,
        ) -> Pin<Box<dyn Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

pub struct EscalationContext<'a> {
    pub control: &'a dyn HarnessStore,
    pub claims: &'a dyn ClaimStore,
    pub worker_id: &'a str,
    pub drive: &'a EscalationDriver,
    pub escalation_model: Option<String>,
    pub max_retries: u32,
    pub bound: u32,
    pub lease_seconds: f64,
    pub steal_grace_seconds: f64,
    pub now: &'a Clock,
    pub log: Option<&'a LogSink>,
}

pub async fn redrive_exhausted_retries(
    ctx: &EscalationContext<'_>,
    requests: &[EscalationRequest],
) -> Result<Vec<EscalationOutcome>, OrchestrateError> {
    let mut outcomes = Vec::new();
    for request in requests {
        let run_id = request.run_id.clone();
        let task_id = request.task_id.clone();
        let Some(lifecycle) = ctx.control.load_lifecycle(&run_id)? else {
            continue;
        };
        if !is_retry_exhausted(&lifecycle, ctx.max_retries) {
            continue;
        }
        if already_queued_after_escalation(ctx.claims, &task_id)? {
            outcomes.push(EscalationOutcome {
                run_id,
                task_id: task_id.clone(),
                result: EscalationResult::Queued,
                escalations: escalation_count(ctx.claims, &task_id)?,
                escalated_run_id: String::new(),
            });
            continue;
        }
        let escalations = escalation_count(ctx.claims, &task_id)?;
        if escalations >= ctx.bound {
            let detail = format!(
                "retry budget exhausted again on run {run_id:?} after the single sanctioned escalation (retries={}, max_retries={})",
                lifecycle.retries, ctx.max_retries
            );
            ctx.claims.record_human_review(
                REASON_RETRIES_EXHAUSTED_AFTER_ESCALATION,
                &task_id,
                (ctx.now)(),
                &run_id,
                &detail,
            )?;
            emit(
                ctx.log,
                format!(
                    "[orchestrate] {task_id}: retries exhausted after escalation; routed to the human-review queue (reason {REASON_RETRIES_EXHAUSTED_AFTER_ESCALATION:?})"
                ),
            );
            outcomes.push(EscalationOutcome {
                run_id,
                task_id,
                result: EscalationResult::Queued,
                escalations,
                escalated_run_id: String::new(),
            });
            continue;
        }
        let Some(claim) = super::acquire_with_grace(
            ctx.claims,
            &task_id,
            ctx.worker_id,
            (ctx.now)(),
            ctx.lease_seconds,
            &BTreeSet::new(),
            ctx.steal_grace_seconds,
        )?
        else {
            outcomes.push(EscalationOutcome {
                run_id,
                task_id,
                result: EscalationResult::InProgress,
                escalations,
                escalated_run_id: String::new(),
            });
            continue;
        };
        let still_qualifies = match escalation_still_qualifies(ctx, &run_id, &task_id) {
            Ok(qualifies) => qualifies,
            Err(err) => {
                ctx.claims.release_claim(&claim, Some((ctx.now)()))?;
                return Err(err);
            }
        };
        let Some(escalations) = still_qualifies else {
            ctx.claims.release_claim(&claim, Some((ctx.now)()))?;
            emit(
                ctx.log,
                format!(
                    "[orchestrate] {task_id}: a peer escalated run {run_id:?} before this claim; skipping"
                ),
            );
            outcomes.push(EscalationOutcome {
                run_id,
                task_id: task_id.clone(),
                result: EscalationResult::InProgress,
                escalations: escalation_count(ctx.claims, &task_id)?,
                escalated_run_id: String::new(),
            });
            continue;
        };
        let escalated_run_id = (ctx.drive)(request.clone(), ctx.escalation_model.clone()).await;
        let Some(escalated_run_id) = escalated_run_id.filter(|id| !id.is_empty()) else {
            ctx.claims.release_claim(&claim, Some((ctx.now)()))?;
            outcomes.push(EscalationOutcome {
                run_id,
                task_id,
                result: EscalationResult::InProgress,
                escalations,
                escalated_run_id: String::new(),
            });
            continue;
        };
        let detail = format!(
            "escalated once after retry-budget exhaustion on run {run_id:?}; escalated run {escalated_run_id:?}"
        );
        let recorded = ctx.claims.record_stop_event(
            STOP_RETRIES_ESCALATED,
            &task_id,
            &detail,
            (ctx.now)(),
            "",
        );
        ctx.claims.release_claim(&claim, Some((ctx.now)()))?;
        recorded?;
        emit(
            ctx.log,
            format!(
                "[orchestrate] {task_id}: retries exhausted; escalated once to run {escalated_run_id:?}"
            ),
        );
        outcomes.push(EscalationOutcome {
            run_id,
            task_id,
            result: EscalationResult::Escalated,
            escalations: escalations + 1,
            escalated_run_id,
        });
    }
    Ok(outcomes)
}

fn escalation_still_qualifies(
    ctx: &EscalationContext<'_>,
    run_id: &str,
    task_id: &str,
) -> Result<Option<u32>, OrchestrateError> {
    let Some(lifecycle) = ctx.control.load_lifecycle(run_id)? else {
        return Ok(None);
    };
    if !is_retry_exhausted(&lifecycle, ctx.max_retries)
        || already_queued_after_escalation(ctx.claims, task_id)?
    {
        return Ok(None);
    }
    let escalations = escalation_count(ctx.claims, task_id)?;
    Ok((escalations < ctx.bound).then_some(escalations))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrereqRedriveResult {
    Waiting,
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrereqRedriveOutcome {
    pub referencing_id: String,
    pub missing_id: String,
    pub result: PrereqRedriveResult,
    pub cycles: u32,
}

fn needle(missing_id: &str) -> String {
    format!("{missing_id:?}")
}

fn prereq_dangling_cycles(
    claims: &dyn ClaimStore,
    referencing_id: &str,
    missing_id: &str,
) -> Result<u32, ClaimStoreError> {
    let needle = needle(missing_id);
    let count = claims
        .list_subject_stop_events(referencing_id)?
        .iter()
        .filter(|event| event.kind == STOP_DANGLING_PREREQUISITE && event.detail.contains(&needle))
        .count();
    Ok(saturating_count(count))
}

fn prereq_already_queued(
    claims: &dyn ClaimStore,
    referencing_id: &str,
    missing_id: &str,
) -> Result<bool, ClaimStoreError> {
    let needle = needle(missing_id);
    Ok(claims
        .list_subject_stop_events(referencing_id)?
        .iter()
        .any(|event| event.kind == REASON_PREREQUISITE_MISSING && event.detail.contains(&needle)))
}

pub fn redrive_missing_prerequisites(
    claims: &dyn ClaimStore,
    issues: &[GraphValidationIssue],
    bound: u32,
    now: &Clock,
    log: Option<&LogSink>,
) -> Result<Vec<PrereqRedriveOutcome>, OrchestrateError> {
    let mut outcomes = Vec::new();
    for issue in issues {
        let referencing_id = issue.referencing_id.clone();
        let missing_id = issue.missing_id.clone();
        if prereq_already_queued(claims, &referencing_id, &missing_id)? {
            outcomes.push(PrereqRedriveOutcome {
                cycles: prereq_dangling_cycles(claims, &referencing_id, &missing_id)?,
                referencing_id,
                missing_id,
                result: PrereqRedriveResult::Queued,
            });
            continue;
        }
        claims.record_stop_event(
            STOP_DANGLING_PREREQUISITE,
            &referencing_id,
            &format!(
                "prerequisite {missing_id:?} resolves to no work item; {referencing_id:?} stays out of the ready set"
            ),
            now(),
            "",
        )?;
        let cycles = prereq_dangling_cycles(claims, &referencing_id, &missing_id)?;
        if cycles >= bound {
            let detail = format!(
                "prerequisite {missing_id:?} stayed missing for {cycles} cycle(s) (bound {bound}); {referencing_id:?} was never dispatched against an unsatisfied prerequisite"
            );
            claims.record_human_review(
                REASON_PREREQUISITE_MISSING,
                &referencing_id,
                now(),
                "",
                &detail,
            )?;
            emit(
                log,
                format!(
                    "[orchestrate] {referencing_id}: prerequisite {missing_id:?} missing past {bound} cycle(s); routed to the human-review queue (reason {REASON_PREREQUISITE_MISSING:?})"
                ),
            );
            outcomes.push(PrereqRedriveOutcome {
                referencing_id,
                missing_id,
                result: PrereqRedriveResult::Queued,
                cycles,
            });
            continue;
        }
        outcomes.push(PrereqRedriveOutcome {
            referencing_id,
            missing_id,
            result: PrereqRedriveResult::Waiting,
            cycles,
        });
    }
    Ok(outcomes)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NoProgressObservation {
    pub unit_id: String,
    pub progressed: bool,
    pub detail: String,
    pub task_id: String,
}

impl NoProgressObservation {
    pub fn new(unit_id: impl Into<String>, progressed: bool) -> Self {
        Self {
            unit_id: unit_id.into(),
            progressed,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoProgressResult {
    Progressed,
    Waiting,
    Queued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoProgressOutcome {
    pub unit_id: String,
    pub result: NoProgressResult,
    pub cycles: u32,
}

pub fn no_progress_streak(claims: &dyn ClaimStore, unit_id: &str) -> Result<u32, ClaimStoreError> {
    let mut streak = 0u32;
    for event in claims.list_subject_stop_events(unit_id)? {
        if event.kind == STOP_NO_PROGRESS_RESET {
            streak = 0;
        } else if event.kind == STOP_NO_PROGRESS {
            streak += 1;
        }
    }
    Ok(streak)
}

fn no_progress_already_queued(
    claims: &dyn ClaimStore,
    unit_id: &str,
) -> Result<bool, ClaimStoreError> {
    Ok(claims
        .list_subject_stop_events(unit_id)?
        .iter()
        .any(|event| event.kind == REASON_NO_PROGRESS))
}

pub fn redrive_no_progress(
    claims: &dyn ClaimStore,
    observations: &[NoProgressObservation],
    bound: u32,
    now: &Clock,
    log: Option<&LogSink>,
) -> Result<Vec<NoProgressOutcome>, OrchestrateError> {
    let mut outcomes = Vec::new();
    for observation in observations {
        let unit_id = observation.unit_id.clone();
        if no_progress_already_queued(claims, &unit_id)? {
            outcomes.push(NoProgressOutcome {
                cycles: no_progress_streak(claims, &unit_id)?,
                unit_id,
                result: NoProgressResult::Queued,
            });
            continue;
        }
        if observation.progressed {
            if no_progress_streak(claims, &unit_id)? > 0 {
                let detail = if observation.detail.is_empty() {
                    format!("unit {unit_id:?} made progress; streak reset")
                } else {
                    observation.detail.clone()
                };
                claims.record_stop_event(STOP_NO_PROGRESS_RESET, &unit_id, &detail, now(), "")?;
            }
            outcomes.push(NoProgressOutcome {
                unit_id,
                result: NoProgressResult::Progressed,
                cycles: 0,
            });
            continue;
        }
        let witness = if observation.detail.is_empty() {
            format!("unit {unit_id:?} made no observable progress this cycle")
        } else {
            observation.detail.clone()
        };
        claims.record_stop_event(STOP_NO_PROGRESS, &unit_id, &witness, now(), "")?;
        let cycles = no_progress_streak(claims, &unit_id)?;
        if cycles >= bound {
            let mut detail = format!(
                "unit {unit_id:?} made no observable progress for {cycles} consecutive cycle(s) (bound {bound}); backed off and routed to the human-review queue"
            );
            if !observation.detail.is_empty() {
                detail = format!("{detail}: {}", observation.detail);
            }
            let subject = if observation.task_id.is_empty() {
                unit_id.as_str()
            } else {
                observation.task_id.as_str()
            };
            claims.record_human_review(REASON_NO_PROGRESS, subject, now(), "", &detail)?;
            emit(
                log,
                format!(
                    "[orchestrate] {unit_id}: no progress for {bound} consecutive cycle(s); backed off and routed to the human-review queue (reason {REASON_NO_PROGRESS:?})"
                ),
            );
            outcomes.push(NoProgressOutcome {
                unit_id,
                result: NoProgressResult::Queued,
                cycles,
            });
            continue;
        }
        outcomes.push(NoProgressOutcome {
            unit_id,
            result: NoProgressResult::Waiting,
            cycles,
        });
    }
    Ok(outcomes)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanGateRequest {
    pub task_id: String,
    pub run_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HumanGateResult {
    Queued,
    AlreadyQueued,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HumanGateOutcome {
    pub run_id: String,
    pub task_id: String,
    pub result: HumanGateResult,
    pub reason: String,
}

pub fn classify_human_gate(lifecycle: &Lifecycle) -> Option<&'static str> {
    if lifecycle.status == Status::AwaitingApproval {
        return Some(REASON_AWAITING_APPROVAL);
    }
    if lifecycle.status == Status::Failed
        && let Some(tail) = lifecycle.attempts.last()
        && tail.outcome == Some(Outcome::AgentError)
    {
        if tail.error.starts_with(BUDGET_CEILING_ERROR_PREFIX) {
            return Some(REASON_BUDGET_CEILING);
        }
        return Some(REASON_ABORTED);
    }
    None
}

fn human_gate_detail(lifecycle: &Lifecycle, task_id: &str, run_id: &str, reason: &str) -> String {
    if reason == REASON_AWAITING_APPROVAL {
        return format!(
            "human gate: {task_id:?} run {run_id:?} is awaiting manual approval; left parked for a human (status unchanged)"
        );
    }
    let error = lifecycle
        .attempts
        .last()
        .map(|a| a.error.clone())
        .unwrap_or_default();
    if reason == REASON_BUDGET_CEILING {
        return format!(
            "run {run_id:?} breached a per-run budget ceiling ({error}); routed for a human, never re-dispatched"
        );
    }
    format!(
        "run {run_id:?} ended via intent=abort ({error}); routed for a human, never re-dispatched"
    )
}

fn human_gate_already_queued(
    claims: &dyn ClaimStore,
    task_id: &str,
    run_id: &str,
    reason: &str,
) -> Result<bool, ClaimStoreError> {
    Ok(claims
        .list_subject_stop_events(task_id)?
        .iter()
        .any(|event| event.run_id == run_id && event.kind == reason))
}

pub fn redrive_human_gates(
    control: &dyn HarnessStore,
    claims: &dyn ClaimStore,
    requests: &[HumanGateRequest],
    now: &Clock,
    log: Option<&LogSink>,
    routed: &mut BTreeSet<(String, String, String)>,
) -> Result<Vec<HumanGateOutcome>, OrchestrateError> {
    let mut outcomes = Vec::new();
    for request in requests {
        let run_id = request.run_id.clone();
        let task_id = request.task_id.clone();
        let Some(lifecycle) = control.load_lifecycle(&run_id)? else {
            continue;
        };
        let Some(reason) = classify_human_gate(&lifecycle) else {
            outcomes.push(HumanGateOutcome {
                run_id,
                task_id,
                result: HumanGateResult::Skipped,
                reason: String::new(),
            });
            continue;
        };
        let key = (task_id.clone(), run_id.clone(), reason.to_owned());
        if routed.contains(&key) || human_gate_already_queued(claims, &task_id, &run_id, reason)? {
            routed.insert(key);
            outcomes.push(HumanGateOutcome {
                run_id,
                task_id,
                result: HumanGateResult::AlreadyQueued,
                reason: reason.to_owned(),
            });
            continue;
        }
        claims.record_human_review(
            reason,
            &task_id,
            now(),
            &run_id,
            &human_gate_detail(&lifecycle, &task_id, &run_id, reason),
        )?;
        routed.insert(key);
        emit(
            log,
            format!(
                "[orchestrate] {task_id}: intentional stop surfaced to the human-review queue (reason {reason:?}); status left unchanged"
            ),
        );
        outcomes.push(HumanGateOutcome {
            run_id,
            task_id,
            result: HumanGateResult::Queued,
            reason: reason.to_owned(),
        });
    }
    Ok(outcomes)
}
