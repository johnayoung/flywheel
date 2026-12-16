use crate::claims::{
    ClaimStore, ClaimStoreError, GraphSnapshotItem, SourceSyncRecord, WorkItemObservation,
};
use crate::rollup::TaskState;
use crate::sources::{LogSink, WorkItem, WorkSource};
use crate::work_graph::{ReadySetQuery, WorkGraph};
use chrono::{DateTime, Utc};
use flywheel_core::harness::{
    FinalizeStrandedOptions, SharedSink, abandon_seeded_lifecycle, finalize_stranded_lifecycle,
};
use flywheel_core::invoker_client::{CONTROL_COMMAND_INTERRUPT, Clock};
use flywheel_core::lifecycle::Status;
use flywheel_core::store::{HarnessStore, LifecycleFilter, StoreError};
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use super::OrchestrateError;
use super::prereqs::{seeded_run_ids, stranded_run_ids};
use super::scope::{TaskScope, in_scope};

pub(super) fn emit(log: Option<&LogSink>, line: impl AsRef<str>) {
    if let Some(log) = log {
        log(line.as_ref());
    }
}

fn live_run_rows(control: &dyn HarnessStore) -> Result<Vec<(String, String)>, StoreError> {
    let filter = LifecycleFilter::default().with_statuses([Status::Running, Status::Validating]);
    let mut rows: Vec<(String, String)> = control
        .list_lifecycles(&filter)?
        .into_iter()
        .map(|lc| (lc.run_id, lc.task_id))
        .collect();
    rows.sort();
    Ok(rows)
}

pub fn reconcile_live_runs(
    control: &dyn HarnessStore,
    wanted_task_ids: &BTreeSet<String>,
    already_signaled: &mut HashSet<String>,
    now: DateTime<Utc>,
    scope: Option<&TaskScope>,
) -> Result<Vec<String>, StoreError> {
    let mut signaled = Vec::new();
    for (run_id, task_id) in live_run_rows(control)? {
        if wanted_task_ids.contains(&task_id)
            || already_signaled.contains(&run_id)
            || !in_scope(scope, &task_id)
        {
            continue;
        }
        let mut payload = Map::new();
        payload.insert("origin".into(), Value::String("source-reconciler".into()));
        payload.insert(
            "reason".into(),
            Value::String(format!(
                "task {task_id:?} is no longer listed by the work source"
            )),
        );
        control.enqueue_command(&run_id, CONTROL_COMMAND_INTERRUPT, payload, now)?;
        already_signaled.insert(run_id.clone());
        signaled.push(run_id);
    }
    Ok(signaled)
}

pub(super) async fn source_reconcile_loop(
    source: Arc<dyn WorkSource>,
    control: Arc<dyn HarnessStore>,
    interval: f64,
    now: Clock,
    log: Option<LogSink>,
    scope: Option<TaskScope>,
) {
    let mut already_signaled: HashSet<String> = HashSet::new();
    loop {
        tokio::time::sleep(std::time::Duration::from_secs_f64(interval)).await;
        let wanted: BTreeSet<String> = match source.list_work() {
            Ok(items) => items.into_iter().map(|item| item.task.id).collect(),
            Err(err) => {
                emit(
                    log.as_ref(),
                    format!(
                        "[orchestrate] steering: work-source listing failed (WorkSourceError: {err}); no runs interrupted, retrying next tick"
                    ),
                );
                continue;
            }
        };
        let newly = match reconcile_live_runs(
            control.as_ref(),
            &wanted,
            &mut already_signaled,
            now(),
            scope.as_ref(),
        ) {
            Ok(newly) => newly,
            Err(err) => {
                emit(
                    log.as_ref(),
                    format!(
                        "[orchestrate] steering: reconcile failed ({}: {err}); retrying next tick",
                        flywheel_core::harness::store_error_type(&err)
                    ),
                );
                continue;
            }
        };
        for run_id in newly {
            emit(
                log.as_ref(),
                format!(
                    "[orchestrate] steering: run {run_id}'s item vanished from the work source; interrupt enqueued"
                ),
            );
        }
    }
}

pub fn sync_work_source(
    source: &dyn WorkSource,
    store: &dyn ClaimStore,
    now: DateTime<Utc>,
) -> Result<SourceSyncRecord, ClaimStoreError> {
    let sync_id =
        store.record_source_sync_start(source.source_kind(), &source.source_name(), now)?;
    let items = match source.list_work() {
        Ok(items) => items,
        Err(err) => {
            store.record_source_sync_finish(
                sync_id,
                "error",
                0,
                Some(&format!("WorkSourceError: {err}")),
                now,
            )?;
            return store
                .load_source_sync(sync_id)?
                .ok_or_else(|| ClaimStoreError::Backend("source_syncs row vanished".into()));
        }
    };
    for item in &items {
        store.upsert_work_item(&observation_for(item), now)?;
        store.replace_work_item_dependencies(&item.task.id, &item.prerequisites, now)?;
    }
    let observed: Vec<String> = items.iter().map(|item| item.task.id.clone()).collect();
    store.mark_work_items_disappeared(&observed, now)?;
    store.record_source_sync_finish(sync_id, "ok", items.len() as i64, None, now)?;
    store
        .load_source_sync(sync_id)?
        .ok_or_else(|| ClaimStoreError::Backend("source_syncs row vanished".into()))
}

fn observation_for(item: &WorkItem) -> WorkItemObservation {
    WorkItemObservation {
        source_kind: item.source_kind.clone(),
        source_ref: Some(item.source_ref.clone()),
        source_url: item.source_url.clone(),
        source_version: item.source_version.clone(),
        priority: item.priority,
        required_capabilities: item.required_capabilities.clone(),
        conflict_keys: item.conflict_keys.clone(),
        ..WorkItemObservation::for_task(&item.task)
    }
}

