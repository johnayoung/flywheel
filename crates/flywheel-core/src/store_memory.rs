use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use crate::events::{DomainEvent, DomainEventPayload, EventReplayError, apply};
use crate::lifecycle::{Attempt, Lifecycle};
use crate::loaders::{deserialize_task, serialize_task, task_digest};
use crate::notifier::RunNotifier;
use crate::store::{
    AttemptStore, ControlCommandRecord, ControlCommandStore, DomainEventStore, GraderResultRecord,
    GraderResultStore, JsonObject, LedgerEntry, LedgerFilter, LedgerStore, LifecycleFilter,
    LifecycleStore, SpendSummary, SpendWindow, StoreError, TaskStore, TranscriptRecord,
    keep_newest,
};
use crate::task::{GraderType, Task};

const DEFINITION_KEYS: [&str; 4] = ["goal", "graders", "tags", "context"];

struct TaskVersion {
    definition: Map<String, Value>,
    created_at: DateTime<Utc>,
    seq: u64,
}

#[derive(Default)]
struct Inner {
    lifecycles: HashMap<String, Lifecycle>,
    lifecycle_write_seq: u64,
    lifecycle_updated: HashMap<String, u64>,
    attempts: HashMap<String, BTreeMap<u32, Attempt>>,
    events: HashMap<String, Vec<DomainEvent>>,
    event_id_seq: i64,
    grader_results: Vec<GraderResultRecord>,
    grader_result_seq: i64,
    task_identities: HashMap<String, DateTime<Utc>>,
    task_versions: HashMap<String, HashMap<String, TaskVersion>>,
    task_seq: u64,
    control_commands: Vec<ControlCommandRecord>,
    control_command_seq: i64,
    transcripts: Vec<TranscriptRecord>,
    ledger: Vec<LedgerEntry>,
    ledger_seq: i64,
}

pub struct InMemoryStore {
    notifier: Arc<RunNotifier>,
    inner: Mutex<Inner>,
}

