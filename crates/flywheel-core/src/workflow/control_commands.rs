use super::{RunStore, WorkflowError};
use crate::invoker_client::{
    CONTROL_COMMAND_APPROVE, CONTROL_COMMAND_REJECT, GateDecisionError, enqueue_gate_decision,
};
use crate::lifecycle::Status;
use crate::store::JsonObject;
use crate::store_sqlite::SqliteStore;
use chrono::Utc;
use std::path::Path;
use std::sync::Arc;

pub fn enqueue_control_command(
    db_path: &Path,
    run_id: &str,
    kind: &str,
    payload: JsonObject,
    store: Option<Arc<dyn RunStore>>,
) -> i32 {
    match enqueue_control_command_inner(db_path, run_id, kind, payload, store) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

fn enqueue_control_command_inner(
    db_path: &Path,
    run_id: &str,
    kind: &str,
    payload: JsonObject,
    store: Option<Arc<dyn RunStore>>,
) -> Result<i32, WorkflowError> {
    let mut owned: Option<Arc<SqliteStore>> = None;
    let backend: Arc<dyn RunStore> = match store {
        Some(store) => store,
        None => {
            if let Some(parent) = db_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let store = Arc::new(SqliteStore::open(db_path)?);
            owned = Some(store.clone());
            store
        }
    };
    let gate_decision = kind == CONTROL_COMMAND_APPROVE || kind == CONTROL_COMMAND_REJECT;
    let outcome = (|| -> Result<(Status, Option<i64>), GateDecisionError> {
        if gate_decision {
            let (record, binding) =
                enqueue_gate_decision(backend.as_ref(), run_id, kind, payload, Utc::now())?;
            eprintln!("  bound to manual gate {binding}");
            return Ok((Status::AwaitingApproval, record.id));
        }
        let lifecycle = backend
            .load_lifecycle(run_id)?
            .ok_or_else(|| GateDecisionError::UnknownRun(run_id.to_owned()))?;
        let record = backend.enqueue_command(run_id, kind, payload, Utc::now())?;
        Ok((lifecycle.status, record.id))
    })();
    drop(backend);
    if let Some(store) = owned
        && let Ok(store) = Arc::try_unwrap(store)
    {
        store.close()?;
    }
    let (status, id) = match outcome {
        Ok(enqueued) => enqueued,
        Err(GateDecisionError::UnknownRun(_)) => {
            eprintln!("error: run {run_id:?} is unknown to this store; no command enqueued");
            return Ok(2);
        }
        Err(
            err @ (GateDecisionError::NotParked { .. } | GateDecisionError::GateMismatch { .. }),
        ) => {
            eprintln!("error: {err}");
            return Ok(1);
        }
        Err(GateDecisionError::Store(err)) => return Err(err.into()),
    };
    let id = id.map_or_else(|| "None".to_owned(), |id| id.to_string());
    println!("enqueued #{id} kind={kind} run_id={run_id}");
    if !gate_decision && !matches!(status, Status::Running | Status::Validating) {
        eprintln!(
            "  note: run {run_id} is not in-flight (status={}); the command stays pending \
             and is recorded as stale per claim semantics",
            status.as_str()
        );
    }
    Ok(0)
}
