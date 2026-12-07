use crate::harness::{FinalizeStrandedOptions, SharedSink, finalize_stranded_lifecycle};
use crate::lifecycle::Status;
use crate::store::{HarnessStore, LifecycleFilter, LifecycleStore, StoreError};
use std::sync::Arc;

pub fn has_done_lifecycle(store: &dyn LifecycleStore, task_id: &str) -> Result<bool, StoreError> {
    let filter = LifecycleFilter::default()
        .with_statuses([Status::Done])
        .with_task_id(task_id);
    Ok(!store.list_lifecycles(&filter)?.is_empty())
}

pub const STRANDED_STATUSES: [Status; 2] = [Status::Running, Status::Validating];

pub fn stranded_run_ids(
    store: &dyn LifecycleStore,
    task_id: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let mut filter = LifecycleFilter::default().with_statuses(STRANDED_STATUSES);
    if let Some(task_id) = task_id {
        filter = filter.with_task_id(task_id);
    }
    let lifecycles = store.list_lifecycles(&filter)?;
    Ok(lifecycles.into_iter().rev().map(|lc| lc.run_id).collect())
}

pub fn recover_stranded_lifecycles(
    store: Arc<dyn HarnessStore>,
    task_id: Option<&str>,
    sink: Option<SharedSink>,
) -> Result<Vec<String>, StoreError> {
    let mut finalized = Vec::new();
    for run_id in stranded_run_ids(store.as_ref(), task_id)? {
        let mut options = FinalizeStrandedOptions::default();
        if let Some(sink) = &sink {
            options = options.with_sink(sink.clone());
        }
        if finalize_stranded_lifecycle(store.clone(), &run_id, options)? {
            finalized.push(run_id);
        }
    }
    Ok(finalized)
}