pub fn assemble_graph_snapshot_items(
    items: &[WorkItem],
    graph: &WorkGraph,
    states: &HashMap<String, TaskState>,
    worker_capabilities: &BTreeSet<String>,
    claims: &dyn ClaimStore,
    satisfied_prerequisites: &BTreeSet<String>,
) -> Result<Vec<GraphSnapshotItem>, ClaimStoreError> {
    let state_values: HashMap<String, &'static str> = states
        .iter()
        .map(|(id, state)| (id.clone(), state.as_str()))
        .collect();
    let query = ReadySetQuery::new()
        .with_worker_capabilities(worker_capabilities.iter().cloned())
        .with_satisfied_prerequisites(satisfied_prerequisites.iter().cloned());
    let ready_ids: HashSet<String> = graph
        .ready_set(&state_values, &query)
        .into_iter()
        .map(|item| item.task.id.clone())
        .collect();
    let holders: HashMap<String, String> = claims
        .list_claims()?
        .into_iter()
        .map(|claim| (claim.task_id, claim.worker_id))
        .collect();
    Ok(items
        .iter()
        .map(|item| {
            let task_id = item.task.id.clone();
            GraphSnapshotItem {
                source_kind: item.source_kind.clone(),
                source_ref: Some(item.source_ref.clone()),
                source_url: item.source_url.clone(),
                source_version: item.source_version.clone(),
                priority: item.priority,
                required_capabilities: item.required_capabilities.clone(),
                conflict_keys: item.conflict_keys.clone(),
                state: states
                    .get(&task_id)
                    .map(|s| s.as_str().to_owned())
                    .unwrap_or_default(),
                ready: ready_ids.contains(&task_id),
                claim_holder: holders.get(&task_id).cloned(),
                resolved_prerequisites: graph.resolved_prerequisites(&task_id),
                task_id,
            }
        })
        .collect())
}

#[allow(clippy::too_many_arguments)]
pub fn recover_claimable_stranded(
    control: &Arc<dyn HarnessStore>,
    claims: &dyn ClaimStore,
    worker_id: &str,
    lease_seconds: f64,
    steal_grace_seconds: f64,
    now: &Clock,
    sink: Option<SharedSink>,
    scope: Option<&TaskScope>,
) -> Result<Vec<String>, OrchestrateError> {
    let mut recovered = Vec::new();
    let stranded = stranded_run_ids(control.as_ref(), None)?;
    let seeded = seeded_run_ids(control.as_ref())?;
    for run_id in stranded.into_iter().chain(seeded) {
        let Some(lifecycle) = control.load_lifecycle(&run_id)? else {
            continue;
        };
        if !in_scope(scope, &lifecycle.task_id) {
            continue;
        }
        let Some(claim) = super::acquire_with_grace(
            claims,
            &lifecycle.task_id,
            worker_id,
            now(),
            lease_seconds,
            &BTreeSet::new(),
            steal_grace_seconds,
        )?
        else {
            continue;
        };
        let finalized = if lifecycle.status == Status::Pending {
            abandon_seeded_lifecycle(control.clone(), &run_id, sink.clone(), Some(now.clone()))
        } else {
            let options = FinalizeStrandedOptions {
                sink: sink.clone(),
                now: Some(now.clone()),
                ..FinalizeStrandedOptions::default()
            };
            finalize_stranded_lifecycle(control.clone(), &run_id, options)
        };
        claims.release_claim(&claim, Some(now()))?;
        if finalized? {
            recovered.push(run_id);
        }
    }
    Ok(recovered)
}

#[allow(clippy::too_many_arguments)]
pub fn sweep_expired_leases(
    control: &Arc<dyn HarnessStore>,
    claims: &dyn ClaimStore,
    worker_id: &str,
    lease_seconds: f64,
    steal_grace_seconds: f64,
    now: &Clock,
    sink: Option<SharedSink>,
    scope: Option<&TaskScope>,
) -> Result<(Vec<String>, Vec<String>), OrchestrateError> {
    let recovered = recover_claimable_stranded(
        control,
        claims,
        worker_id,
        lease_seconds,
        steal_grace_seconds,
        now,
        sink,
        scope,
    )?;
    let released = claims.sweep_expired_claims(now())?;
    Ok((recovered, released))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn lease_sweep_loop(
    control: Arc<dyn HarnessStore>,
    claims: Arc<dyn ClaimStore>,
    worker_id: String,
    lease_seconds: f64,
    steal_grace_seconds: f64,
    interval: f64,
    now: Clock,
    sink: Option<SharedSink>,
    log: Option<LogSink>,
    scope: Option<TaskScope>,
) {
    loop {
        tokio::time::sleep(std::time::Duration::from_secs_f64(interval)).await;
        let swept = sweep_expired_leases(
            &control,
            claims.as_ref(),
            &worker_id,
            lease_seconds,
            steal_grace_seconds,
            &now,
            sink.clone(),
            scope.as_ref(),
        );
        let (recovered, released) = match swept {
            Ok(swept) => swept,
            Err(err) => {
                emit(
                    log.as_ref(),
                    format!("[orchestrate] lease-sweep failed ({err}); retrying next tick"),
                );
                continue;
            }
        };
        for run_id in recovered {
            emit(
                log.as_ref(),
                format!(
                    "[orchestrate] lease-sweep: finalized stranded run {run_id}; its task is eligible again"
                ),
            );
        }
        for task_id in released {
            emit(
                log.as_ref(),
                format!("[orchestrate] lease-sweep: released lapsed lease on task {task_id:?}"),
            );
        }
    }
}
