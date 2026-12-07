use crate::sources::WorkItem;
use crate::strategy::{SubmitOutcome, SubmitRequest};
use flywheel_core::events::{
    DomainEvent, DomainEventPayload, LifecycleInitialized, REDRIVE_INITIATOR_OPERATOR,
    REDRIVE_RESULT_LANDED, REDRIVE_RESULT_REPARKED, TransitionedTo,
};
use flywheel_core::lifecycle::{Status, default_run_id};
use flywheel_core::store::{HarnessStore, StoreError};
use std::cell::Cell;
use std::path::PathBuf;

use super::OrchestrateError;
use super::redrive::{record_landing_redrive, redrive_record};
use super::reland::{OperatorLanding, RelandContext, operator_landing};
use super::sweep::emit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandOutcome {
    Landed {
        run_id: String,
        strategy: String,
        landed_ref: String,
    },
    Parked {
        run_id: String,
        park_kind: String,
        detail: String,
    },
    NoOp {
        run_id: String,
        reason: String,
    },
    LeaseLost {
        run_id: String,
    },
    Refused(String),
}

impl LandOutcome {
    pub fn is_landed(&self) -> bool {
        matches!(self, LandOutcome::Landed { .. })
    }
}

pub async fn land(
    ctx: &RelandContext<'_>,
    item: &WorkItem,
    sandbox: impl Into<PathBuf>,
    provenance: &str,
) -> Result<LandOutcome, OrchestrateError> {
    let task_id = item.task.id.clone();
    let run_id = default_run_id();
    let request = SubmitRequest::new(item.task.clone(), run_id.clone(), Status::Done, sandbox)
        .with_item(item);
    if let Some(workspace) = ctx.workspace
        && let Err(reason) = workspace.preflight(&request)
    {
        return Ok(LandOutcome::Refused(reason));
    }
    let seeded = Cell::new(false);
    let prepare = || -> Result<_, String> {
        if let Some(workspace) = ctx.workspace {
            workspace.materialize(&request)?;
        }
        seed_run(ctx.control.as_ref(), &request, provenance, ctx.now)
            .map_err(|err| format!("cannot record the landing run: {err}"))?;
        seeded.set(true);
        if ctx.held_out_source.is_none() {
            return Ok(None);
        }
        ctx.candidate.candidate_tree(&request).map(Some)
    };
    let announce = format!(
        "[land] {task_id}: landing as run {run_id} under worker {}",
        ctx.worker_id
    );
    let attempt = operator_landing(ctx, &request, &announce, prepare).await?;
    let finish = |landed: bool, error: &str| {
        if seeded.get() {
            finish_run(ctx, &task_id, &run_id, landed, error);
        }
    };
    let outcome = match attempt {
        OperatorLanding::Submitted(outcome) => outcome,
        OperatorLanding::ClaimHeld(holder) => {
            return Ok(LandOutcome::Refused(format!(
                "the task claim for {task_id} is held by worker {holder}"
            )));
        }
        OperatorLanding::LeaseLost => {
            finish(false, "fw land lost the task lease before landing");
            emit(
                ctx.log,
                format!("[land] {task_id}: lost the task lease before landing; nothing submitted"),
            );
            return Ok(LandOutcome::LeaseLost { run_id });
        }
        OperatorLanding::Unprepared(reason) => {
            finish(false, &format!("fw land could not prepare: {reason}"));
            return Ok(LandOutcome::Refused(reason));
        }
    };
    Ok(match outcome {
        SubmitOutcome::Landed {
            strategy,
            landed_ref,
        } => {
            record_landing_redrive(
                ctx.control.as_ref(),
                &run_id,
                redrive_record(REDRIVE_RESULT_LANDED, "", REDRIVE_INITIATOR_OPERATOR),
                &task_id,
                ctx.now,
                ctx.log,
            );
            finish(true, "");
            emit(ctx.log, format!("[land] {task_id}: landed as {landed_ref}"));
            LandOutcome::Landed {
                run_id,
                strategy,
                landed_ref,
            }
        }
        SubmitOutcome::Parked { park_kind, detail } => {
            record_landing_redrive(
                ctx.control.as_ref(),
                &run_id,
                redrive_record(
                    REDRIVE_RESULT_REPARKED,
                    &park_kind,
                    REDRIVE_INITIATOR_OPERATOR,
                ),
                &task_id,
                ctx.now,
                ctx.log,
            );
            finish(false, &format!("fw land parked ({park_kind}): {detail}"));
            emit(
                ctx.log,
                format!("[land] {task_id}: landing parked ({park_kind}): {detail}"),
            );
            LandOutcome::Parked {
                run_id,
                park_kind,
                detail,
            }
        }
        SubmitOutcome::NoOp { reason } => {
            finish(false, &format!("fw land did not land: {reason}"));
            LandOutcome::NoOp { run_id, reason }
        }
    })
}

fn seed_run(
    control: &dyn HarnessStore,
    request: &SubmitRequest,
    provenance: &str,
    now: &flywheel_core::invoker_client::Clock,
) -> Result<(), StoreError> {
    let task_content_hash = control.save_task(&request.task, now())?;
    let seed = DomainEvent::new(
        &request.run_id,
        now(),
        DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
            task_id: request.task_id.clone(),
            task_content_hash,
            source: provenance.to_owned(),
            ..LifecycleInitialized::default()
        }),
    );
    control.append_domain_event(&seed, 0).map(|_| ())
}

fn finish_run(ctx: &RelandContext<'_>, task_id: &str, run_id: &str, landed: bool, error: &str) {
    let path: &[(Status, &str)] = if landed {
        &[
            (Status::Ready, ""),
            (Status::Running, ""),
            (Status::Validating, ""),
            (Status::Done, ""),
        ]
    } else {
        &[
            (Status::Ready, ""),
            (Status::Running, ""),
            (Status::Failed, error),
        ]
    };
    let walked = path.iter().try_for_each(|(target, error)| {
        let version = ctx
            .control
            .load_lifecycle(run_id)?
            .ok_or_else(|| StoreError::lifecycle_not_found(run_id))?
            .version;
        let event = DomainEvent::new(
            run_id,
            (ctx.now)(),
            DomainEventPayload::TransitionedTo(TransitionedTo {
                target: *target,
                error: (*error).to_owned(),
            }),
        );
        ctx.control.append_domain_event(&event, version).map(|_| ())
    });
    if let Err(err) = walked {
        emit(
            ctx.log,
            format!("[land] {task_id}: failed to settle landing run {run_id} ({err})"),
        );
    }
}
