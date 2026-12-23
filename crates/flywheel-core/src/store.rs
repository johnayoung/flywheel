use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::sync::Arc;

use crate::event_serde::EventSerdeError;
use crate::events::{DomainEvent, DomainEventKind, EventReplayError};
use crate::lifecycle::{Attempt, Lifecycle, Status, estimate_mark};
use crate::task::{GraderType, Task};

pub const CURRENT_SCHEMA_VERSION: u32 = 15;

pub const OLDEST_UPGRADABLE_SCHEMA_VERSION: u32 = 11;

pub const DEFAULT_PARTITION: &str = "default";

pub const UPGRADE_COMMAND: &str = "fw db upgrade";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreConflictError {
    #[error(
        "lifecycle {run_id:?}: expected version {expected_version}, stored version {actual_version}"
    )]
    OptimisticConcurrency {
        run_id: String,
        expected_version: u64,
        actual_version: u64,
    },
    #[error("lifecycle {run_id:?} already exists")]
    LifecycleAlreadyExists { run_id: String },
    #[error("lifecycle {run_id:?} not found")]
    LifecycleNotFound { run_id: String },
}

impl StoreConflictError {
    pub fn run_id(&self) -> &str {
        match self {
            StoreConflictError::OptimisticConcurrency { run_id, .. }
            | StoreConflictError::LifecycleAlreadyExists { run_id }
            | StoreConflictError::LifecycleNotFound { run_id } => run_id,
        }
    }
}

pub fn schema_version_message(
    label: &str,
    table: &str,
    observed: Option<u32>,
    expected: u32,
) -> String {
    match observed {
        Some(v) if v < expected => format!(
            "{label} schema is behind: {table}={v}, this flywheel expects {expected}; \
             run `{UPGRADE_COMMAND}` to migrate it in place"
        ),
        Some(v) => format!(
            "{label} schema is newer than this flywheel: {table}={v}, this flywheel expects \
             {expected}; it was written by a newer flywheel, so upgrade flywheel to open it"
        ),
        None => format!(
            "{label} has no readable {table} row (expected {expected}); it is not a flywheel \
             store or it is damaged"
        ),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{}",
    schema_version_message("store", "schema_version", *.observed_version, *.expected_version)
)]
pub struct StoreSchemaError {
    pub observed_version: Option<u32>,
    pub expected_version: u32,
}

impl StoreSchemaError {
    pub fn new(observed_version: Option<u32>) -> Self {
        Self {
            observed_version,
            expected_version: CURRENT_SCHEMA_VERSION,
        }
    }