impl Default for InMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for InMemoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("InMemoryStore")
            .field("lifecycles", &inner.lifecycles.len())
            .field(
                "events",
                &inner.events.values().map(Vec::len).sum::<usize>(),
            )
            .field("grader_results", &inner.grader_results.len())
            .field("control_commands", &inner.control_commands.len())
            .finish()
    }
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self::with_notifier(Arc::new(RunNotifier::new()))
    }

    pub fn with_notifier(notifier: Arc<RunNotifier>) -> Self {
        Self {
            notifier,
            inner: Mutex::new(Inner::default()),
        }
    }

    pub fn notifier(&self) -> &Arc<RunNotifier> {
        &self.notifier
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn lifecycle_row(lifecycle: &Lifecycle) -> Lifecycle {
    let mut row = lifecycle.clone();
    row.attempts.clear();
    row
}

pub(crate) fn parse_wire_enum<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, StoreError> {
    Ok(serde_json::from_value(Value::String(text.to_owned()))?)
}

pub(crate) fn grader_result_from_event(
    event: &DomainEvent,
    evaluated: &crate::events::GraderEvaluated,
) -> Result<GraderResultRecord, StoreError> {
    let attempt_number = event.attempt_number.ok_or_else(|| {
        StoreError::Json(<serde_json::Error as serde::de::Error>::custom(
            "grader_evaluated event carries no attempt_number",
        ))
    })?;
    let grader_type: GraderType = parse_wire_enum(&evaluated.grader_type)?;
    Ok(GraderResultRecord {
        run_id: event.run_id.clone(),
        attempt_number,
        ordinal: evaluated.ordinal,
        grader_type,
        grader_spec: evaluated.grader_spec.clone(),
        passed: evaluated.passed,
        duration_ms: evaluated.duration_ms,
        payload: evaluated.payload.clone(),
        ts: event.ts,
        grader_name: evaluated.grader_name.clone(),
        id: None,
    })
}

pub(crate) fn projected_attempt(folded: &Lifecycle, number: u32) -> Result<&Attempt, StoreError> {
    folded
        .attempts
        .iter()
        .find(|a| a.number == number)
        .ok_or(StoreError::Replay(EventReplayError::UnknownAttempt {
            number,
        }))
}

pub(crate) fn task_definition(task: &Task) -> Result<Map<String, Value>, StoreError> {
    let serialized: Map<String, Value> = serde_json::from_value(serialize_task(task))?;
    let mut definition = Map::new();
    for key in DEFINITION_KEYS {
        let value = serialized.get(key).cloned().unwrap_or(Value::Null);
        definition.insert(key.to_owned(), value);
    }
    Ok(definition)
}

pub(crate) fn assemble_task(
    task_id: &str,
    definition: &Map<String, Value>,
) -> Result<Task, StoreError> {
    let mut data = Map::new();
    data.insert("id".to_owned(), Value::String(task_id.to_owned()));
    for key in DEFINITION_KEYS {
        let value = definition.get(key).cloned().unwrap_or(Value::Null);
        data.insert(key.to_owned(), value);
    }
    deserialize_task(&Value::Object(data)).map_err(StoreError::backend)
}

impl Inner {
    fn stamp_updated(&mut self, run_id: &str) {
        self.lifecycle_write_seq += 1;
        self.lifecycle_updated
            .insert(run_id.to_owned(), self.lifecycle_write_seq);
    }

    fn create_lifecycle(
        &mut self,
        lifecycle: &Lifecycle,
        now: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        if self.lifecycles.contains_key(&lifecycle.run_id) {
            return Err(StoreError::lifecycle_already_exists(&lifecycle.run_id));
        }
        self.task_identities
            .entry(lifecycle.task_id.clone())
            .or_insert(now);
        self.lifecycles
            .insert(lifecycle.run_id.clone(), lifecycle_row(lifecycle));
        self.stamp_updated(&lifecycle.run_id);
        Ok(())
    }

    fn update_lifecycle(
        &mut self,
        lifecycle: &Lifecycle,
        expected_version: u64,
    ) -> Result<(), StoreError> {
        let stored = self
            .lifecycles
            .get_mut(&lifecycle.run_id)
            .ok_or_else(|| StoreError::lifecycle_not_found(&lifecycle.run_id))?;
        if stored.version != expected_version {
            return Err(StoreError::optimistic_concurrency(
                &lifecycle.run_id,
                expected_version,
                stored.version,
            ));
        }
        *stored = lifecycle_row(lifecycle);
        self.stamp_updated(&lifecycle.run_id);
        Ok(())
    }

    fn load_lifecycle(&self, run_id: &str) -> Option<Lifecycle> {
        let mut lifecycle = self.lifecycles.get(run_id)?.clone();
        lifecycle.attempts = self.list_attempts(run_id);
        Some(lifecycle)
    }

    fn list_attempts(&self, run_id: &str) -> Vec<Attempt> {
        self.attempts
            .get(run_id)
            .map(|rows| rows.values().cloned().collect())
            .unwrap_or_default()
    }

    fn upsert_attempt(&mut self, run_id: &str, attempt: &Attempt) {
        self.attempts
            .entry(run_id.to_owned())
            .or_default()
            .insert(attempt.number, attempt.clone());
    }

    fn append_grader_result(&mut self, result: &GraderResultRecord) -> GraderResultRecord {
        self.grader_result_seq += 1;
        let mut stored = result.clone();
        stored.id = Some(self.grader_result_seq);
        self.grader_results.push(stored.clone());
        stored
    }

    fn next_domain_sequence(&self, run_id: &str) -> u64 {
        self.events
            .get(run_id)
            .and_then(|rows| rows.last())
            .and_then(|last| last.sequence)
            .unwrap_or(0)
            + 1
    }

    fn append_event_row(&mut self, event: &DomainEvent) -> u64 {
        let sequence = self.next_domain_sequence(&event.run_id);
        self.event_id_seq += 1;
        let mut stored = event.clone();
        stored.sequence = Some(sequence);
        stored.id = Some(self.event_id_seq);
        self.events
            .entry(event.run_id.clone())
            .or_default()
            .push(stored);
        sequence
    }

    fn apply_projection(&mut self, run_id: &str, projection: Projection) {
        match projection {
            Projection::Attempt(attempt) => self.upsert_attempt(run_id, &attempt),
            Projection::GraderResult(record) => {
                self.append_grader_result(&record);
            }
            Projection::Nothing => {}
        }
    }
}

enum Projection {
    Attempt(Attempt),
    GraderResult(GraderResultRecord),
    Nothing,
}

impl Projection {
    fn for_event(event: &DomainEvent, folded: &Lifecycle) -> Result<Self, StoreError> {
        Ok(match &event.payload {
            DomainEventPayload::AttemptStarted(a) => {
                Self::Attempt(projected_attempt(folded, a.number)?.clone())
            }
            DomainEventPayload::AttemptFinalized(f) => {
                Self::Attempt(projected_attempt(folded, f.number)?.clone())
            }
            DomainEventPayload::GraderEvaluated(g) => {
                Self::GraderResult(grader_result_from_event(event, g)?)
            }
            _ => Self::Nothing,
        })
    }
}

impl LifecycleStore for InMemoryStore {
    fn create_lifecycle(&self, lifecycle: &Lifecycle) -> Result<(), StoreError> {
        self.lock().create_lifecycle(lifecycle, Utc::now())
    }

    fn update_lifecycle(
        &self,
        lifecycle: &Lifecycle,
        expected_version: u64,
    ) -> Result<(), StoreError> {
        self.lock().update_lifecycle(lifecycle, expected_version)
    }

    fn load_lifecycle(&self, run_id: &str) -> Result<Option<Lifecycle>, StoreError> {
        Ok(self.lock().load_lifecycle(run_id))
    }

    fn list_lifecycles(&self, filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError> {
        let inner = self.lock();
        let mut matched: Vec<(u64, &str)> = inner
            .lifecycles
            .values()
            .filter(|lc| filter.matches(lc))
            .map(|lc| {
                let stamp = inner
                    .lifecycle_updated
                    .get(&lc.run_id)
                    .copied()
                    .unwrap_or(0);
                (stamp, lc.run_id.as_str())
            })
            .collect();
        matched.sort_by(|a, b| b.cmp(a));
        if let Some(limit) = filter.limit {
            matched.truncate(limit);
        }
        Ok(matched
            .into_iter()
            .filter_map(|(_, run_id)| inner.load_lifecycle(run_id))
            .collect())
    }

    fn summarize_spend(&self, window: &SpendWindow) -> Result<SpendSummary, StoreError> {
        let inner = self.lock();
        let mut summary = SpendSummary::default();
        for attempt in inner.attempts.values().flat_map(BTreeMap::values) {
            if window.includes(attempt.last_activity_at) {
                summary.add_attempt(attempt);
            }
        }
        Ok(summary)
    }
}

impl TaskStore for InMemoryStore {
    fn save_task(&self, task: &Task, now: DateTime<Utc>) -> Result<String, StoreError> {
        let content_hash = task_digest(task);
        let definition = task_definition(task)?;
        let mut inner = self.lock();
        inner.task_identities.entry(task.id.clone()).or_insert(now);
        let already_stored = inner
            .task_versions
            .get(&task.id)
            .is_some_and(|versions| versions.contains_key(&content_hash));
        if !already_stored {
            inner.task_seq += 1;
            let version = TaskVersion {
                definition,
                created_at: now,
                seq: inner.task_seq,
            };
            inner
                .task_versions
                .entry(task.id.clone())
                .or_default()
                .insert(content_hash.clone(), version);
        }
        Ok(content_hash)
    }

    fn load_task(
        &self,
        task_id: &str,
        content_hash: Option<&str>,
    ) -> Result<Option<Task>, StoreError> {
        let inner = self.lock();
        let Some(versions) = inner.task_versions.get(task_id) else {
            return Ok(None);
        };
        let version = match content_hash {
            Some(hash) => versions.get(hash),
            None => versions.values().max_by_key(|v| (v.created_at, v.seq)),
        };
        version
            .map(|v| assemble_task(task_id, &v.definition))
            .transpose()
    }

    fn load_task_for_run(&self, run_id: &str) -> Result<Option<Task>, StoreError> {
        let (task_id, content_hash) = {
            let inner = self.lock();
            let Some(stored) = inner.lifecycles.get(run_id) else {
                return Ok(None);
            };
            (stored.task_id.clone(), stored.task_content_hash.clone())
        };
        let pinned = (!content_hash.is_empty()).then_some(content_hash.as_str());
        self.load_task(&task_id, pinned)
    }
}

impl DomainEventStore for InMemoryStore {
    fn append_domain_event(
        &self,
        event: &DomainEvent,
        expected_version: u64,
    ) -> Result<Lifecycle, StoreError> {
        let (folded, sequence) = {
            let mut inner = self.lock();
            let folded = match &event.payload {
                DomainEventPayload::LifecycleInitialized(_) => {
                    let seeded = apply(None, event)?;
                    inner.create_lifecycle(&seeded, event.ts)?;
                    seeded
                }
                _ => {
                    let current = inner
                        .load_lifecycle(&event.run_id)
                        .ok_or_else(|| StoreError::lifecycle_not_found(&event.run_id))?;
                    if current.version != expected_version {
                        return Err(StoreError::optimistic_concurrency(
                            &event.run_id,
                            expected_version,
                            current.version,
                        ));
                    }
                    let folded = apply(Some(&current), event)?;
                    let projection = Projection::for_event(event, &folded)?;
                    inner.update_lifecycle(&folded, expected_version)?;
                    inner.apply_projection(&folded.run_id, projection);
                    folded
                }
            };
            let sequence = inner.append_event_row(event);
            (folded, sequence)
        };
        self.notifier.notify(&event.run_id, sequence);
        Ok(folded)
    }

    fn list_domain_events(&self, run_id: &str) -> Result<Vec<DomainEvent>, StoreError> {
        Ok(self.lock().events.get(run_id).cloned().unwrap_or_default())
    }
}

impl AttemptStore for InMemoryStore {
    fn save_attempt(
        &self,
        run_id: &str,
        attempt: &Attempt,
        expected_version: Option<u64>,
    ) -> Result<(), StoreError> {
        let mut inner = self.lock();
        if let Some(expected) = expected_version {
            let stored = inner
                .lifecycles
                .get(run_id)
                .ok_or_else(|| StoreError::lifecycle_not_found(run_id))?;
            if stored.version != expected {
                return Err(StoreError::optimistic_concurrency(
                    run_id,
                    expected,
                    stored.version,
                ));
            }
        }
        inner.upsert_attempt(run_id, attempt);
        Ok(())
    }

    fn load_attempt(&self, run_id: &str, number: u32) -> Result<Option<Attempt>, StoreError> {
        Ok(self
            .lock()
            .attempts
            .get(run_id)
            .and_then(|rows| rows.get(&number))
            .cloned())
    }

    fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError> {
        Ok(self.lock().list_attempts(run_id))
    }
}

impl GraderResultStore for InMemoryStore {
    fn append_grader_result(
        &self,
        result: &GraderResultRecord,
    ) -> Result<GraderResultRecord, StoreError> {
        Ok(self.lock().append_grader_result(result))
    }

    fn list_grader_results(
        &self,
        run_id: &str,
        attempt_number: u32,
    ) -> Result<Vec<GraderResultRecord>, StoreError> {
        let inner = self.lock();
        let mut rows: Vec<GraderResultRecord> = inner
            .grader_results
            .iter()
            .filter(|r| r.run_id == run_id && r.attempt_number == attempt_number)
            .cloned()
            .collect();
        rows.sort_by_key(|r| r.ordinal);
        Ok(rows)
    }
}

fn sort_ledger<T>(rows: &mut [T], key: impl Fn(&T) -> (DateTime<Utc>, Option<i64>)) {
    rows.sort_by_key(|row| key(row));
}

impl LedgerStore for InMemoryStore {
    fn append_transcript(&self, record: &TranscriptRecord) -> Result<TranscriptRecord, StoreError> {
        let mut inner = self.lock();
        inner.ledger_seq += 1;
        let mut stored = record.clone();
        stored.id = Some(inner.ledger_seq);
        inner.transcripts.push(stored.clone());
        Ok(stored)
    }

    fn list_transcripts(&self) -> Result<Vec<TranscriptRecord>, StoreError> {
        let mut rows = self.lock().transcripts.clone();
        sort_ledger(&mut rows, |r| (r.created_at, r.id));
        Ok(rows)
    }

    fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<LedgerEntry, StoreError> {
        let mut inner = self.lock();
        inner.ledger_seq += 1;
        let mut stored = entry.clone();
        stored.id = Some(inner.ledger_seq);
        inner.ledger.push(stored.clone());
        Ok(stored)
    }

    fn list_ledger_entries(&self, filter: &LedgerFilter) -> Result<Vec<LedgerEntry>, StoreError> {
        let mut rows: Vec<LedgerEntry> = self
            .lock()
            .ledger
            .iter()
            .filter(|e| filter.matches(e))
            .cloned()
            .collect();
        sort_ledger(&mut rows, |e| (e.at, e.id));
        Ok(keep_newest(rows, filter))
    }
}

impl ControlCommandStore for InMemoryStore {
    fn enqueue_command(
        &self,
        run_id: &str,
        kind: &str,
        payload: JsonObject,
        now: DateTime<Utc>,
    ) -> Result<ControlCommandRecord, StoreError> {
        let mut inner = self.lock();
        inner.control_command_seq += 1;
        let mut record = ControlCommandRecord::pending(run_id, kind, payload, now);
        record.id = Some(inner.control_command_seq);
        inner.control_commands.push(record.clone());
        Ok(record)
    }

    fn claim_commands(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<ControlCommandRecord>, StoreError> {
        let mut inner = self.lock();
        let claimed: Vec<ControlCommandRecord> = inner
            .control_commands
            .iter_mut()
            .filter(|c| c.run_id == run_id && c.is_pending())
            .map(|c| {
                c.claimed_at = Some(now);
                c.clone()
            })
            .collect();
        Ok(claimed)
    }

    fn delete_command(&self, command_id: i64) -> Result<(), StoreError> {
        self.lock()
            .control_commands
            .retain(|c| c.id != Some(command_id));
        Ok(())
    }

    fn pending_commands(&self, run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError> {
        Ok(self
            .lock()
            .control_commands
            .iter()
            .filter(|c| c.run_id == run_id && c.is_pending())
            .cloned()
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::Status;
    use crate::store::HarnessStore;
    use std::time::Duration;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_780_000_000 + secs, 0).unwrap()
    }

    #[test]
    fn two_stores_have_independent_state() {
        let s1 = InMemoryStore::new();
        let s2 = InMemoryStore::new();
        s1.create_lifecycle(&Lifecycle::new("t").with_run_id("shared"))
            .unwrap();
        assert!(s1.load_lifecycle("shared").unwrap().is_some());
        assert!(s2.load_lifecycle("shared").unwrap().is_none());
    }

    #[test]
    fn blocked_requires_json_round_trips_through_the_row_copy() {
        let store = InMemoryStore::new();
        let payload = r#"[{"type": "env_var_set", "name": "EXAMPLE"}]"#;
        let mut lc = Lifecycle::new("t").with_run_id("r1");
        lc.blocked_requires_json = Some(payload.to_owned());
        store.create_lifecycle(&lc).unwrap();
        let loaded = store.load_lifecycle("r1").unwrap().unwrap();
        assert_eq!(loaded.blocked_requires_json.as_deref(), Some(payload));

        store
            .create_lifecycle(&Lifecycle::new("t").with_run_id("r2"))
            .unwrap();
        assert_eq!(
            store
                .load_lifecycle("r2")
                .unwrap()
                .unwrap()
                .blocked_requires_json,
            None
        );

        let mut cleared = loaded;
        cleared
            .transition_to(Status::Ready, "", Some(at(1)))
            .unwrap();
        cleared.blocked_requires_json = None;
        store.update_lifecycle(&cleared, 1).unwrap();
        assert_eq!(
            store
                .load_lifecycle("r1")
                .unwrap()
                .unwrap()
                .blocked_requires_json,
            None
        );
    }

    #[test]
    fn is_usable_as_shared_harness_store() {
        let shared: Arc<dyn HarnessStore> = Arc::new(InMemoryStore::new());
        let worker = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                shared
                    .create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
                    .unwrap();
            })
        };
        worker.join().unwrap();
        assert!(shared.load_lifecycle("r1").unwrap().is_some());
    }

    #[test]
    fn append_signals_the_shared_notifier_with_the_committed_sequence() {
        let notifier = Arc::new(RunNotifier::new());
        let store = InMemoryStore::with_notifier(Arc::clone(&notifier));
        let seed = DomainEvent::new(
            "r1",
            at(0),
            DomainEventPayload::LifecycleInitialized(crate::events::LifecycleInitialized {
                task_id: "t".into(),
                ..Default::default()
            }),
        );
        store.append_domain_event(&seed, 0).unwrap();
        assert_eq!(notifier.watermark("r1"), 1);
        assert_eq!(store.notifier().wait("r1", 0, Duration::from_millis(1)), 1);
        assert!(Arc::ptr_eq(store.notifier(), &notifier));
    }

    #[test]
    fn debug_output_summarizes_row_counts() {
        let store = InMemoryStore::new();
        assert!(format!("{store:?}").contains("lifecycles: 0"));
    }
}