    pub fn is_behind(&self) -> bool {
        self.observed_version
            .is_some_and(|v| v < self.expected_version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaUpgrade {
    pub from: Option<u32>,
    pub to: u32,
    pub partitioned: Vec<String>,
}

impl SchemaUpgrade {
    pub fn is_noop(&self) -> bool {
        self.from == Some(self.to) && self.partitioned.is_empty()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(transparent)]
    Conflict(#[from] StoreConflictError),
    #[error(transparent)]
    Schema(#[from] StoreSchemaError),
    #[error(transparent)]
    Replay(#[from] EventReplayError),
    #[error(transparent)]
    EventSerde(#[from] EventSerdeError),
    #[error("store json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store io: {0}")]
    Io(#[from] std::io::Error),
    #[error("store backend: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync + 'static>),
}

impl StoreError {
    pub fn backend(err: impl std::error::Error + Send + Sync + 'static) -> Self {
        StoreError::Backend(Box::new(err))
    }

    pub fn optimistic_concurrency(
        run_id: impl Into<String>,
        expected_version: u64,
        actual_version: u64,
    ) -> Self {
        StoreConflictError::OptimisticConcurrency {
            run_id: run_id.into(),
            expected_version,
            actual_version,
        }
        .into()
    }

    pub fn lifecycle_already_exists(run_id: impl Into<String>) -> Self {
        StoreConflictError::LifecycleAlreadyExists {
            run_id: run_id.into(),
        }
        .into()
    }

    pub fn lifecycle_not_found(run_id: impl Into<String>) -> Self {
        StoreConflictError::LifecycleNotFound {
            run_id: run_id.into(),
        }
        .into()
    }

    pub fn as_conflict(&self) -> Option<&StoreConflictError> {
        match self {
            StoreError::Conflict(c) => Some(c),
            _ => None,
        }
    }

    pub fn is_schema_mismatch(&self) -> bool {
        matches!(self, StoreError::Schema(_))
    }
}

pub type JsonObject = Map<String, Value>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    pub run_id: String,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    pub kind: String,
    #[serde(default)]
    pub payload: JsonObject,
    #[serde(default)]
    pub attempt_number: Option<u32>,
    #[serde(default)]
    pub id: Option<i64>,
    #[serde(default)]
    pub sequence: Option<u64>,
}

impl EventRecord {
    pub fn new(run_id: impl Into<String>, ts: DateTime<Utc>, kind: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            ts,
            kind: kind.into(),
            payload: JsonObject::new(),
            attempt_number: None,
            id: None,
            sequence: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SdkMessageRecord {
    pub run_id: String,
    pub attempt_number: u32,
    pub iteration_number: u32,
    pub message_type: String,
    pub payload: JsonObject,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub sequence: Option<u64>,
    #[serde(default)]
    pub id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AuditRecord {
    Event(EventRecord),
    SdkMessage(SdkMessageRecord),
}

impl AuditRecord {
    pub fn run_id(&self) -> &str {
        match self {
            AuditRecord::Event(e) => &e.run_id,
            AuditRecord::SdkMessage(m) => &m.run_id,
        }
    }

    pub fn ts(&self) -> DateTime<Utc> {
        match self {
            AuditRecord::Event(e) => e.ts,
            AuditRecord::SdkMessage(m) => m.ts,
        }
    }

    pub fn sequence(&self) -> Option<u64> {
        match self {
            AuditRecord::Event(e) => e.sequence,
            AuditRecord::SdkMessage(m) => m.sequence,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryRecord {
    pub run_id: String,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    pub kind: String,
    #[serde(default)]
    pub payload: JsonObject,
    #[serde(default)]
    pub attempt_number: Option<u32>,
    #[serde(default)]
    pub iteration_number: Option<u32>,
}

impl TelemetryRecord {
    pub fn new(run_id: impl Into<String>, ts: DateTime<Utc>, kind: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            ts,
            kind: kind.into(),
            payload: JsonObject::new(),
            attempt_number: None,
            iteration_number: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraderResultRecord {
    pub run_id: String,
    pub attempt_number: u32,
    pub ordinal: u32,
    pub grader_type: GraderType,
    pub grader_spec: JsonObject,
    pub passed: bool,
    pub duration_ms: u64,
    pub payload: JsonObject,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub grader_name: Option<String>,
    #[serde(default)]
    pub id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptRecord {
    pub run_id: String,
    pub uri: String,
    pub sha256: String,
    pub bytes: u64,
    #[serde(with = "crate::event_serde::timestamp")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerEntry {
    pub kind: String,
    #[serde(with = "crate::event_serde::timestamp")]
    pub at: DateTime<Utc>,
    #[serde(default)]
    pub run_id: Option<String>,
    pub payload: JsonObject,
    #[serde(default)]
    pub id: Option<i64>,
}

impl LedgerEntry {
    pub fn new(kind: impl Into<String>, at: DateTime<Utc>, payload: JsonObject) -> Self {
        Self {
            kind: kind.into(),
            at,
            run_id: None,
            payload,
            id: None,
        }
    }

    pub fn with_run_id(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerFilter {
    pub kind_prefix: Option<String>,
    pub newest: Option<usize>,
}

impl LedgerFilter {
    pub fn kind_prefix(prefix: impl Into<String>) -> Self {
        Self {
            kind_prefix: Some(prefix.into()),
            newest: None,
        }
    }

    pub fn with_newest(mut self, n: usize) -> Self {
        self.newest = Some(n);
        self
    }

    pub fn matches(&self, entry: &LedgerEntry) -> bool {
        self.kind_prefix
            .as_deref()
            .is_none_or(|prefix| entry.kind.starts_with(prefix))
    }
}

pub fn keep_newest<T>(mut rows: Vec<T>, filter: &LedgerFilter) -> Vec<T> {
    if let Some(n) = filter.newest
        && rows.len() > n
    {
        rows.drain(..rows.len() - n);
    }
    rows
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlCommandRecord {
    pub run_id: String,
    pub kind: String,
    pub payload: JsonObject,
    #[serde(with = "crate::event_serde::timestamp")]
    pub enqueued_at: DateTime<Utc>,
    #[serde(default, with = "crate::event_serde::optional_timestamp")]
    pub claimed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub id: Option<i64>,
}

impl ControlCommandRecord {
    pub fn pending(
        run_id: impl Into<String>,
        kind: impl Into<String>,
        payload: JsonObject,
        enqueued_at: DateTime<Utc>,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            kind: kind.into(),
            payload,
            enqueued_at,
            claimed_at: None,
            id: None,
        }
    }

    pub fn is_pending(&self) -> bool {
        self.claimed_at.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DegradedSpaceRecord {
    pub path: String,
    pub free_bytes: u64,
    pub free_inodes: u64,
    pub min_free_bytes: u64,
    pub min_free_inodes: u64,
    pub below_bytes: bool,
    pub below_inodes: bool,
    #[serde(with = "crate::event_serde::timestamp")]
    pub ts: DateTime<Utc>,
    #[serde(default)]
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SpendSummary {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
}

impl SpendSummary {
    pub fn add_attempt(&mut self, attempt: &Attempt) {
        self.input_tokens += attempt.input_tokens;
        self.output_tokens += attempt.output_tokens;
        self.cache_creation_tokens += attempt.cache_creation_input_tokens;
        self.cache_read_tokens += attempt.cache_read_input_tokens;
        self.total_cost_usd += attempt.total_cost_usd;
        self.cost_estimated |= attempt.cost_estimated();
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_creation_tokens + self.cache_read_tokens
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpendWindow {
    pub since: Option<DateTime<Utc>>,
    pub until: Option<DateTime<Utc>>,
}

impl SpendWindow {
    pub const UNBOUNDED: SpendWindow = SpendWindow {
        since: None,
        until: None,
    };

    pub fn is_unbounded(&self) -> bool {
        self.since.is_none() && self.until.is_none()
    }

    pub fn includes(&self, last_activity_at: Option<DateTime<Utc>>) -> bool {
        if self.is_unbounded() {
            return true;
        }
        let Some(activity) = last_activity_at else {
            return false;
        };
        if self.since.is_some_and(|since| activity < since) {
            return false;
        }
        if self.until.is_some_and(|until| activity >= until) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleFilter {
    pub statuses: Option<Vec<Status>>,
    pub task_id: Option<String>,
    pub task_ids: Option<Vec<String>>,
    pub limit: Option<usize>,
}

impl LifecycleFilter {
    #[must_use]
    pub fn with_statuses(mut self, statuses: impl IntoIterator<Item = Status>) -> Self {
        self.statuses = Some(statuses.into_iter().collect());
        self
    }

    #[must_use]
    pub fn with_task_id(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    #[must_use]
    pub fn with_task_ids<I, T>(mut self, task_ids: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<String>,
    {
        self.task_ids = Some(task_ids.into_iter().map(Into::into).collect());
        self
    }

    #[must_use]
    pub fn with_limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn matches(&self, lifecycle: &Lifecycle) -> bool {
        if let Some(statuses) = &self.statuses
            && !statuses.contains(&lifecycle.status)
        {
            return false;
        }
        if let Some(task_id) = &self.task_id
            && task_id != &lifecycle.task_id
        {
            return false;
        }
        if let Some(task_ids) = &self.task_ids
            && !task_ids.contains(&lifecycle.task_id)
        {
            return false;
        }
        true
    }
}

pub trait LifecycleStore {
    fn create_lifecycle(&self, lifecycle: &Lifecycle) -> Result<(), StoreError>;

    fn update_lifecycle(
        &self,
        lifecycle: &Lifecycle,
        expected_version: u64,
    ) -> Result<(), StoreError>;

    fn load_lifecycle(&self, run_id: &str) -> Result<Option<Lifecycle>, StoreError>;

    fn list_lifecycles(&self, filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError>;

    fn summarize_spend(&self, window: &SpendWindow) -> Result<SpendSummary, StoreError>;
}

pub trait TaskStore {
    fn save_task(&self, task: &Task, now: DateTime<Utc>) -> Result<String, StoreError>;

    fn load_task(
        &self,
        task_id: &str,
        content_hash: Option<&str>,
    ) -> Result<Option<Task>, StoreError>;

    fn load_task_for_run(&self, run_id: &str) -> Result<Option<Task>, StoreError>;
}

pub trait DomainEventStore {
    fn append_domain_event(
        &self,
        event: &DomainEvent,
        expected_version: u64,
    ) -> Result<Lifecycle, StoreError>;

    fn list_domain_events(&self, run_id: &str) -> Result<Vec<DomainEvent>, StoreError>;

    fn latest_domain_event_of_kind(
        &self,
        run_id: &str,
        kind: DomainEventKind,
    ) -> Result<Option<DomainEvent>, StoreError> {
        Ok(self
            .list_domain_events(run_id)?
            .into_iter()
            .rev()
            .find(|event| event.kind() == kind))
    }
}

pub trait AttemptStore {
    fn save_attempt(
        &self,
        run_id: &str,
        attempt: &Attempt,
        expected_version: Option<u64>,
    ) -> Result<(), StoreError>;

    fn load_attempt(&self, run_id: &str, number: u32) -> Result<Option<Attempt>, StoreError>;

    fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError>;
}

pub trait TelemetrySink {
    fn append_telemetry(&self, record: &TelemetryRecord) -> Result<(), StoreError>;
}

pub trait GraderResultStore {
    fn append_grader_result(
        &self,
        result: &GraderResultRecord,
    ) -> Result<GraderResultRecord, StoreError>;

    fn list_grader_results(
        &self,
        run_id: &str,
        attempt_number: u32,
    ) -> Result<Vec<GraderResultRecord>, StoreError>;
}

pub trait ControlCommandStore {
    fn enqueue_command(
        &self,
        run_id: &str,
        kind: &str,
        payload: JsonObject,
        now: DateTime<Utc>,
    ) -> Result<ControlCommandRecord, StoreError>;

    fn claim_commands(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<ControlCommandRecord>, StoreError>;

    fn delete_command(&self, command_id: i64) -> Result<(), StoreError>;

    fn pending_commands(&self, run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError>;
}

pub trait LedgerStore {
    fn append_transcript(&self, record: &TranscriptRecord) -> Result<TranscriptRecord, StoreError>;

    fn list_transcripts(&self) -> Result<Vec<TranscriptRecord>, StoreError>;

    fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<LedgerEntry, StoreError>;

    fn list_ledger_entries(&self, filter: &LedgerFilter) -> Result<Vec<LedgerEntry>, StoreError>;
}

pub trait HarnessStore:
    LifecycleStore
    + TaskStore
    + DomainEventStore
    + AttemptStore
    + GraderResultStore
    + ControlCommandStore
    + LedgerStore
    + Send
    + Sync
{
}

impl<T> HarnessStore for T where
    T: LifecycleStore
        + TaskStore
        + DomainEventStore
        + AttemptStore
        + GraderResultStore
        + ControlCommandStore
        + LedgerStore
        + Send
        + Sync
        + ?Sized
{
}

macro_rules! forward_store_traits {
    ($($ptr:ident),* $(,)?) => {$(
        impl<S: LifecycleStore + ?Sized> LifecycleStore for $ptr<S> {
            fn create_lifecycle(&self, lifecycle: &Lifecycle) -> Result<(), StoreError> {
                (**self).create_lifecycle(lifecycle)
            }
            fn update_lifecycle(&self, lifecycle: &Lifecycle, expected_version: u64) -> Result<(), StoreError> {
                (**self).update_lifecycle(lifecycle, expected_version)
            }
            fn load_lifecycle(&self, run_id: &str) -> Result<Option<Lifecycle>, StoreError> {
                (**self).load_lifecycle(run_id)
            }
            fn list_lifecycles(&self, filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError> {
                (**self).list_lifecycles(filter)
            }
            fn summarize_spend(&self, window: &SpendWindow) -> Result<SpendSummary, StoreError> {
                (**self).summarize_spend(window)
            }
        }

        impl<S: TaskStore + ?Sized> TaskStore for $ptr<S> {
            fn save_task(&self, task: &Task, now: DateTime<Utc>) -> Result<String, StoreError> {
                (**self).save_task(task, now)
            }
            fn load_task(&self, task_id: &str, content_hash: Option<&str>) -> Result<Option<Task>, StoreError> {
                (**self).load_task(task_id, content_hash)
            }
            fn load_task_for_run(&self, run_id: &str) -> Result<Option<Task>, StoreError> {
                (**self).load_task_for_run(run_id)
            }
        }

        impl<S: DomainEventStore + ?Sized> DomainEventStore for $ptr<S> {
            fn append_domain_event(&self, event: &DomainEvent, expected_version: u64) -> Result<Lifecycle, StoreError> {
                (**self).append_domain_event(event, expected_version)
            }
            fn list_domain_events(&self, run_id: &str) -> Result<Vec<DomainEvent>, StoreError> {
                (**self).list_domain_events(run_id)
            }
            fn latest_domain_event_of_kind(&self, run_id: &str, kind: DomainEventKind) -> Result<Option<DomainEvent>, StoreError> {
                (**self).latest_domain_event_of_kind(run_id, kind)
            }
        }

        impl<S: AttemptStore + ?Sized> AttemptStore for $ptr<S> {
            fn save_attempt(&self, run_id: &str, attempt: &Attempt, expected_version: Option<u64>) -> Result<(), StoreError> {
                (**self).save_attempt(run_id, attempt, expected_version)
            }
            fn load_attempt(&self, run_id: &str, number: u32) -> Result<Option<Attempt>, StoreError> {
                (**self).load_attempt(run_id, number)
            }
            fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError> {
                (**self).list_attempts(run_id)
            }
        }

        impl<S: TelemetrySink + ?Sized> TelemetrySink for $ptr<S> {
            fn append_telemetry(&self, record: &TelemetryRecord) -> Result<(), StoreError> {
                (**self).append_telemetry(record)
            }
        }

        impl<S: GraderResultStore + ?Sized> GraderResultStore for $ptr<S> {
            fn append_grader_result(&self, result: &GraderResultRecord) -> Result<GraderResultRecord, StoreError> {
                (**self).append_grader_result(result)
            }
            fn list_grader_results(&self, run_id: &str, attempt_number: u32) -> Result<Vec<GraderResultRecord>, StoreError> {
                (**self).list_grader_results(run_id, attempt_number)
            }
        }

        impl<S: ControlCommandStore + ?Sized> ControlCommandStore for $ptr<S> {
            fn enqueue_command(
                &self,
                run_id: &str,
                kind: &str,
                payload: JsonObject,
                now: DateTime<Utc>,
            ) -> Result<ControlCommandRecord, StoreError> {
                (**self).enqueue_command(run_id, kind, payload, now)
            }
            fn claim_commands(&self, run_id: &str, now: DateTime<Utc>) -> Result<Vec<ControlCommandRecord>, StoreError> {
                (**self).claim_commands(run_id, now)
            }
            fn delete_command(&self, command_id: i64) -> Result<(), StoreError> {
                (**self).delete_command(command_id)
            }
            fn pending_commands(&self, run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError> {
                (**self).pending_commands(run_id)
            }
        }
        impl<S: LedgerStore + ?Sized> LedgerStore for $ptr<S> {
            fn append_transcript(&self, record: &TranscriptRecord) -> Result<TranscriptRecord, StoreError> {
                (**self).append_transcript(record)
            }
            fn list_transcripts(&self) -> Result<Vec<TranscriptRecord>, StoreError> {
                (**self).list_transcripts()
            }
            fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<LedgerEntry, StoreError> {
                (**self).append_ledger_entry(entry)
            }
            fn list_ledger_entries(&self, filter: &LedgerFilter) -> Result<Vec<LedgerEntry>, StoreError> {
                (**self).list_ledger_entries(filter)
            }
        }
    )*};
}

forward_store_traits!(Box, Arc);

impl fmt::Display for SpendSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "in={} out={} cache_create={} cache_read={} cost_usd={}{:.4}",
            self.input_tokens,
            self.output_tokens,
            self.cache_creation_tokens,
            self.cache_read_tokens,
            estimate_mark(self.cost_estimated, self.total_cost_usd),
            self.total_cost_usd
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{DomainEventPayload, LifecycleInitialized, replay};
    use serde_json::json;
    use std::sync::Mutex;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_780_000_000 + secs, 0).unwrap()
    }

    #[derive(Default)]
    struct MemoryStore {
        lifecycles: Mutex<Vec<Lifecycle>>,
        tasks: Mutex<Vec<(String, Task)>>,
        events: Mutex<Vec<DomainEvent>>,
        graders: Mutex<Vec<GraderResultRecord>>,
        commands: Mutex<Vec<ControlCommandRecord>>,
        telemetry: Mutex<Vec<TelemetryRecord>>,
        transcripts: Mutex<Vec<TranscriptRecord>>,
        ledger: Mutex<Vec<LedgerEntry>>,
    }

    impl LedgerStore for MemoryStore {
        fn append_transcript(
            &self,
            record: &TranscriptRecord,
        ) -> Result<TranscriptRecord, StoreError> {
            let mut rows = self.transcripts.lock().unwrap();
            let mut stored = record.clone();
            stored.id = Some(i64::try_from(rows.len()).unwrap() + 1);
            rows.push(stored.clone());
            Ok(stored)
        }
        fn list_transcripts(&self) -> Result<Vec<TranscriptRecord>, StoreError> {
            Ok(self.transcripts.lock().unwrap().clone())
        }
        fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<LedgerEntry, StoreError> {
            let mut rows = self.ledger.lock().unwrap();
            let mut stored = entry.clone();
            stored.id = Some(i64::try_from(rows.len()).unwrap() + 1);
            rows.push(stored.clone());
            Ok(stored)
        }
        fn list_ledger_entries(
            &self,
            filter: &LedgerFilter,
        ) -> Result<Vec<LedgerEntry>, StoreError> {
            let rows: Vec<LedgerEntry> = self
                .ledger
                .lock()
                .unwrap()
                .iter()
                .filter(|e| filter.matches(e))
                .cloned()
                .collect();
            Ok(keep_newest(rows, filter))
        }
    }

    impl LifecycleStore for MemoryStore {
        fn create_lifecycle(&self, lifecycle: &Lifecycle) -> Result<(), StoreError> {
            let mut rows = self.lifecycles.lock().unwrap();
            if rows.iter().any(|r| r.run_id == lifecycle.run_id) {
                return Err(StoreError::lifecycle_already_exists(&lifecycle.run_id));
            }
            rows.push(lifecycle.clone());
            Ok(())
        }
        fn update_lifecycle(
            &self,
            lifecycle: &Lifecycle,
            expected_version: u64,
        ) -> Result<(), StoreError> {
            let mut rows = self.lifecycles.lock().unwrap();
            let row = rows
                .iter_mut()
                .find(|r| r.run_id == lifecycle.run_id)
                .ok_or_else(|| StoreError::lifecycle_not_found(&lifecycle.run_id))?;
            if row.version != expected_version {
                return Err(StoreError::optimistic_concurrency(
                    &lifecycle.run_id,
                    expected_version,
                    row.version,
                ));
            }
            *row = lifecycle.clone();
            Ok(())
        }
        fn load_lifecycle(&self, run_id: &str) -> Result<Option<Lifecycle>, StoreError> {
            Ok(self
                .lifecycles
                .lock()
                .unwrap()
                .iter()
                .find(|r| r.run_id == run_id)
                .cloned())
        }
        fn list_lifecycles(&self, filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError> {
            let mut out: Vec<Lifecycle> = self
                .lifecycles
                .lock()
                .unwrap()
                .iter()
                .filter(|l| filter.matches(l))
                .cloned()
                .collect();
            out.sort_by(|a, b| b.run_id.cmp(&a.run_id));
            if let Some(limit) = filter.limit {
                out.truncate(limit);
            }
            Ok(out)
        }
        fn summarize_spend(&self, window: &SpendWindow) -> Result<SpendSummary, StoreError> {
            let mut summary = SpendSummary::default();
            for lifecycle in self.lifecycles.lock().unwrap().iter() {
                for attempt in &lifecycle.attempts {
                    if window.includes(attempt.last_activity_at) {
                        summary.add_attempt(attempt);
                    }
                }
            }
            Ok(summary)
        }
    }

    impl TaskStore for MemoryStore {
        fn save_task(&self, task: &Task, _now: DateTime<Utc>) -> Result<String, StoreError> {
            let digest = format!("digest-{}", task.id);
            let mut rows = self.tasks.lock().unwrap();
            if !rows.iter().any(|(d, t)| d == &digest && t.id == task.id) {
                rows.push((digest.clone(), task.clone()));
            }
            Ok(digest)
        }
        fn load_task(
            &self,
            task_id: &str,
            content_hash: Option<&str>,
        ) -> Result<Option<Task>, StoreError> {
            Ok(self
                .tasks
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|(d, t)| t.id == task_id && content_hash.is_none_or(|h| h == d))
                .map(|(_, t)| t.clone()))
        }
        fn load_task_for_run(&self, run_id: &str) -> Result<Option<Task>, StoreError> {
            match self.load_lifecycle(run_id)? {
                Some(lc) => self.load_task(&lc.task_id, Some(&lc.task_content_hash)),
                None => Ok(None),
            }
        }
    }

    impl DomainEventStore for MemoryStore {
        fn append_domain_event(
            &self,
            event: &DomainEvent,
            expected_version: u64,
        ) -> Result<Lifecycle, StoreError> {
            let current = self.load_lifecycle(&event.run_id)?;
            let folded = match (&event.payload, current) {
                (DomainEventPayload::LifecycleInitialized(_), Some(_)) => {
                    return Err(StoreError::lifecycle_already_exists(&event.run_id));
                }
                (DomainEventPayload::LifecycleInitialized(_), None) => {
                    let seeded = crate::events::apply(None, event)?;
                    self.create_lifecycle(&seeded)?;
                    seeded
                }
                (_, None) => return Err(StoreError::lifecycle_not_found(&event.run_id)),
                (_, Some(current)) => {
                    if current.version != expected_version {
                        return Err(StoreError::optimistic_concurrency(
                            &event.run_id,
                            expected_version,
                            current.version,
                        ));
                    }
                    let folded = crate::events::apply(Some(&current), event)?;
                    self.update_lifecycle(&folded, expected_version)?;
                    folded
                }
            };
            let mut log = self.events.lock().unwrap();
            let sequence = log.iter().filter(|e| e.run_id == event.run_id).count() as u64 + 1;
            let mut stored = event.clone();
            stored.sequence = Some(sequence);
            stored.id = Some(log.len() as i64 + 1);
            log.push(stored);
            Ok(folded)
        }
        fn list_domain_events(&self, run_id: &str) -> Result<Vec<DomainEvent>, StoreError> {
            Ok(self
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.run_id == run_id)
                .cloned()
                .collect())
        }
    }

    impl AttemptStore for MemoryStore {
        fn save_attempt(
            &self,
            run_id: &str,
            attempt: &Attempt,
            expected_version: Option<u64>,
        ) -> Result<(), StoreError> {
            let mut rows = self.lifecycles.lock().unwrap();
            let row = rows
                .iter_mut()
                .find(|r| r.run_id == run_id)
                .ok_or_else(|| StoreError::lifecycle_not_found(run_id))?;
            if let Some(expected) = expected_version
                && row.version != expected
            {
                return Err(StoreError::optimistic_concurrency(
                    run_id,
                    expected,
                    row.version,
                ));
            }
            match row.attempts.iter_mut().find(|a| a.number == attempt.number) {
                Some(existing) => *existing = attempt.clone(),
                None => row.attempts.push(attempt.clone()),
            }
            row.attempts.sort_by_key(|a| a.number);
            Ok(())
        }
        fn load_attempt(&self, run_id: &str, number: u32) -> Result<Option<Attempt>, StoreError> {
            Ok(self
                .list_attempts(run_id)?
                .into_iter()
                .find(|a| a.number == number))
        }
        fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError> {
            Ok(self
                .load_lifecycle(run_id)?
                .map(|l| l.attempts)
                .unwrap_or_default())
        }
    }

    impl TelemetrySink for MemoryStore {
        fn append_telemetry(&self, record: &TelemetryRecord) -> Result<(), StoreError> {
            self.telemetry.lock().unwrap().push(record.clone());
            Ok(())
        }
    }

    impl GraderResultStore for MemoryStore {
        fn append_grader_result(
            &self,
            result: &GraderResultRecord,
        ) -> Result<GraderResultRecord, StoreError> {
            let mut rows = self.graders.lock().unwrap();
            let mut stored = result.clone();
            stored.id = Some(rows.len() as i64 + 1);
            rows.push(stored.clone());
            Ok(stored)
        }
        fn list_grader_results(
            &self,
            run_id: &str,
            attempt_number: u32,
        ) -> Result<Vec<GraderResultRecord>, StoreError> {
            let mut out: Vec<GraderResultRecord> = self
                .graders
                .lock()
                .unwrap()
                .iter()
                .filter(|g| g.run_id == run_id && g.attempt_number == attempt_number)
                .cloned()
                .collect();
            out.sort_by_key(|g| g.ordinal);
            Ok(out)
        }
    }

    impl ControlCommandStore for MemoryStore {
        fn enqueue_command(
            &self,
            run_id: &str,
            kind: &str,
            payload: JsonObject,
            now: DateTime<Utc>,
        ) -> Result<ControlCommandRecord, StoreError> {
            let mut rows = self.commands.lock().unwrap();
            let mut record = ControlCommandRecord::pending(run_id, kind, payload, now);
            record.id = Some(rows.iter().filter_map(|c| c.id).max().unwrap_or(0) + 1);
            rows.push(record.clone());
            Ok(record)
        }
        fn claim_commands(
            &self,
            run_id: &str,
            now: DateTime<Utc>,
        ) -> Result<Vec<ControlCommandRecord>, StoreError> {
            let mut rows = self.commands.lock().unwrap();
            let mut claimed = Vec::new();
            for row in rows
                .iter_mut()
                .filter(|c| c.run_id == run_id && c.is_pending())
            {
                row.claimed_at = Some(now);
                claimed.push(row.clone());
            }
            claimed.sort_by_key(|c| c.id);
            Ok(claimed)
        }
        fn delete_command(&self, command_id: i64) -> Result<(), StoreError> {
            self.commands
                .lock()
                .unwrap()
                .retain(|c| c.id != Some(command_id));
            Ok(())
        }
        fn pending_commands(&self, run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError> {
            let mut rows: Vec<ControlCommandRecord> = self
                .commands
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.run_id == run_id && c.is_pending())
                .cloned()
                .collect();
            rows.sort_by_key(|c| c.id);
            Ok(rows)
        }
    }

    fn seed_event(run_id: &str, task_id: &str) -> DomainEvent {
        DomainEvent::new(
            run_id,
            at(0),
            DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
                task_id: task_id.into(),
                ..LifecycleInitialized::default()
            }),
        )
    }

    fn transition(run_id: &str, secs: i64, target: Status) -> DomainEvent {
        DomainEvent::new(
            run_id,
            at(secs),
            DomainEventPayload::TransitionedTo(crate::events::TransitionedTo {
                target,
                error: String::new(),
            }),
        )
    }

    fn uses_dyn(store: &dyn HarnessStore) -> Result<Lifecycle, StoreError> {
        let seeded = store.append_domain_event(&seed_event("run-1", "task-1"), 0)?;
        store.append_domain_event(&transition("run-1", 1, Status::Ready), seeded.version)
    }

    #[test]
    fn blanket_harness_store_works_through_box_and_arc() {
        let boxed: Box<dyn HarnessStore> = Box::new(MemoryStore::default());
        let ready = uses_dyn(boxed.as_ref()).unwrap();
        assert_eq!(ready.status, Status::Ready);
        assert_eq!(ready.version, 2);
        let events = boxed.list_domain_events("run-1").unwrap();
        assert_eq!(
            events.iter().map(|e| e.sequence).collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert_eq!(replay(&events).unwrap(), ready);

        let shared: Arc<dyn HarnessStore> = Arc::new(MemoryStore::default());
        let via_arc = uses_dyn(&shared).unwrap();
        assert_eq!(via_arc.status, Status::Ready);
        fn takes_impl(store: impl HarnessStore) -> Result<Option<Lifecycle>, StoreError> {
            store.load_lifecycle("run-1")
        }
        assert!(takes_impl(shared.clone()).unwrap().is_some());
        assert!(takes_impl(boxed).unwrap().is_some());
    }

    #[test]
    fn conflict_signals_carry_structured_detail() {
        let store = MemoryStore::default();
        let seeded = store
            .append_domain_event(&seed_event("run-1", "task-1"), 0)
            .unwrap();
        let dup = store
            .append_domain_event(&seed_event("run-1", "task-1"), 0)
            .unwrap_err();
        assert_eq!(
            dup.as_conflict(),
            Some(&StoreConflictError::LifecycleAlreadyExists {
                run_id: "run-1".into()
            })
        );
        assert_eq!(dup.to_string(), "lifecycle \"run-1\" already exists");

        let stale = store
            .append_domain_event(&transition("run-1", 1, Status::Ready), seeded.version + 5)
            .unwrap_err();
        assert_eq!(
            stale.as_conflict(),
            Some(&StoreConflictError::OptimisticConcurrency {
                run_id: "run-1".into(),
                expected_version: 6,
                actual_version: 1,
            })
        );
        assert_eq!(
            stale.to_string(),
            "lifecycle \"run-1\": expected version 6, stored version 1"
        );
        assert_eq!(stale.as_conflict().unwrap().run_id(), "run-1");

        let missing = store
            .append_domain_event(&transition("run-9", 1, Status::Ready), 1)
            .unwrap_err();
        assert_eq!(
            missing.as_conflict(),
            Some(&StoreConflictError::LifecycleNotFound {
                run_id: "run-9".into()
            })
        );
        assert!(!missing.is_schema_mismatch());

        let illegal = store
            .append_domain_event(&transition("run-1", 1, Status::Done), seeded.version)
            .unwrap_err();
        assert!(matches!(illegal, StoreError::Replay(_)));
    }

    #[test]
    fn schema_error_message_and_fields() {
        let behind = StoreSchemaError::new(Some(12));
        assert_eq!(behind.observed_version, Some(12));
        assert_eq!(behind.expected_version, CURRENT_SCHEMA_VERSION);
        assert!(behind.is_behind());
        assert_eq!(
            behind.to_string(),
            "store schema is behind: schema_version=12, this flywheel expects 15; \
             run `fw db upgrade` to migrate it in place"
        );
        let ahead = StoreSchemaError::new(Some(99));
        assert!(!ahead.is_behind());
        assert!(ahead.to_string().contains("newer flywheel"), "{ahead}");
        assert!(!ahead.to_string().contains("fw db upgrade"));
        let unknown = StoreSchemaError::new(None);
        assert!(!unknown.is_behind());
        assert_eq!(
            unknown.to_string(),
            "store has no readable schema_version row (expected 15); it is not a flywheel \
             store or it is damaged"
        );
        let wrapped: StoreError = unknown.into();
        assert!(wrapped.is_schema_mismatch());
        assert_eq!(CURRENT_SCHEMA_VERSION, 15);
    }

    #[test]
    fn backend_errors_keep_their_source() {
        let err = StoreError::backend(std::io::Error::other("disk on fire"));
        assert_eq!(err.to_string(), "store backend: disk on fire");
        assert!(std::error::Error::source(&err).is_some());
        let io: StoreError = std::io::Error::other("enospc").into();
        assert!(matches!(io, StoreError::Io(_)));
    }

    #[test]
    fn spend_window_predicate_is_half_open_and_excludes_unknown_activity() {
        let window = SpendWindow {
            since: Some(at(10)),
            until: Some(at(20)),
        };
        assert!(window.includes(Some(at(10))));
        assert!(window.includes(Some(at(19))));
        assert!(!window.includes(Some(at(20))));
        assert!(!window.includes(Some(at(9))));
        assert!(!window.includes(None));
        assert!(SpendWindow::UNBOUNDED.includes(None));
        assert!(
            SpendWindow {
                since: Some(at(10)),
                until: None
            }
            .includes(Some(at(10)))
        );
        assert!(
            !SpendWindow {
                since: None,
                until: Some(at(10))
            }
            .includes(None)
        );
    }

    #[test]
    fn summarize_spend_sums_attempts_and_respects_window() {
        let store = MemoryStore::default();
        store
            .append_domain_event(&seed_event("run-1", "task-1"), 0)
            .unwrap();
        let mut early = Attempt::new(1, at(0), "run-1");
        early.input_tokens = 10;
        early.output_tokens = 5;
        early.cache_creation_input_tokens = 2;
        early.cache_read_input_tokens = 1;
        early.total_cost_usd = 0.5;
        early.last_activity_at = Some(at(5));
        let mut unknown = Attempt::new(2, at(0), "run-1");
        unknown.input_tokens = 100;
        unknown.total_cost_usd = 1.0;
        store.save_attempt("run-1", &early, Some(1)).unwrap();
        store.save_attempt("run-1", &unknown, None).unwrap();

        let grand = store.summarize_spend(&SpendWindow::UNBOUNDED).unwrap();
        assert_eq!(grand.input_tokens, 110);
        assert_eq!(grand.total_tokens(), 118);
        assert!((grand.total_cost_usd - 1.5).abs() < f64::EPSILON);

        let windowed = store
            .summarize_spend(&SpendWindow {
                since: Some(at(0)),
                until: Some(at(6)),
            })
            .unwrap();
        assert_eq!(windowed.input_tokens, 10);
        assert_eq!(windowed.cache_creation_tokens, 2);
        let empty = store
            .summarize_spend(&SpendWindow {
                since: Some(at(100)),
                until: None,
            })
            .unwrap();
        assert_eq!(empty, SpendSummary::default());

        let stale = store.save_attempt("run-1", &early, Some(7)).unwrap_err();
        assert!(matches!(
            stale.as_conflict(),
            Some(StoreConflictError::OptimisticConcurrency {
                expected_version: 7,
                actual_version: 1,
                ..
            })
        ));
    }

    #[test]
    fn lifecycle_filter_composes_with_and() {
        let mut lc = Lifecycle::new("task-1");
        lc.status = Status::Ready;
        assert!(LifecycleFilter::default().matches(&lc));
        assert!(
            LifecycleFilter::default()
                .with_statuses([Status::Ready, Status::Running])
                .matches(&lc)
        );
        assert!(
            !LifecycleFilter::default()
                .with_statuses([Status::Running])
                .matches(&lc)
        );
        assert!(!LifecycleFilter::default().with_statuses([]).matches(&lc));
        assert!(
            LifecycleFilter::default()
                .with_task_id("task-1")
                .matches(&lc)
        );
        assert!(
            !LifecycleFilter::default()
                .with_task_id("task-2")
                .matches(&lc)
        );
        assert!(
            !LifecycleFilter::default()
                .with_statuses([Status::Ready])
                .with_task_id("task-2")
                .matches(&lc)
        );
    }

    #[test]
    fn control_commands_claim_once_in_enqueue_order() {
        let store = MemoryStore::default();
        let first = store
            .enqueue_command(
                "run-1",
                "say",
                json!({"text": "focus"}).as_object().unwrap().clone(),
                at(1),
            )
            .unwrap();
        let second = store
            .enqueue_command("run-1", "interrupt", JsonObject::new(), at(2))
            .unwrap();
        assert_eq!(first.id, Some(1));
        assert_eq!(second.id, Some(2));
        assert!(first.is_pending());
        assert_eq!(first.enqueued_at, at(1));

        let claimed = store.claim_commands("run-1", at(3)).unwrap();
        assert_eq!(
            claimed.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );
        assert!(claimed.iter().all(|c| c.claimed_at == Some(at(3))));
        assert!(store.claim_commands("run-1", at(4)).unwrap().is_empty());
        assert!(store.claim_commands("run-other", at(4)).unwrap().is_empty());

        store.delete_command(1).unwrap();
        store.delete_command(99).unwrap();
        assert_eq!(store.commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn grader_results_append_and_list_in_ordinal_order() {
        let store = MemoryStore::default();
        let receipt = |ordinal: u32| GraderResultRecord {
            run_id: "run-1".into(),
            attempt_number: 1,
            ordinal,
            grader_type: GraderType::Command,
            grader_spec: json!({"type": "command", "run": "true"})
                .as_object()
                .unwrap()
                .clone(),
            passed: true,
            duration_ms: 12,
            payload: json!({"exit_code": 0}).as_object().unwrap().clone(),
            ts: at(0),
            grader_name: None,
            id: None,
        };
        let second = store.append_grader_result(&receipt(1)).unwrap();
        let first = store.append_grader_result(&receipt(0)).unwrap();
        assert_eq!(second.id, Some(1));
        assert_eq!(first.id, Some(2));
        let listed = store.list_grader_results("run-1", 1).unwrap();
        assert_eq!(
            listed.iter().map(|g| g.ordinal).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert!(store.list_grader_results("run-1", 2).unwrap().is_empty());
    }

    #[test]
    fn records_serialize_with_canonical_timestamps() {
        let mut record = TelemetryRecord::new("run-1", at(0), "message_turn");
        record.attempt_number = Some(1);
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(
            json,
            json!({
                "run_id": "run-1",
                "ts": "2026-05-28T20:26:40+00:00",
                "kind": "message_turn",
                "payload": {},
                "attempt_number": 1,
                "iteration_number": null
            })
        );
        let back: TelemetryRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back, record);
        let minimal: EventRecord = serde_json::from_str(
            r#"{"run_id": "r", "ts": "2024-01-01T00:00:00", "kind": "started"}"#,
        )
        .unwrap();
        assert_eq!(
            minimal,
            EventRecord::new(
                "r",
                DateTime::from_timestamp(1_704_067_200, 0).unwrap(),
                "started"
            )
        );

        let command = ControlCommandRecord::pending("run-1", "say", JsonObject::new(), at(0));
        let json = serde_json::to_value(&command).unwrap();
        assert_eq!(json["claimed_at"], Value::Null);
        assert_eq!(json["id"], Value::Null);
        let back: ControlCommandRecord = serde_json::from_value(json).unwrap();
        assert_eq!(back, command);

        let sdk = SdkMessageRecord {
            run_id: "r".into(),
            attempt_number: 1,
            iteration_number: 2,
            message_type: "assistant".into(),
            payload: json!({"raw": "x"}).as_object().unwrap().clone(),
            ts: at(0),
            sequence: None,
            id: None,
        };
        let audit = AuditRecord::SdkMessage(sdk.clone());
        assert_eq!(audit.sequence(), None);
        assert_eq!(audit.run_id(), "r");
        assert_eq!(audit.ts(), at(0));
        let degraded = DegradedSpaceRecord {
            path: "/tmp".into(),
            free_bytes: 1,
            free_inodes: 2,
            min_free_bytes: 3,
            min_free_inodes: 4,
            below_bytes: true,
            below_inodes: true,
            ts: at(0),
            run_id: None,
        };
        let back: DegradedSpaceRecord =
            serde_json::from_value(serde_json::to_value(&degraded).unwrap()).unwrap();
        assert_eq!(back, degraded);
    }
}
