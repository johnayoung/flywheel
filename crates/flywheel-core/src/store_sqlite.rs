use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::types::ToSql;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::{Map, Value};

use crate::event_serde::{
    EventRow, EventSerdeError, event_from_row, event_to_row, format_timestamp, parse_timestamp,
};
use crate::events::{DomainEvent, DomainEventKind, DomainEventPayload, apply};
use crate::lifecycle::{Attempt, Lifecycle, Outcome, Status};
use crate::loaders::task_digest;
use crate::notifier::RunNotifier;
use crate::schema_ddl::{column_definitions, create_table_as, without_pragmas};
use crate::store::{
    AttemptStore, CURRENT_SCHEMA_VERSION, ControlCommandRecord, ControlCommandStore,
    DEFAULT_PARTITION, DomainEventStore, GraderResultRecord, GraderResultStore, JsonObject,
    LedgerEntry, LedgerFilter, LedgerStore, LifecycleFilter, LifecycleStore,
    OLDEST_UPGRADABLE_SCHEMA_VERSION, SchemaUpgrade, SpendSummary, SpendWindow, StoreError,
    StoreSchemaError, TaskStore, TranscriptRecord,
};
use crate::store_memory::{
    assemble_task, grader_result_from_event, parse_wire_enum, projected_attempt, task_definition,
};
use crate::task::{GraderType, Task};

pub const SCHEMA_SQL: &str = include_str!("../schema/persistence-schema.sql");

const SUPPLEMENTARY_INDEXES: &str = "
CREATE INDEX IF NOT EXISTS idx_lifecycles_task_id ON lifecycles(project_id, task_id);
CREATE INDEX IF NOT EXISTS idx_lifecycles_updated_at
  ON lifecycles(project_id, updated_at DESC, run_id DESC);
CREATE INDEX IF NOT EXISTS idx_lifecycles_status ON lifecycles(project_id, status);
";

pub const PARTITIONED_TABLES: [&str; 9] = [
    "tasks",
    "task_versions",
    "lifecycles",
    "attempts",
    "events",
    "grader_results",
    "control_commands",
    "transcripts",
    "audit_log",
];

pub const LEDGER_TABLES: [&str; 2] = ["transcripts", "audit_log"];

pub const VERSION_TABLE: &str = "schema_version";

const APPEND_ONLY_TRIGGERS: &str = "
CREATE TRIGGER IF NOT EXISTS grader_results_no_update
BEFORE UPDATE ON grader_results
BEGIN
    SELECT RAISE(ABORT, 'grader_results is append-only');
END;

CREATE TRIGGER IF NOT EXISTS grader_results_no_delete
BEFORE DELETE ON grader_results
BEGIN
    SELECT RAISE(ABORT, 'grader_results is append-only');
END;

CREATE TRIGGER IF NOT EXISTS transcripts_no_update
BEFORE UPDATE ON transcripts
BEGIN
    SELECT RAISE(ABORT, 'transcripts is append-only');
END;

CREATE TRIGGER IF NOT EXISTS transcripts_no_delete
BEFORE DELETE ON transcripts
BEGIN
    SELECT RAISE(ABORT, 'transcripts is append-only');
END;

CREATE TRIGGER IF NOT EXISTS audit_log_no_update
BEFORE UPDATE ON audit_log
BEGIN
    SELECT RAISE(ABORT, 'audit_log is append-only');
END;

CREATE TRIGGER IF NOT EXISTS audit_log_no_delete
BEFORE DELETE ON audit_log
BEGIN
    SELECT RAISE(ABORT, 'audit_log is append-only');
END;
";

pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_millis(5000);
pub const DEFAULT_MAX_TRANSIENT_RETRIES: u32 = 6;
pub const DEFAULT_BACKOFF_BASE: Duration = Duration::from_millis(500);
pub const DEFAULT_BACKOFF_FACTOR: f64 = 2.0;
pub const DEFAULT_BACKOFF_CAP: Duration = Duration::from_secs(30);

pub type SleepFn = Arc<dyn Fn(Duration) + Send + Sync>;

#[derive(Clone)]
pub struct SqliteStoreOptions {
    pub busy_timeout: Duration,
    pub max_transient_retries: u32,
    pub backoff_base: Duration,
    pub backoff_factor: f64,
    pub backoff_cap: Duration,
    pub transient_sleep: Option<SleepFn>,
    pub notifier: Option<Arc<RunNotifier>>,
    pub partition: String,
}

impl Default for SqliteStoreOptions {
    fn default() -> Self {
        Self {
            busy_timeout: DEFAULT_BUSY_TIMEOUT,
            max_transient_retries: DEFAULT_MAX_TRANSIENT_RETRIES,
            backoff_base: DEFAULT_BACKOFF_BASE,
            backoff_factor: DEFAULT_BACKOFF_FACTOR,
            backoff_cap: DEFAULT_BACKOFF_CAP,
            transient_sleep: None,
            notifier: None,
            partition: DEFAULT_PARTITION.to_owned(),
        }
    }
}

impl fmt::Debug for SqliteStoreOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteStoreOptions")
            .field("busy_timeout", &self.busy_timeout)
            .field("max_transient_retries", &self.max_transient_retries)
            .field("backoff_base", &self.backoff_base)
            .field("backoff_factor", &self.backoff_factor)
            .field("backoff_cap", &self.backoff_cap)
            .field("transient_sleep", &self.transient_sleep.is_some())
            .field("notifier", &self.notifier.is_some())
            .field("partition", &self.partition)
            .finish()
    }
}

impl SqliteStoreOptions {
    pub fn delay_for(&self, attempt: u32) -> Duration {
        let exponent = i32::try_from(attempt).unwrap_or(i32::MAX);
        let scaled = self.backoff_base.as_secs_f64() * self.backoff_factor.powi(exponent);
        let capped = scaled.min(self.backoff_cap.as_secs_f64()).max(0.0);
        Duration::from_secs_f64(capped)
    }
}

const STATEMENT_CACHE_CAPACITY: usize = 64;

pub struct SqliteStore {
    conn: Mutex<Connection>,
    notifier: Arc<RunNotifier>,
    options: SqliteStoreOptions,
}

impl fmt::Debug for SqliteStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqliteStore")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with(path, SqliteStoreOptions::default())
    }

    pub fn open_partition(path: impl AsRef<Path>, partition: &str) -> Result<Self, StoreError> {
        Self::open_with(
            path,
            SqliteStoreOptions {
                partition: partition.to_owned(),
                ..SqliteStoreOptions::default()
            },
        )
    }

    pub fn upgrade(path: impl AsRef<Path>, partition: &str) -> Result<SchemaUpgrade, StoreError> {
        let mut conn = Connection::open(path).map_err(db)?;
        upgrade_connection(&mut conn, partition)
    }

    pub fn open_with(
        path: impl AsRef<Path>,
        options: SqliteStoreOptions,
    ) -> Result<Self, StoreError> {
        let conn = Connection::open(path).map_err(StoreError::backend)?;
        Self::from_connection(conn, options)
    }

    pub fn in_memory() -> Result<Self, StoreError> {
        Self::in_memory_with(SqliteStoreOptions::default())
    }

    pub fn in_memory_with(options: SqliteStoreOptions) -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory().map_err(StoreError::backend)?;
        Self::from_connection(conn, options)
    }

    fn from_connection(conn: Connection, options: SqliteStoreOptions) -> Result<Self, StoreError> {
        let notifier = options
            .notifier
            .clone()
            .unwrap_or_else(|| Arc::new(RunNotifier::new()));
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        let store = Self {
            conn: Mutex::new(conn),
            notifier,
            options,
        };
        let busy_timeout = store.options.busy_timeout;
        store.with_retry(|conn| bootstrap(conn, busy_timeout))?;
        Ok(store)
    }

    pub fn notifier(&self) -> &Arc<RunNotifier> {
        &self.notifier
    }

    pub fn options(&self) -> &SqliteStoreOptions {
        &self.options
    }

    pub fn partition(&self) -> &str {
        &self.options.partition
    }

    pub fn with_connection<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        let conn = self.lock();
        f(&conn)
    }

    pub fn close(self) -> Result<(), StoreError> {
        let conn = self
            .conn
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.close().map_err(|(_, err)| StoreError::backend(err))
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn with_retry<T>(
        &self,
        mut op: impl FnMut(&mut Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut conn = self.lock();
        let mut attempt = 0u32;
        loop {
            match op(&mut conn) {
                Ok(value) => return Ok(value),
                Err(err) if is_locked(&err) && attempt < self.options.max_transient_retries => {
                    let delay = self.options.delay_for(attempt);
                    match &self.options.transient_sleep {
                        Some(sleep) => sleep(delay),
                        None => std::thread::sleep(delay),
                    }
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn bootstrap(conn: &mut Connection, busy_timeout: Duration) -> Result<(), StoreError> {
    conn.busy_timeout(busy_timeout).map_err(db)?;
    if recorded_version(conn, VERSION_TABLE).map_err(db)?
        == Recorded::Version(Some(CURRENT_SCHEMA_VERSION))
    {
        conn.execute_batch(SCHEMA_SQL).map_err(db)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(db)?;
        conn.execute_batch(APPEND_ONLY_TRIGGERS).map_err(db)?;
        conn.execute_batch(SUPPLEMENTARY_INDEXES).map_err(db)?;
        return Ok(());
    }
    conn.execute_batch("PRAGMA journal_mode = WAL;")
        .map_err(db)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)?;
    match recorded_version(&tx, VERSION_TABLE).map_err(db)? {
        Recorded::Missing => {
            if any_table_exists(&tx, &PARTITIONED_TABLES).map_err(db)? {
                return Err(StoreSchemaError::new(None).into());
            }
        }
        Recorded::Version(Some(v)) if v == CURRENT_SCHEMA_VERSION => {}
        Recorded::Version(observed) => return Err(StoreSchemaError::new(observed).into()),
    }
    tx.execute_batch(&without_pragmas(SCHEMA_SQL)).map_err(db)?;
    tx.execute_batch(APPEND_ONLY_TRIGGERS).map_err(db)?;
    tx.execute_batch(SUPPLEMENTARY_INDEXES).map_err(db)?;
    tx.commit().map_err(db)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(db)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Missing,
    Version(Option<u32>),
}

pub fn recorded_version(conn: &Connection, table: &str) -> rusqlite::Result<Recorded> {
    if !table_exists(conn, table)? {
        return Ok(Recorded::Missing);
    }
    let observed: Option<i64> = conn
        .query_row(
            &format!("SELECT version FROM {table} WHERE id = 1"),
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(Recorded::Version(
        observed.and_then(|v| u32::try_from(v).ok()),
    ))
}

pub fn table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get(0),
    )
}

pub fn any_table_exists(conn: &Connection, tables: &[&str]) -> rusqlite::Result<bool> {
    for table in tables {
        if table_exists(conn, table)? {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn table_columns(conn: &Connection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    rows.collect()
}

fn missing_ddl(table: &str) -> rusqlite::Error {
    rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some(format!(
            "no CREATE TABLE statement for {table} in the schema DDL"
        )),
    )
}

fn rebuild_table(
    conn: &Connection,
    ddl: &str,
    table: &str,
    extra: Option<(&str, &str)>,
) -> rusqlite::Result<()> {
    let shadow = format!("{table}__rebuild");
    let create = create_table_as(ddl, table, &shadow).ok_or_else(|| missing_ddl(table))?;
    conn.execute_batch(&format!("DROP TABLE IF EXISTS {shadow};"))?;
    conn.execute_batch(&create)?;
    let old = table_columns(conn, table)?;
    let new = table_columns(conn, &shadow)?;
    let shared: Vec<&str> = old
        .iter()
        .filter(|c| new.contains(c) && extra.is_none_or(|(e, _)| e != c.as_str()))
        .map(String::as_str)
        .collect();
    let (into, select, value): (String, String, Option<&str>) = match extra {
        Some((column, value)) => (
            std::iter::once(column)
                .chain(shared.iter().copied())
                .collect::<Vec<_>>()
                .join(", "),
            std::iter::once("?1")
                .chain(shared.iter().copied())
                .collect::<Vec<_>>()
                .join(", "),
            Some(value),
        ),
        None => (shared.join(", "), shared.join(", "), None),
    };
    let copy = format!("INSERT INTO {shadow} ({into}) SELECT {select} FROM {table}");
    match value {
        Some(value) => conn.execute(&copy, params![value])?,
        None => conn.execute(&copy, [])?,
    };
    conn.execute_batch(&format!(
        "DROP TABLE {table}; ALTER TABLE {shadow} RENAME TO {table};"
    ))?;
    Ok(())
}

pub fn partition_table(
    conn: &Connection,
    ddl: &str,
    table: &str,
    partition: &str,
) -> rusqlite::Result<bool> {
    if !table_exists(conn, table)?
        || table_columns(conn, table)?
            .iter()
            .any(|c| c == "project_id")
    {
        return Ok(false);
    }
    rebuild_table(conn, ddl, table, Some(("project_id", partition)))?;
    Ok(true)
}

pub fn add_missing_columns(
    conn: &Connection,
    ddl: &str,
    table: &str,
) -> rusqlite::Result<Vec<String>> {
    if !table_exists(conn, table)? {
        return Ok(Vec::new());
    }
    let live = table_columns(conn, table)?;
    let mut added = Vec::new();
    for (name, definition) in column_definitions(ddl, table) {
        if live.contains(&name) {
            continue;
        }
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {definition};"))?;
        added.push(name);
    }
    Ok(added)
}

pub fn version_column_first(conn: &Connection, ddl: &str, table: &str) -> rusqlite::Result<bool> {
    if !table_exists(conn, table)?
        || table_columns(conn, table)?.first().map(String::as_str) == Some("version")
    {
        return Ok(false);
    }
    rebuild_table(conn, ddl, table, None)?;
    Ok(true)
}

pub fn check_foreign_keys(conn: &Connection, tables: &[&str]) -> Result<(), StoreError> {
    for table in tables {
        if !table_exists(conn, table).map_err(db)? {
            continue;
        }
        let violation: Option<String> = conn
            .query_row(&format!("PRAGMA foreign_key_check({table})"), [], |row| {
                row.get(2)
            })
            .optional()
            .map_err(db)?;
        if let Some(parent) = violation {
            return Err(StoreError::backend(std::io::Error::other(format!(
                "upgrade aborted: a {table} row references a missing {parent} row"
            ))));
        }
    }
    Ok(())
}

pub fn too_old_to_upgrade(label: &str, table: &str, observed: u32, oldest: u32) -> StoreError {
    StoreError::backend(std::io::Error::other(format!(
        "{label} is at {table}={observed}, older than the oldest version the in-place upgrade \
         migrates ({oldest}); it must be re-created"
    )))
}

pub fn upgrade_connection(
    conn: &mut Connection,
    partition: &str,
) -> Result<SchemaUpgrade, StoreError> {
    conn.busy_timeout(DEFAULT_BUSY_TIMEOUT).map_err(db)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = OFF;")
        .map_err(db)?;
    let result = upgrade_in_transaction(conn, partition);
    let restored = conn.execute_batch("PRAGMA foreign_keys = ON;").map_err(db);
    let upgrade = result?;
    restored?;
    Ok(upgrade)
}

fn upgrade_in_transaction(
    conn: &mut Connection,
    partition: &str,
) -> Result<SchemaUpgrade, StoreError> {
    let ddl = without_pragmas(SCHEMA_SQL);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(db)?;
    let from = match recorded_version(&tx, VERSION_TABLE).map_err(db)? {
        Recorded::Missing => {
            if any_table_exists(&tx, &PARTITIONED_TABLES).map_err(db)? {
                return Err(StoreSchemaError::new(None).into());
            }
            None
        }
        Recorded::Version(None) => return Err(StoreSchemaError::new(None).into()),
        Recorded::Version(Some(v)) if v > CURRENT_SCHEMA_VERSION => {
            return Err(StoreSchemaError::new(Some(v)).into());
        }
        Recorded::Version(Some(v)) if v < OLDEST_UPGRADABLE_SCHEMA_VERSION => {
            return Err(too_old_to_upgrade(
                "store",
                VERSION_TABLE,
                v,
                OLDEST_UPGRADABLE_SCHEMA_VERSION,
            ));
        }
        Recorded::Version(Some(v)) => Some(v),
    };
    let mut partitioned = Vec::new();
    for table in PARTITIONED_TABLES {
        if partition_table(&tx, &ddl, table, partition).map_err(db)? {
            partitioned.push(table.to_owned());
        }
        add_missing_columns(&tx, &ddl, table).map_err(db)?;
    }
    version_column_first(&tx, &ddl, VERSION_TABLE).map_err(db)?;
    tx.execute_batch(&ddl).map_err(db)?;
    tx.execute_batch(APPEND_ONLY_TRIGGERS).map_err(db)?;
    tx.execute_batch(SUPPLEMENTARY_INDEXES).map_err(db)?;
    tx.execute(
        &format!("UPDATE {VERSION_TABLE} SET version = ?1 WHERE id = 1"),
        params![CURRENT_SCHEMA_VERSION],
    )
    .map_err(db)?;
    check_foreign_keys(&tx, &PARTITIONED_TABLES)?;
    tx.commit().map_err(db)?;
    Ok(SchemaUpgrade {
        from,
        to: CURRENT_SCHEMA_VERSION,
        partitioned,
    })
}

fn db(err: rusqlite::Error) -> StoreError {
    StoreError::backend(err)
}

fn is_locked(err: &StoreError) -> bool {
    let StoreError::Backend(source) = err else {
        return false;
    };
    matches!(
        source.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(ffi, _))
            if matches!(ffi.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn is_duplicate_run(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(ffi, message) => {
            ffi.code == ErrorCode::ConstraintViolation
                && message
                    .as_deref()
                    .is_some_and(|m| m.contains("lifecycles.run_id") || m.contains("PRIMARY KEY"))
        }
        _ => false,
    }
}

fn ts(text: &str) -> Result<DateTime<Utc>, StoreError> {
    parse_timestamp(text).map_err(|e| StoreError::EventSerde(EventSerdeError::Timestamp(e)))
}

fn opt_ts(text: Option<&str>) -> Result<Option<DateTime<Utc>>, StoreError> {
    text.map(ts).transpose()
}

fn fmt_opt_ts(value: Option<DateTime<Utc>>) -> Option<String> {
    value.map(|t| format_timestamp(&t))
}

fn json_object(text: &str) -> Result<JsonObject, StoreError> {
    Ok(serde_json::from_str(text)?)
}

fn null_if_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

const LIFECYCLE_COLUMNS: &str = "run_id, task_id, status, version, retries, error, agent_output, \
     session_id, artifacts_dir, worker_id, timestamps_json, blocked_requires_json, \
     task_content_hash, awaiting_manual_ordinal, source";

struct RawLifecycle {
    run_id: String,
    task_id: String,
    status: String,
    version: u64,
    retries: u32,
    error: Option<String>,
    agent_output: Option<String>,
    session_id: Option<String>,
    artifacts_dir: Option<String>,
    worker_id: Option<String>,
    timestamps_json: String,
    blocked_requires_json: Option<String>,
    task_content_hash: Option<String>,
    awaiting_manual_ordinal: Option<u32>,
    source: Option<String>,
}

impl RawLifecycle {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            run_id: row.get(0)?,
            task_id: row.get(1)?,
            status: row.get(2)?,
            version: row.get(3)?,
            retries: row.get(4)?,
            error: row.get(5)?,
            agent_output: row.get(6)?,
            session_id: row.get(7)?,
            artifacts_dir: row.get(8)?,
            worker_id: row.get(9)?,
            timestamps_json: row.get(10)?,
            blocked_requires_json: row.get(11)?,
            task_content_hash: row.get(12)?,
            awaiting_manual_ordinal: row.get(13)?,
            source: row.get(14)?,
        })
    }

    fn decode(self) -> Result<Lifecycle, StoreError> {
        let mut lifecycle = Lifecycle::new(self.task_id).with_run_id(self.run_id);
        lifecycle.worker_id = self.worker_id.unwrap_or_default();
        lifecycle.status = parse_wire_enum(&self.status)?;
        lifecycle.timestamps = deserialize_timestamps(&self.timestamps_json)?;
        lifecycle.version = self.version;
        lifecycle.retries = self.retries;
        lifecycle.error = self.error.unwrap_or_default();
        lifecycle.agent_output = self.agent_output.unwrap_or_default();
        lifecycle.session_id = self.session_id.unwrap_or_default();
        lifecycle.artifacts_dir = self.artifacts_dir.unwrap_or_default();
        lifecycle.blocked_requires_json = self.blocked_requires_json;
        lifecycle.awaiting_manual_ordinal = self.awaiting_manual_ordinal;
        lifecycle.task_content_hash = self.task_content_hash.unwrap_or_default();
        lifecycle.source = self.source.unwrap_or_default();
        Ok(lifecycle)
    }
}

fn serialize_timestamps(timestamps: &std::collections::BTreeMap<Status, DateTime<Utc>>) -> String {
    let map: Map<String, Value> = timestamps
        .iter()
        .map(|(status, at)| {
            (
                status.as_str().to_owned(),
                Value::String(format_timestamp(at)),
            )
        })
        .collect();
    Value::Object(map).to_string()
}

fn deserialize_timestamps(
    text: &str,
) -> Result<std::collections::BTreeMap<Status, DateTime<Utc>>, StoreError> {
    let raw: Map<String, Value> = serde_json::from_str(text)?;
    let mut out = std::collections::BTreeMap::new();
    for (key, value) in raw {
        let status: Status = parse_wire_enum(&key)?;
        let text: String = serde_json::from_value(value)?;
        out.insert(status, ts(&text)?);
    }
    Ok(out)
}

fn ensure_task_identity(
    conn: &Connection,
    p: &str,
    task_id: &str,
    now_iso: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT OR IGNORE INTO tasks (project_id, id, first_seen_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4)",
        params![p, task_id, now_iso, now_iso],
    )
    .map_err(db)?;
    Ok(())
}

fn insert_lifecycle(conn: &Connection, p: &str, lifecycle: &Lifecycle) -> Result<(), StoreError> {
    let now_iso = format_timestamp(&Utc::now());
    ensure_task_identity(conn, p, &lifecycle.task_id, &now_iso)?;
    let result = conn.execute(
        "INSERT INTO lifecycles (
            run_id, task_id, status, version, retries, error,
            agent_output, session_id, artifacts_dir, worker_id,
            timestamps_json, updated_at, blocked_requires_json,
            task_content_hash, awaiting_manual_ordinal, source, project_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
        params![
            lifecycle.run_id,
            lifecycle.task_id,
            lifecycle.status.as_str(),
            lifecycle.version,
            lifecycle.retries,
            lifecycle.error,
            lifecycle.agent_output,
            lifecycle.session_id,
            lifecycle.artifacts_dir,
            lifecycle.worker_id,
            serialize_timestamps(&lifecycle.timestamps),
            now_iso,
            lifecycle.blocked_requires_json,
            null_if_empty(&lifecycle.task_content_hash),
            lifecycle.awaiting_manual_ordinal,
            null_if_empty(&lifecycle.source),
            p,
        ],
    );
    match result {
        Ok(_) => Ok(()),
        Err(err) if is_duplicate_run(&err) => {
            Err(StoreError::lifecycle_already_exists(&lifecycle.run_id))
        }
        Err(err) => Err(db(err)),
    }
}

fn update_lifecycle_row(
    conn: &Connection,
    p: &str,
    lifecycle: &Lifecycle,
    expected_version: u64,
) -> Result<(), StoreError> {
    let affected = conn
        .execute(
            "UPDATE lifecycles SET
                task_id = ?1, status = ?2, version = ?3, retries = ?4, error = ?5,
                agent_output = ?6, session_id = ?7, artifacts_dir = ?8, worker_id = ?9,
                timestamps_json = ?10, updated_at = ?11, blocked_requires_json = ?12,
                task_content_hash = ?13, awaiting_manual_ordinal = ?14, source = ?15
            WHERE run_id = ?16 AND version = ?17 AND project_id = ?18",
            params![
                lifecycle.task_id,
                lifecycle.status.as_str(),
                lifecycle.version,
                lifecycle.retries,
                lifecycle.error,
                lifecycle.agent_output,
                lifecycle.session_id,
                lifecycle.artifacts_dir,
                lifecycle.worker_id,
                serialize_timestamps(&lifecycle.timestamps),
                format_timestamp(&Utc::now()),
                lifecycle.blocked_requires_json,
                null_if_empty(&lifecycle.task_content_hash),
                lifecycle.awaiting_manual_ordinal,
                null_if_empty(&lifecycle.source),
                lifecycle.run_id,
                expected_version,
                p,
            ],
        )
        .map_err(db)?;
    if affected == 1 {
        return Ok(());
    }
    match stored_version(conn, p, &lifecycle.run_id)? {
        None => Err(StoreError::lifecycle_not_found(&lifecycle.run_id)),
        Some(actual) => Err(StoreError::optimistic_concurrency(
            &lifecycle.run_id,
            expected_version,
            actual,
        )),
    }
}

fn stored_version(conn: &Connection, p: &str, run_id: &str) -> Result<Option<u64>, StoreError> {
    conn.prepare_cached("SELECT version FROM lifecycles WHERE project_id = ?1 AND run_id = ?2")
        .and_then(|mut stmt| stmt.query_row(params![p, run_id], |row| row.get(0)))
        .optional()
        .map_err(db)
}

fn load_lifecycle_row(
    conn: &Connection,
    p: &str,
    run_id: &str,
) -> Result<Option<Lifecycle>, StoreError> {
    let raw = conn
        .prepare_cached(&format!(
            "SELECT {LIFECYCLE_COLUMNS} FROM lifecycles WHERE project_id = ?1 AND run_id = ?2"
        ))
        .and_then(|mut stmt| stmt.query_row(params![p, run_id], RawLifecycle::read))
        .optional()
        .map_err(db)?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut lifecycle = raw.decode()?;
    lifecycle.attempts = list_attempt_rows(conn, p, run_id)?;
    Ok(Some(lifecycle))
}

fn filter_clause(p: &str, filter: &LifecycleFilter) -> Option<(String, Vec<Box<dyn ToSql>>)> {
    let mut clauses: Vec<String> = vec!["l.project_id = ?1".to_owned()];
    let mut params: Vec<Box<dyn ToSql>> = vec![Box::new(p.to_owned())];
    if let Some(statuses) = &filter.statuses {
        if statuses.is_empty() {
            return None;
        }
        let placeholders: Vec<String> = (0..statuses.len())
            .map(|i| format!("?{}", params.len() + i + 1))
            .collect();
        clauses.push(format!("l.status IN ({})", placeholders.join(", ")));
        for status in statuses {
            params.push(Box::new(status.as_str()));
        }
    }
    if let Some(task_id) = &filter.task_id {
        clauses.push(format!("l.task_id = ?{}", params.len() + 1));
        params.push(Box::new(task_id.clone()));
    }
    if let Some(task_ids) = &filter.task_ids {
        if task_ids.is_empty() {
            return None;
        }
        clauses.push(format!(
            "l.task_id IN (SELECT value FROM json_each(?{}))",
            params.len() + 1
        ));
        params.push(Box::new(Value::from(task_ids.clone()).to_string()));
    }
    let where_clause = format!("WHERE {}", clauses.join(" AND "));
    Some((where_clause, params))
}

fn limit_clause(limit: Option<usize>) -> String {
    match limit.and_then(|n| i64::try_from(n).ok()) {
        Some(n) => format!("LIMIT {n}"),
        None => String::new(),
    }
}

fn list_lifecycle_rows(
    conn: &Connection,
    p: &str,
    filter: &LifecycleFilter,
) -> Result<Vec<Lifecycle>, StoreError> {
    let Some((where_clause, params)) = filter_clause(p, filter) else {
        return Ok(Vec::new());
    };
    let param_refs: Vec<&dyn ToSql> = params.iter().map(|p| p.as_ref()).collect();
    let limit_clause = limit_clause(filter.limit);
    let mut lifecycles: Vec<Lifecycle> = {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {LIFECYCLE_COLUMNS} FROM lifecycles l {where_clause} \
                 ORDER BY l.updated_at DESC, l.run_id DESC {limit_clause}"
            ))
            .map_err(db)?;
        let raws = stmt
            .query_map(param_refs.as_slice(), RawLifecycle::read)
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        raws.into_iter()
            .map(RawLifecycle::decode)
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut attempts_by_run: HashMap<String, Vec<Attempt>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT a.run_id, {ATTEMPT_COLUMNS} FROM attempts a \
                 JOIN (SELECT l.run_id FROM lifecycles l {where_clause} \
                       ORDER BY l.updated_at DESC, l.run_id DESC {limit_clause}) sel \
                 ON sel.run_id = a.run_id \
                 WHERE a.project_id = ?1 \
                 ORDER BY a.run_id, a.number"
            ))
            .map_err(db)?;
        let rows = stmt
            .query_map(param_refs.as_slice(), |row| {
                let run_id: String = row.get(0)?;
                Ok((run_id, RawAttempt::read_offset(row, 1)?))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        for (run_id, raw) in rows {
            attempts_by_run
                .entry(run_id)
                .or_default()
                .push(raw.decode()?);
        }
    }
    for lifecycle in &mut lifecycles {
        if let Some(attempts) = attempts_by_run.remove(&lifecycle.run_id) {
            lifecycle.attempts = attempts;
        }
    }
    Ok(lifecycles)
}

const COST_IS_ESTIMATED: &str = "CASE WHEN json_valid(agent_context_json)
     THEN COALESCE(json_extract(agent_context_json, '$.cost_basis') = 'estimated', 0) ELSE 0 END";

fn summarize_spend_rows(
    conn: &Connection,
    p: &str,
    window: &SpendWindow,
) -> Result<SpendSummary, StoreError> {
    if window.is_unbounded() {
        return conn
            .query_row(
                &format!(
                    "SELECT COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0),
                            COALESCE(SUM(cache_creation_input_tokens), 0),
                            COALESCE(SUM(cache_read_input_tokens), 0),
                            COALESCE(SUM(total_cost_usd), 0.0),
                            COALESCE(MAX({COST_IS_ESTIMATED}), 0)
                     FROM attempts WHERE project_id = ?1"
                ),
                params![p],
                |row| {
                    Ok(SpendSummary {
                        input_tokens: row.get(0)?,
                        output_tokens: row.get(1)?,
                        cache_creation_tokens: row.get(2)?,
                        cache_read_tokens: row.get(3)?,
                        total_cost_usd: row.get(4)?,
                        cost_estimated: row.get(5)?,
                    })
                },
            )
            .map_err(db);
    }
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT input_tokens, output_tokens, cache_creation_input_tokens,
                    cache_read_input_tokens, total_cost_usd, last_activity_at, {COST_IS_ESTIMATED}
             FROM attempts WHERE project_id = ?1 AND last_activity_at IS NOT NULL"
        ))
        .map_err(db)?;
    let rows = stmt
        .query_map(params![p], |row| {
            Ok((
                row.get::<_, u64>(0)?,
                row.get::<_, u64>(1)?,
                row.get::<_, u64>(2)?,
                row.get::<_, u64>(3)?,
                row.get::<_, f64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, bool>(6)?,
            ))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    let mut summary = SpendSummary::default();
    for (input, output, cache_creation, cache_read, cost, activity, estimated) in rows {
        if !window.includes(Some(ts(&activity)?)) {
            continue;
        }
        summary.input_tokens += input;
        summary.output_tokens += output;
        summary.cache_creation_tokens += cache_creation;
        summary.cache_read_tokens += cache_read;
        summary.total_cost_usd += cost;
        summary.cost_estimated |= estimated;
    }
    Ok(summary)
}

const ATTEMPT_COLUMNS: &str = "a.number, a.attempt_run_id, a.started_at, a.ended_at, a.outcome, \
     a.agent_output, a.error, a.agent_context_json, a.input_tokens, a.output_tokens, \
     a.cache_creation_input_tokens, a.cache_read_input_tokens, a.iterations_completed, \
     a.turns, a.total_cost_usd, a.last_activity_at, a.stop_reason_json";

struct RawAttempt {
    number: u32,
    attempt_run_id: Option<String>,
    started_at: String,
    ended_at: Option<String>,
    outcome: Option<String>,
    agent_output: Option<String>,
    error: Option<String>,
    agent_context_json: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    iterations_completed: u64,
    turns: u64,
    total_cost_usd: f64,
    last_activity_at: Option<String>,
    stop_reason_json: Option<String>,
}

impl RawAttempt {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Self::read_offset(row, 0)
    }

    fn read_offset(row: &Row<'_>, at: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            number: row.get(at)?,
            attempt_run_id: row.get(at + 1)?,
            started_at: row.get(at + 2)?,
            ended_at: row.get(at + 3)?,
            outcome: row.get(at + 4)?,
            agent_output: row.get(at + 5)?,
            error: row.get(at + 6)?,
            agent_context_json: row.get(at + 7)?,
            input_tokens: row.get(at + 8)?,
            output_tokens: row.get(at + 9)?,
            cache_creation_input_tokens: row.get(at + 10)?,
            cache_read_input_tokens: row.get(at + 11)?,
            iterations_completed: row.get(at + 12)?,
            turns: row.get(at + 13)?,
            total_cost_usd: row.get(at + 14)?,
            last_activity_at: row.get(at + 15)?,
            stop_reason_json: row.get(at + 16)?,
        })
    }

    fn decode(self) -> Result<Attempt, StoreError> {
        let mut attempt = Attempt::new(
            self.number,
            ts(&self.started_at)?,
            self.attempt_run_id.unwrap_or_default(),
        );
        attempt.ended_at = opt_ts(self.ended_at.as_deref())?;
        attempt.outcome = self
            .outcome
            .as_deref()
            .filter(|o| !o.is_empty())
            .map(parse_wire_enum::<Outcome>)
            .transpose()?;
        attempt.agent_output = self.agent_output.unwrap_or_default();
        attempt.error = self.error.unwrap_or_default();
        attempt.agent_context = match self.agent_context_json.as_deref() {
            Some(text) if !text.is_empty() => serde_json::from_str(text)?,
            _ => Default::default(),
        };
        attempt.input_tokens = self.input_tokens;
        attempt.output_tokens = self.output_tokens;
        attempt.cache_creation_input_tokens = self.cache_creation_input_tokens;
        attempt.cache_read_input_tokens = self.cache_read_input_tokens;
        attempt.iterations_completed = self.iterations_completed;
        attempt.turns = self.turns;
        attempt.total_cost_usd = self.total_cost_usd;
        attempt.last_activity_at = opt_ts(self.last_activity_at.as_deref())?;
        attempt.stop_reason = self
            .stop_reason_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?;
        Ok(attempt)
    }
}

fn upsert_attempt(
    conn: &Connection,
    p: &str,
    run_id: &str,
    attempt: &Attempt,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO attempts (
            run_id, number, attempt_run_id, started_at, ended_at, outcome,
            agent_output, error, agent_context_json, input_tokens, output_tokens,
            cache_creation_input_tokens, cache_read_input_tokens,
            iterations_completed, turns, total_cost_usd, last_activity_at, project_id,
            stop_reason_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
            ?19)
        ON CONFLICT(project_id, run_id, number) DO UPDATE SET
            attempt_run_id = excluded.attempt_run_id,
            started_at = excluded.started_at,
            ended_at = excluded.ended_at,
            outcome = excluded.outcome,
            agent_output = excluded.agent_output,
            error = excluded.error,
            agent_context_json = excluded.agent_context_json,
            input_tokens = excluded.input_tokens,
            output_tokens = excluded.output_tokens,
            cache_creation_input_tokens = excluded.cache_creation_input_tokens,
            cache_read_input_tokens = excluded.cache_read_input_tokens,
            iterations_completed = excluded.iterations_completed,
            turns = excluded.turns,
            total_cost_usd = excluded.total_cost_usd,
            last_activity_at = excluded.last_activity_at,
            stop_reason_json = excluded.stop_reason_json",
        params![
            run_id,
            attempt.number,
            attempt.run_id,
            format_timestamp(&attempt.started_at),
            fmt_opt_ts(attempt.ended_at),
            attempt.outcome.map(Outcome::as_str),
            attempt.agent_output,
            attempt.error,
            serde_json::to_string(&attempt.agent_context)?,
            attempt.input_tokens,
            attempt.output_tokens,
            attempt.cache_creation_input_tokens,
            attempt.cache_read_input_tokens,
            attempt.iterations_completed,
            attempt.turns,
            attempt.total_cost_usd,
            fmt_opt_ts(attempt.last_activity_at),
            p,
            attempt
                .stop_reason
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
        ],
    )
    .map_err(db)?;
    Ok(())
}

fn list_attempt_rows(conn: &Connection, p: &str, run_id: &str) -> Result<Vec<Attempt>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {ATTEMPT_COLUMNS} FROM attempts a WHERE a.project_id = ?1 AND a.run_id = ?2 \
             ORDER BY a.number"
        ))
        .map_err(db)?;
    let raws = stmt
        .query_map(params![p, run_id], RawAttempt::read)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    raws.into_iter().map(RawAttempt::decode).collect()
}

fn load_attempt_row(
    conn: &Connection,
    p: &str,
    run_id: &str,
    number: u32,
) -> Result<Option<Attempt>, StoreError> {
    conn.prepare_cached(&format!(
        "SELECT {ATTEMPT_COLUMNS} FROM attempts a \
         WHERE a.project_id = ?1 AND a.run_id = ?2 AND a.number = ?3"
    ))
    .and_then(|mut stmt| stmt.query_row(params![p, run_id, number], RawAttempt::read))
    .optional()
    .map_err(db)?
    .map(RawAttempt::decode)
    .transpose()
}

fn next_domain_sequence(conn: &Connection, p: &str, run_id: &str) -> Result<u64, StoreError> {
    conn.prepare_cached(
        "SELECT COALESCE(MAX(sequence), 0) + 1 FROM events WHERE project_id = ?1 AND run_id = ?2",
    )
    .and_then(|mut stmt| stmt.query_row(params![p, run_id], |row| row.get(0)))
    .map_err(db)
}

fn insert_domain_event(conn: &Connection, p: &str, event: &DomainEvent) -> Result<u64, StoreError> {
    let sequence = next_domain_sequence(conn, p, &event.run_id)?;
    let row = event_to_row(event)?;
    conn.prepare_cached(
        "INSERT INTO events (project_id, run_id, attempt_number, ts, kind, payload_json, sequence)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .and_then(|mut stmt| {
        stmt.execute(params![
            p,
            row.run_id,
            row.attempt_number,
            row.ts,
            row.kind,
            row.payload_json,
            sequence
        ])
    })
    .map_err(db)?;
    Ok(sequence)
}

const EVENT_COLUMNS: &str = "id, run_id, attempt_number, ts, kind, payload_json, sequence";

fn read_event_row(row: &Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        id: row.get(0)?,
        run_id: row.get(1)?,
        attempt_number: row.get(2)?,
        ts: row.get(3)?,
        kind: row.get(4)?,
        payload_json: row.get(5)?,
        sequence: row.get(6)?,
    })
}

fn list_domain_event_rows(
    conn: &Connection,
    p: &str,
    run_id: &str,
) -> Result<Vec<DomainEvent>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE project_id = ?1 AND run_id = ?2 \
             ORDER BY sequence"
        ))
        .map_err(db)?;
    let rows = stmt
        .query_map(params![p, run_id], read_event_row)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    rows.iter()
        .map(|row| event_from_row(row).map_err(StoreError::from))
        .collect()
}

fn latest_domain_event_row_of_kind(
    conn: &Connection,
    p: &str,
    run_id: &str,
    kind: DomainEventKind,
) -> Result<Option<DomainEvent>, StoreError> {
    let mut stmt = conn
        .prepare_cached(&format!(
            "SELECT {EVENT_COLUMNS} FROM events WHERE project_id = ?1 AND run_id = ?2 \
             AND kind = ?3 ORDER BY sequence DESC LIMIT 1"
        ))
        .map_err(db)?;
    let row = stmt
        .query_row(params![p, run_id, kind.as_str()], read_event_row)
        .optional()
        .map_err(db)?;
    row.as_ref()
        .map(|row| event_from_row(row).map_err(StoreError::from))
        .transpose()
}

fn project_domain_event(
    conn: &Connection,
    p: &str,
    event: &DomainEvent,
    folded: &Lifecycle,
) -> Result<(), StoreError> {
    match &event.payload {
        DomainEventPayload::AttemptStarted(a) => upsert_attempt(
            conn,
            p,
            &folded.run_id,
            projected_attempt(folded, a.number)?,
        ),
        DomainEventPayload::AttemptFinalized(f) => upsert_attempt(
            conn,
            p,
            &folded.run_id,
            projected_attempt(folded, f.number)?,
        ),
        DomainEventPayload::GraderEvaluated(g) => {
            insert_grader_result(conn, p, &grader_result_from_event(event, g)?).map(|_| ())
        }
        _ => Ok(()),
    }
}

struct RawGraderResult {
    id: i64,
    run_id: String,
    attempt_number: u32,
    ordinal: u32,
    grader_type: String,
    grader_name: Option<String>,
    grader_spec_json: String,
    passed: i64,
    duration_ms: u64,
    payload_json: String,
    ts: String,
}

impl RawGraderResult {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            run_id: row.get(1)?,
            attempt_number: row.get(2)?,
            ordinal: row.get(3)?,
            grader_type: row.get(4)?,
            grader_name: row.get(5)?,
            grader_spec_json: row.get(6)?,
            passed: row.get(7)?,
            duration_ms: row.get(8)?,
            payload_json: row.get(9)?,
            ts: row.get(10)?,
        })
    }

    fn decode(self) -> Result<GraderResultRecord, StoreError> {
        Ok(GraderResultRecord {
            run_id: self.run_id,
            attempt_number: self.attempt_number,
            ordinal: self.ordinal,
            grader_type: parse_wire_enum::<GraderType>(&self.grader_type)?,
            grader_spec: json_object(&self.grader_spec_json)?,
            passed: self.passed != 0,
            duration_ms: self.duration_ms,
            payload: json_object(&self.payload_json)?,
            ts: ts(&self.ts)?,
            grader_name: self.grader_name,
            id: Some(self.id),
        })
    }
}

fn insert_grader_result(
    conn: &Connection,
    p: &str,
    result: &GraderResultRecord,
) -> Result<GraderResultRecord, StoreError> {
    conn.execute(
        "INSERT INTO grader_results (
            run_id, attempt_number, ordinal, grader_type, grader_name,
            grader_spec_json, passed, duration_ms, payload_json, ts, project_id
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            result.run_id,
            result.attempt_number,
            result.ordinal,
            result.grader_type.as_str(),
            result.grader_name,
            Value::Object(result.grader_spec.clone()).to_string(),
            i64::from(result.passed),
            result.duration_ms,
            Value::Object(result.payload.clone()).to_string(),
            format_timestamp(&result.ts),
            p,
        ],
    )
    .map_err(db)?;
    let mut stored = result.clone();
    stored.id = Some(conn.last_insert_rowid());
    Ok(stored)
}

fn list_grader_result_rows(
    conn: &Connection,
    p: &str,
    run_id: &str,
    attempt_number: u32,
) -> Result<Vec<GraderResultRecord>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT id, run_id, attempt_number, ordinal, grader_type, grader_name,
                    grader_spec_json, passed, duration_ms, payload_json, ts
             FROM grader_results WHERE project_id = ?1 AND run_id = ?2 AND attempt_number = ?3
             ORDER BY ordinal, id",
        )
        .map_err(db)?;
    let raws = stmt
        .query_map(params![p, run_id, attempt_number], RawGraderResult::read)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    raws.into_iter().map(RawGraderResult::decode).collect()
}

struct RawControlCommand {
    id: i64,
    run_id: String,
    kind: String,
    payload_json: String,
    enqueued_at: String,
    claimed_at: Option<String>,
}

impl RawControlCommand {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            run_id: row.get(1)?,
            kind: row.get(2)?,
            payload_json: row.get(3)?,
            enqueued_at: row.get(4)?,
            claimed_at: row.get(5)?,
        })
    }

    fn decode(self) -> Result<ControlCommandRecord, StoreError> {
        Ok(ControlCommandRecord {
            run_id: self.run_id,
            kind: self.kind,
            payload: json_object(&self.payload_json)?,
            enqueued_at: ts(&self.enqueued_at)?,
            claimed_at: opt_ts(self.claimed_at.as_deref())?,
            id: Some(self.id),
        })
    }
}

impl LifecycleStore for SqliteStore {
    fn create_lifecycle(&self, lifecycle: &Lifecycle) -> Result<(), StoreError> {
        let p = self.partition();
        self.with_retry(|conn| insert_lifecycle(conn, p, lifecycle))
    }

    fn update_lifecycle(
        &self,
        lifecycle: &Lifecycle,
        expected_version: u64,
    ) -> Result<(), StoreError> {
        let p = self.partition();
        self.with_retry(|conn| update_lifecycle_row(conn, p, lifecycle, expected_version))
    }

    fn load_lifecycle(&self, run_id: &str) -> Result<Option<Lifecycle>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| load_lifecycle_row(conn, p, run_id))
    }

    fn list_lifecycles(&self, filter: &LifecycleFilter) -> Result<Vec<Lifecycle>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| list_lifecycle_rows(conn, p, filter))
    }

    fn summarize_spend(&self, window: &SpendWindow) -> Result<SpendSummary, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| summarize_spend_rows(conn, p, window))
    }
}

impl TaskStore for SqliteStore {
    fn save_task(&self, task: &Task, now: DateTime<Utc>) -> Result<String, StoreError> {
        let content_hash = task_digest(task);
        let definition = task_definition(task)?;
        let now_iso = format_timestamp(&now);
        let goal = definition
            .get("goal")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let column = |key: &str| {
            definition
                .get(key)
                .cloned()
                .unwrap_or(Value::Null)
                .to_string()
        };
        let (graders_json, tags_json, context_json) =
            (column("graders"), column("tags"), column("context"));
        let p = self.partition();
        self.with_retry(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            ensure_task_identity(&tx, p, &task.id, &now_iso)?;
            tx.execute(
                "UPDATE tasks SET updated_at = ?1 WHERE project_id = ?2 AND id = ?3",
                params![now_iso, p, task.id],
            )
            .map_err(db)?;
            tx.execute(
                "INSERT OR IGNORE INTO task_versions (
                    project_id, task_id, content_hash, goal, graders_json, tags_json,
                    context_json, created_at
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    p,
                    task.id,
                    content_hash,
                    goal,
                    graders_json,
                    tags_json,
                    context_json,
                    now_iso
                ],
            )
            .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(content_hash.clone())
        })
    }

    fn load_task(
        &self,
        task_id: &str,
        content_hash: Option<&str>,
    ) -> Result<Option<Task>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| load_task_row(conn, p, task_id, content_hash))
    }

    fn load_task_for_run(&self, run_id: &str) -> Result<Option<Task>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| {
            let pinned: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT task_id, task_content_hash FROM lifecycles \
                     WHERE project_id = ?1 AND run_id = ?2",
                    params![p, run_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db)?;
            let Some((task_id, content_hash)) = pinned else {
                return Ok(None);
            };
            let content_hash = content_hash.filter(|h| !h.is_empty());
            load_task_row(conn, p, &task_id, content_hash.as_deref())
        })
    }
}

fn load_task_row(
    conn: &Connection,
    p: &str,
    task_id: &str,
    content_hash: Option<&str>,
) -> Result<Option<Task>, StoreError> {
    let read = |row: &Row<'_>| -> rusqlite::Result<(String, String, String, String)> {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    };
    let row = match content_hash {
        Some(hash) => conn
            .query_row(
                "SELECT goal, graders_json, tags_json, context_json
                 FROM task_versions WHERE project_id = ?1 AND task_id = ?2 AND content_hash = ?3",
                params![p, task_id, hash],
                read,
            )
            .optional(),
        None => conn
            .query_row(
                "SELECT goal, graders_json, tags_json, context_json
                 FROM task_versions WHERE project_id = ?1 AND task_id = ?2
                 ORDER BY created_at DESC, rowid DESC LIMIT 1",
                params![p, task_id],
                read,
            )
            .optional(),
    }
    .map_err(db)?;
    let Some((goal, graders_json, tags_json, context_json)) = row else {
        return Ok(None);
    };
    let mut definition = Map::new();
    definition.insert("goal".to_owned(), Value::String(goal));
    definition.insert("graders".to_owned(), serde_json::from_str(&graders_json)?);
    definition.insert("tags".to_owned(), serde_json::from_str(&tags_json)?);
    definition.insert("context".to_owned(), serde_json::from_str(&context_json)?);
    assemble_task(task_id, &definition).map(Some)
}

impl DomainEventStore for SqliteStore {
    fn append_domain_event(
        &self,
        event: &DomainEvent,
        expected_version: u64,
    ) -> Result<Lifecycle, StoreError> {
        let p = self.partition();
        let (folded, sequence) = self.with_retry(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let folded = match &event.payload {
                DomainEventPayload::LifecycleInitialized(_) => {
                    let seeded = apply(None, event)?;
                    insert_lifecycle(&tx, p, &seeded)?;
                    seeded
                }
                _ => {
                    let current = load_lifecycle_row(&tx, p, &event.run_id)?
                        .ok_or_else(|| StoreError::lifecycle_not_found(&event.run_id))?;
                    if current.version != expected_version {
                        return Err(StoreError::optimistic_concurrency(
                            &event.run_id,
                            expected_version,
                            current.version,
                        ));
                    }
                    let folded = apply(Some(&current), event)?;
                    update_lifecycle_row(&tx, p, &folded, expected_version)?;
                    project_domain_event(&tx, p, event, &folded)?;
                    folded
                }
            };
            let sequence = insert_domain_event(&tx, p, event)?;
            tx.commit().map_err(db)?;
            Ok((folded, sequence))
        })?;
        self.notifier.notify(&event.run_id, sequence);
        Ok(folded)
    }

    fn list_domain_events(&self, run_id: &str) -> Result<Vec<DomainEvent>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| list_domain_event_rows(conn, p, run_id))
    }

    fn latest_domain_event_of_kind(
        &self,
        run_id: &str,
        kind: DomainEventKind,
    ) -> Result<Option<DomainEvent>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| latest_domain_event_row_of_kind(conn, p, run_id, kind))
    }
}

impl AttemptStore for SqliteStore {
    fn save_attempt(
        &self,
        run_id: &str,
        attempt: &Attempt,
        expected_version: Option<u64>,
    ) -> Result<(), StoreError> {
        let p = self.partition();
        self.with_retry(|conn| {
            let Some(expected) = expected_version else {
                return upsert_attempt(conn, p, run_id, attempt);
            };
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let actual = stored_version(&tx, p, run_id)?
                .ok_or_else(|| StoreError::lifecycle_not_found(run_id))?;
            if actual != expected {
                return Err(StoreError::optimistic_concurrency(run_id, expected, actual));
            }
            upsert_attempt(&tx, p, run_id, attempt)?;
            tx.commit().map_err(db)
        })
    }

    fn load_attempt(&self, run_id: &str, number: u32) -> Result<Option<Attempt>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| load_attempt_row(conn, p, run_id, number))
    }

    fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| list_attempt_rows(conn, p, run_id))
    }
}

impl GraderResultStore for SqliteStore {
    fn append_grader_result(
        &self,
        result: &GraderResultRecord,
    ) -> Result<GraderResultRecord, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| insert_grader_result(conn, p, result))
    }

    fn list_grader_results(
        &self,
        run_id: &str,
        attempt_number: u32,
    ) -> Result<Vec<GraderResultRecord>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| list_grader_result_rows(conn, p, run_id, attempt_number))
    }
}

impl ControlCommandStore for SqliteStore {
    fn enqueue_command(
        &self,
        run_id: &str,
        kind: &str,
        payload: JsonObject,
        now: DateTime<Utc>,
    ) -> Result<ControlCommandRecord, StoreError> {
        let payload_json = Value::Object(payload.clone()).to_string();
        let enqueued_at = format_timestamp(&now);
        let p = self.partition();
        let id = self.with_retry(|conn| {
            conn.execute(
                "INSERT INTO control_commands
                     (project_id, run_id, kind, payload_json, enqueued_at, claimed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
                params![p, run_id, kind, payload_json, enqueued_at],
            )
            .map_err(db)?;
            Ok(conn.last_insert_rowid())
        })?;
        let mut record = ControlCommandRecord::pending(run_id, kind, payload, now);
        record.id = Some(id);
        Ok(record)
    }

    fn claim_commands(
        &self,
        run_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<ControlCommandRecord>, StoreError> {
        let claimed_at = format_timestamp(&now);
        let p = self.partition();
        let mut records = self.with_retry(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            let raws = {
                let mut stmt = tx
                    .prepare_cached(
                        "UPDATE control_commands SET claimed_at = ?1
                         WHERE project_id = ?2 AND run_id = ?3 AND claimed_at IS NULL
                         RETURNING id, run_id, kind, payload_json, enqueued_at, claimed_at",
                    )
                    .map_err(db)?;
                stmt.query_map(params![claimed_at, p, run_id], RawControlCommand::read)
                    .map_err(db)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db)?
            };
            tx.commit().map_err(db)?;
            raws.into_iter()
                .map(RawControlCommand::decode)
                .collect::<Result<Vec<_>, _>>()
        })?;
        records.sort_by_key(|r| r.id);
        Ok(records)
    }

    fn delete_command(&self, command_id: i64) -> Result<(), StoreError> {
        let p = self.partition();
        self.with_retry(|conn| {
            conn.execute(
                "DELETE FROM control_commands WHERE project_id = ?1 AND id = ?2",
                params![p, command_id],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn pending_commands(&self, run_id: &str) -> Result<Vec<ControlCommandRecord>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, run_id, kind, payload_json, enqueued_at, claimed_at
                     FROM control_commands
                     WHERE project_id = ?1 AND run_id = ?2 AND claimed_at IS NULL
                     ORDER BY id",
                )
                .map_err(db)?;
            let raws = stmt
                .query_map(params![p, run_id], RawControlCommand::read)
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)?;
            raws.into_iter()
                .map(RawControlCommand::decode)
                .collect::<Result<Vec<_>, _>>()
        })
    }
}

impl LedgerStore for SqliteStore {
    fn append_transcript(&self, record: &TranscriptRecord) -> Result<TranscriptRecord, StoreError> {
        let bytes = i64::try_from(record.bytes).map_err(|_| {
            StoreError::backend(std::io::Error::other("transcripts.bytes exceeds i64"))
        })?;
        let created_at = format_timestamp(&record.created_at);
        let p = self.partition();
        let id = self.with_retry(|conn| {
            conn.execute(
                "INSERT INTO transcripts (project_id, run_id, uri, sha256, bytes, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    p,
                    record.run_id,
                    record.uri,
                    record.sha256,
                    bytes,
                    created_at
                ],
            )
            .map_err(db)?;
            Ok(conn.last_insert_rowid())
        })?;
        let mut stored = record.clone();
        stored.id = Some(id);
        Ok(stored)
    }

    fn list_transcripts(&self) -> Result<Vec<TranscriptRecord>, StoreError> {
        let p = self.partition();
        self.with_retry(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, run_id, uri, sha256, bytes, created_at FROM transcripts
                     WHERE project_id = ?1 ORDER BY created_at, id",
                )
                .map_err(db)?;
            let raws = stmt
                .query_map(params![p], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                })
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)?;
            raws.into_iter()
                .map(|(id, run_id, uri, sha256, bytes, created_at)| {
                    Ok(TranscriptRecord {
                        run_id,
                        uri,
                        sha256,
                        bytes: u64::try_from(bytes).unwrap_or_default(),
                        created_at: ts(&created_at)?,
                        id: Some(id),
                    })
                })
                .collect()
        })
    }

    fn append_ledger_entry(&self, entry: &LedgerEntry) -> Result<LedgerEntry, StoreError> {
        let payload_json = Value::Object(entry.payload.clone()).to_string();
        let at = format_timestamp(&entry.at);
        let p = self.partition();
        let id = self.with_retry(|conn| {
            conn.execute(
                "INSERT INTO audit_log (project_id, kind, at, run_id, payload_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![p, entry.kind, at, entry.run_id, payload_json],
            )
            .map_err(db)?;
            Ok(conn.last_insert_rowid())
        })?;
        let mut stored = entry.clone();
        stored.id = Some(id);
        Ok(stored)
    }

    fn list_ledger_entries(&self, filter: &LedgerFilter) -> Result<Vec<LedgerEntry>, StoreError> {
        let p = self.partition();
        let prefix = filter.kind_prefix.clone().unwrap_or_default();
        let limit = filter
            .newest
            .map_or(-1, |n| i64::try_from(n).unwrap_or(i64::MAX));
        self.with_retry(|conn| {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT id, kind, at, run_id, payload_json FROM (
                         SELECT id, kind, at, run_id, payload_json FROM audit_log
                         WHERE project_id = ?1 AND substr(kind, 1, length(?2)) = ?2
                         ORDER BY at DESC, id DESC LIMIT ?3
                     ) ORDER BY at, id",
                )
                .map_err(db)?;
            let raws = stmt
                .query_map(params![p, prefix, limit], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)?;
            raws.into_iter()
                .map(|(id, kind, at, run_id, payload_json)| {
                    Ok(LedgerEntry {
                        kind,
                        at: ts(&at)?,
                        run_id,
                        payload: json_object(&payload_json)?,
                        id: Some(id),
                    })
                })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::LifecycleInitialized;
    use crate::lifecycle::StopReason;
    use crate::store::{HarnessStore, StoreConflictError};
    use std::collections::BTreeSet;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_780_000_000 + secs, 0).unwrap()
    }

    fn table_names(store: &SqliteStore) -> BTreeSet<String> {
        store.with_connection(table_names_of)
    }

    fn table_names_of(conn: &Connection) -> BTreeSet<String> {
        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' \
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn schema_is_embedded_from_the_canonical_file() {
        assert!(SCHEMA_SQL.contains("PRAGMA journal_mode = WAL"));
        assert!(SCHEMA_SQL.contains("PRAGMA foreign_keys = ON"));
        assert!(
            SCHEMA_SQL
                .contains("INSERT OR IGNORE INTO schema_version (version, id) VALUES (15, 1)")
        );
    }

    #[test]
    fn every_partitioned_table_has_a_create_statement() {
        for table in PARTITIONED_TABLES.iter().chain([&VERSION_TABLE]) {
            assert!(
                crate::schema_ddl::create_table_statement(SCHEMA_SQL, table).is_some(),
                "{table}"
            );
        }
    }

    #[test]
    fn every_table_but_the_version_sentinel_is_partitioned() {
        let store = SqliteStore::in_memory().unwrap();
        store.with_connection(|conn| {
            for table in table_names_of(conn) {
                let columns = table_columns(conn, &table).unwrap();
                if table == VERSION_TABLE {
                    assert_eq!(columns.first().map(String::as_str), Some("version"));
                    assert!(!columns.contains(&"project_id".to_owned()));
                } else {
                    assert!(columns.contains(&"project_id".to_owned()), "{table}");
                }
            }
        });
    }

    #[test]
    fn bootstrap_creates_every_schema_table() {
        let store = SqliteStore::in_memory().unwrap();
        let expected: BTreeSet<String> = [
            "tasks",
            "task_versions",
            "lifecycles",
            "attempts",
            "events",
            "grader_results",
            "schema_version",
            "control_commands",
            "transcripts",
            "audit_log",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(table_names(&store), expected);
    }

    #[test]
    fn concurrent_openers_of_a_fresh_file_all_bootstrap_it() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..20 {
            let path = dir.path().join(format!("race-{round}.db"));
            let openers = 8;
            let barrier = Arc::new(std::sync::Barrier::new(openers));
            let handles: Vec<_> = (0..openers)
                .map(|_| {
                    let path = path.clone();
                    let barrier = Arc::clone(&barrier);
                    std::thread::spawn(move || {
                        barrier.wait();
                        SqliteStore::open(&path).map(|_| ())
                    })
                })
                .collect();
            for handle in handles {
                let opened = handle.join().unwrap();
                assert!(opened.is_ok(), "round {round}: {opened:?}");
            }
        }
    }

    #[test]
    fn bootstrap_is_idempotent_across_reopens_and_installs_triggers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("boot.db");
        SqliteStore::open(&path).unwrap().close().unwrap();
        let store = SqliteStore::open(&path).unwrap();
        let triggers: BTreeSet<String> = store.with_connection(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'trigger' \
                     AND tbl_name = 'grader_results'",
                )
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        });
        assert_eq!(
            triggers,
            ["grader_results_no_update", "grader_results_no_delete"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
    }

    fn lifecycle_indexes(store: &SqliteStore) -> BTreeSet<String> {
        store.with_connection(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'index' \
                     AND tbl_name = 'lifecycles' AND name LIKE 'idx_%'",
                )
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        })
    }

    #[test]
    fn bootstrap_adds_lifecycle_indexes_to_an_existing_database() {
        let expected: BTreeSet<String> = [
            "idx_lifecycles_status",
            "idx_lifecycles_task_id",
            "idx_lifecycles_updated_at",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("indexes.db");
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(lifecycle_indexes(&store), expected);
        store.with_connection(|conn| {
            conn.execute_batch(
                "DROP INDEX idx_lifecycles_status; \
                 DROP INDEX idx_lifecycles_task_id; \
                 DROP INDEX idx_lifecycles_updated_at;",
            )
            .unwrap();
        });
        assert!(lifecycle_indexes(&store).is_empty());
        store.close().unwrap();
        let reopened = SqliteStore::open(&path).unwrap();
        assert_eq!(lifecycle_indexes(&reopened), expected);
        let plan: Vec<String> = reopened.with_connection(|conn| {
            let mut stmt = conn
                .prepare(
                    "EXPLAIN QUERY PLAN SELECT run_id FROM lifecycles \
                     WHERE project_id = 'p' AND task_id = 't'",
                )
                .unwrap();
            stmt.query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        });
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_lifecycles_task_id")),
            "{plan:?}"
        );
    }

    #[test]
    fn pragmas_apply_on_every_connection_and_wal_persists() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.db");
        let s1 = SqliteStore::open(&path).unwrap();
        let s2 = SqliteStore::open(&path).unwrap();
        for store in [&s1, &s2] {
            let (fk, mode): (i64, String) = store.with_connection(|conn| {
                (
                    conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                        .unwrap(),
                    conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))
                        .unwrap(),
                )
            });
            assert_eq!(fk, 1);
            assert_eq!(mode, "wal");
        }
        s2.close().unwrap();
        s1.close().unwrap();
        let raw = Connection::open(&path).unwrap();
        let mode: String = raw
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
    }

    #[test]
    fn foreign_keys_reject_orphan_event_insert() {
        let store = SqliteStore::in_memory().unwrap();
        let err = store.with_connection(|conn| {
            conn.execute(
                "INSERT INTO events (run_id, ts, kind, payload_json, sequence) \
                 VALUES ('missing-run', '2024-01-01T00:00:00+00:00', 'x', '{}', 1)",
                [],
            )
            .unwrap_err()
        });
        assert!(matches!(
            err,
            rusqlite::Error::SqliteFailure(ffi, _) if ffi.code == ErrorCode::ConstraintViolation
        ));
    }

    #[test]
    fn grader_results_are_append_only_at_the_db_level() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
            .unwrap();
        store
            .save_attempt("r1", &Attempt::new(1, at(0), "r1"), None)
            .unwrap();
        let receipt = GraderResultRecord {
            run_id: "r1".into(),
            attempt_number: 1,
            ordinal: 0,
            grader_type: GraderType::Command,
            grader_spec: json_object(r#"{"type": "command", "run": "true"}"#).unwrap(),
            passed: true,
            duration_ms: 1,
            payload: json_object(r#"{"exit_code": 0}"#).unwrap(),
            ts: at(0),
            grader_name: None,
            id: None,
        };
        store.append_grader_result(&receipt).unwrap();
        for sql in [
            "UPDATE grader_results SET passed = 0 WHERE id = 1",
            "DELETE FROM grader_results WHERE id = 1",
        ] {
            let err = store.with_connection(|conn| conn.execute(sql, []).unwrap_err());
            assert!(err.to_string().contains("append-only"), "{sql}: {err}");
        }
        assert_eq!(store.list_grader_results("r1", 1).unwrap().len(), 1);
    }

    #[test]
    fn lifecycle_state_survives_close_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("durable.db");
        let s1 = SqliteStore::open(&path).unwrap();
        let mut lc = Lifecycle::new("t").with_run_id("r1");
        lc.transition_to(Status::Ready, "", Some(at(1))).unwrap();
        lc.blocked_requires_json = Some(r#"[{"type": "file_exists", "path": "/tmp/x"}]"#.into());
        s1.create_lifecycle(&lc).unwrap();
        s1.close().unwrap();
        let s2 = SqliteStore::open(&path).unwrap();
        let loaded = s2.load_lifecycle("r1").unwrap().unwrap();
        assert_eq!(loaded.status, Status::Ready);
        assert_eq!(loaded.version, 2);
        assert_eq!(loaded.blocked_requires_json, lc.blocked_requires_json);
        assert_eq!(loaded.timestamps.get(&Status::Ready), Some(&at(1)));
    }

    #[test]
    fn optimistic_concurrency_conflict_across_two_open_stores() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("concurrency.db");
        let s1 = SqliteStore::open(&path).unwrap();
        let s2 = SqliteStore::open(&path).unwrap();
        s1.create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
            .unwrap();
        let mut loaded = s1.load_lifecycle("r1").unwrap().unwrap();
        loaded
            .transition_to(Status::Ready, "", Some(at(1)))
            .unwrap();
        s1.update_lifecycle(&loaded, 1).unwrap();

        let mut stale = Lifecycle::new("t").with_run_id("r1");
        stale.status = Status::Ready;
        stale.version = 2;
        let err = s2.update_lifecycle(&stale, 1).unwrap_err();
        assert_eq!(
            err.as_conflict(),
            Some(&StoreConflictError::OptimisticConcurrency {
                run_id: "r1".into(),
                expected_version: 1,
                actual_version: 2,
            })
        );
        assert_eq!(s2.load_lifecycle("r1").unwrap().unwrap().version, 2);
    }

    #[test]
    fn a_newer_schema_version_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mismatch.db");
        SqliteStore::open(&path).unwrap().close().unwrap();
        let raw = Connection::open(&path).unwrap();
        raw.execute(
            "UPDATE schema_version SET version = ?1 WHERE id = 1",
            params![CURRENT_SCHEMA_VERSION + 99],
        )
        .unwrap();
        raw.close().unwrap();
        let err = SqliteStore::open(&path).unwrap_err();
        assert!(err.is_schema_mismatch());
        assert!(err.to_string().contains("newer flywheel"), "{err}");
        let StoreError::Schema(schema) = err else {
            panic!("expected schema error");
        };
        assert_eq!(schema.observed_version, Some(CURRENT_SCHEMA_VERSION + 99));
        assert_eq!(schema.expected_version, CURRENT_SCHEMA_VERSION);
        let err = SqliteStore::upgrade(&path, "p").unwrap_err();
        assert!(err.to_string().contains("newer flywheel"), "{err}");
        assert_eq!(
            recorded(&path),
            Recorded::Version(Some(CURRENT_SCHEMA_VERSION + 99))
        );
    }

    fn recorded(path: &Path) -> Recorded {
        let raw = Connection::open(path).unwrap();
        recorded_version(&raw, VERSION_TABLE).unwrap()
    }

    #[test]
    fn a_behind_schema_is_refused_naming_the_upgrade_and_the_upgrade_fixes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("behind.db");
        let store = SqliteStore::open_partition(&path, "proj-a").unwrap();
        store
            .create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
            .unwrap();
        store.close().unwrap();
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch("UPDATE schema_version SET version = version - 1")
            .unwrap();
        raw.close().unwrap();

        let err = SqliteStore::open_partition(&path, "proj-a").unwrap_err();
        assert!(err.is_schema_mismatch());
        assert!(err.to_string().contains("fw db upgrade"), "{err}");

        let upgrade = SqliteStore::upgrade(&path, "proj-a").unwrap();
        assert_eq!(upgrade.from, Some(CURRENT_SCHEMA_VERSION - 1));
        assert_eq!(upgrade.to, CURRENT_SCHEMA_VERSION);
        assert!(upgrade.partitioned.is_empty());
        let again = SqliteStore::upgrade(&path, "proj-a").unwrap();
        assert!(again.is_noop(), "{again:?}");
        let reopened = SqliteStore::open_partition(&path, "proj-a").unwrap();
        assert!(reopened.load_lifecycle("r1").unwrap().is_some());
    }

    fn seed_v12(path: &Path) {
        let raw = Connection::open(path).unwrap();
        raw.execute_batch(include_str!("../tests/fixtures/persistence-schema-v12.sql"))
            .unwrap();
        raw.execute_batch(
            "INSERT INTO tasks (id, first_seen_at, updated_at)
               VALUES ('t1', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00');
             INSERT INTO task_versions
               (task_id, content_hash, goal, graders_json, tags_json, context_json, created_at)
               VALUES ('t1', 'h1', 'Goal.', '[{\"type\": \"command\", \"run\": \"true\"}]',
                       '[]', 'null', '2026-01-01T00:00:00+00:00');
             INSERT INTO lifecycles
               (run_id, task_id, status, version, retries, timestamps_json, updated_at,
                task_content_hash, source)
               VALUES ('run-old', 't1', 'running', 3, 0, '{}', '2026-01-01T00:00:00+00:00',
                       'h1', 'owner/repo#1');
             INSERT INTO attempts (run_id, number, started_at, input_tokens)
               VALUES ('run-old', 1, '2026-01-01T00:00:00+00:00', 42);
             INSERT INTO events (run_id, attempt_number, ts, kind, payload_json, sequence)
               VALUES ('run-old', NULL, '2026-01-01T00:00:00+00:00', 'lifecycle_initialized',
                       '{\"task_id\": \"t1\"}', 1);
             INSERT INTO grader_results
               (run_id, attempt_number, ordinal, grader_type, grader_spec_json, passed,
                duration_ms, payload_json, ts)
               VALUES ('run-old', 1, 0, 'command', '{\"type\": \"command\", \"run\": \"true\"}',
                       1, 5, '{\"exit_code\": 0}', '2026-01-01T00:00:00+00:00');
             INSERT INTO control_commands (run_id, kind, payload_json, enqueued_at)
               VALUES ('run-old', 'interrupt', '{}', '2026-01-01T00:00:00+00:00');",
        )
        .unwrap();
        raw.close().unwrap();
    }

    #[test]
    fn a_v12_store_is_refused_then_upgraded_in_place_with_its_rows_keyed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v12.db");
        seed_v12(&path);
        let err = SqliteStore::open_partition(&path, "proj-x").unwrap_err();
        assert!(err.to_string().contains("fw db upgrade"), "{err}");
        assert_eq!(recorded(&path), Recorded::Version(Some(12)));

        let upgrade = SqliteStore::upgrade(&path, "proj-x").unwrap();
        assert_eq!(upgrade.from, Some(12));
        assert_eq!(upgrade.to, CURRENT_SCHEMA_VERSION);
        assert_eq!(
            upgrade.partitioned,
            PARTITIONED_TABLES
                .iter()
                .filter(|t| !LEDGER_TABLES.contains(t))
                .map(|t| (*t).to_owned())
                .collect::<Vec<_>>()
        );

        let store = SqliteStore::open_partition(&path, "proj-x").unwrap();
        let lifecycle = store.load_lifecycle("run-old").unwrap().unwrap();
        assert_eq!(lifecycle.version, 3);
        assert_eq!(lifecycle.source, "owner/repo#1");
        assert_eq!(lifecycle.attempts.len(), 1);
        assert_eq!(lifecycle.attempts[0].input_tokens, 42);
        assert_eq!(lifecycle.attempts[0].stop_reason, None);
        assert_eq!(store.list_domain_events("run-old").unwrap().len(), 1);
        assert_eq!(store.list_grader_results("run-old", 1).unwrap().len(), 1);
        assert_eq!(store.pending_commands("run-old").unwrap().len(), 1);
        assert_eq!(
            store.load_task_for_run("run-old").unwrap().unwrap().id,
            "t1"
        );
        let receipt = store.list_grader_results("run-old", 1).unwrap().remove(0);
        let appended = store.append_grader_result(&receipt).unwrap();
        assert!(appended.id > receipt.id);
        let other = SqliteStore::open_partition(&path, "proj-y").unwrap();
        assert!(other.load_lifecycle("run-old").unwrap().is_none());
        assert!(other.load_task("t1", None).unwrap().is_none());
        assert_eq!(lifecycle_indexes(&store).len(), 3);
        let err = store
            .with_connection(|conn| conn.execute("DELETE FROM grader_results", []).unwrap_err());
        assert!(err.to_string().contains("append-only"), "{err}");
        store.with_connection(|conn| {
            assert_eq!(
                table_columns(conn, VERSION_TABLE)
                    .unwrap()
                    .first()
                    .map(String::as_str),
                Some("version")
            );
        });
        store.close().unwrap();
        other.close().unwrap();
        assert!(SqliteStore::upgrade(&path, "proj-x").unwrap().is_noop());
    }

    fn seed_v13(path: &Path) {
        let raw = Connection::open(path).unwrap();
        raw.execute_batch(include_str!("../tests/fixtures/persistence-schema-v13.sql"))
            .unwrap();
        raw.execute_batch(
            "INSERT INTO tasks (project_id, id, first_seen_at, updated_at)
               VALUES ('proj-x', 't1', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00');
             INSERT INTO task_versions
               (project_id, task_id, content_hash, goal, graders_json, tags_json, context_json,
                created_at)
               VALUES ('proj-x', 't1', 'h1', 'Goal.', '[{\"type\": \"command\", \"run\": \"true\"}]',
                       '[]', 'null', '2026-01-01T00:00:00+00:00');
             INSERT INTO lifecycles
               (project_id, run_id, task_id, status, version, retries, timestamps_json,
                updated_at, task_content_hash)
               VALUES ('proj-x', 'run-13', 't1', 'done', 5, 0, '{}',
                       '2026-01-01T00:00:00+00:00', 'h1');
             INSERT INTO attempts (project_id, run_id, number, started_at, outcome)
               VALUES ('proj-x', 'run-13', 1, '2026-01-01T00:00:00+00:00', 'succeeded');",
        )
        .unwrap();
        raw.close().unwrap();
    }

    #[test]
    fn a_v13_store_is_refused_then_upgraded_with_the_ledger_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v13.db");
        seed_v13(&path);
        let err = SqliteStore::open_partition(&path, "proj-x").unwrap_err();
        assert!(err.to_string().contains("fw db upgrade"), "{err}");
        assert_eq!(recorded(&path), Recorded::Version(Some(13)));
        {
            let raw = Connection::open(&path).unwrap();
            assert!(!table_exists(&raw, "transcripts").unwrap());
            assert!(!table_exists(&raw, "audit_log").unwrap());
        }

        let upgrade = SqliteStore::upgrade(&path, "proj-x").unwrap();
        assert_eq!(upgrade.from, Some(13));
        assert_eq!(upgrade.to, CURRENT_SCHEMA_VERSION);
        assert!(upgrade.partitioned.is_empty());
        assert_eq!(
            recorded(&path),
            Recorded::Version(Some(CURRENT_SCHEMA_VERSION))
        );

        let store = SqliteStore::open_partition(&path, "proj-x").unwrap();
        let lifecycle = store.load_lifecycle("run-13").unwrap().unwrap();
        assert_eq!(lifecycle.version, 5);
        assert_eq!(lifecycle.attempts.len(), 1);
        assert_eq!(lifecycle.attempts[0].stop_reason, None);
        let row = store
            .append_transcript(&TranscriptRecord {
                run_id: "run-13".into(),
                uri: "file:///tmp/run-13.jsonl".into(),
                sha256: "0".repeat(64),
                bytes: 9,
                created_at: at(1),
                id: None,
            })
            .unwrap();
        assert_eq!(store.list_transcripts().unwrap(), vec![row]);
        let entry = store
            .append_ledger_entry(&LedgerEntry::new(
                "autopilot.cycle",
                at(2),
                JsonObject::new(),
            ))
            .unwrap();
        assert_eq!(
            store.list_ledger_entries(&LedgerFilter::default()).unwrap(),
            vec![entry]
        );
        for statement in [
            "DELETE FROM transcripts",
            "UPDATE transcripts SET bytes = 0",
            "DELETE FROM audit_log",
            "UPDATE audit_log SET kind = 'x'",
        ] {
            let err = store.with_connection(|conn| conn.execute(statement, []).unwrap_err());
            assert!(
                err.to_string().contains("append-only"),
                "{statement}: {err}"
            );
        }
        store.close().unwrap();
        assert!(SqliteStore::upgrade(&path, "proj-x").unwrap().is_noop());
    }

    fn seed_v14(path: &Path) {
        let raw = Connection::open(path).unwrap();
        raw.execute_batch(include_str!("../tests/fixtures/persistence-schema-v14.sql"))
            .unwrap();
        raw.execute_batch(
            "INSERT INTO tasks (project_id, id, first_seen_at, updated_at)
               VALUES ('proj-x', 't1', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00');
             INSERT INTO task_versions
               (project_id, task_id, content_hash, goal, graders_json, tags_json, context_json,
                created_at)
               VALUES ('proj-x', 't1', 'h1', 'Goal.', '[{\"type\": \"command\", \"run\": \"true\"}]',
                       '[]', 'null', '2026-01-01T00:00:00+00:00');
             INSERT INTO lifecycles
               (project_id, run_id, task_id, status, version, retries, timestamps_json,
                updated_at, task_content_hash, source)
               VALUES ('proj-x', 'run-14', 't1', 'running', 7, 1, '{}',
                       '2026-01-01T00:00:00+00:00', 'h1', 'owner/repo#14');
             INSERT INTO attempts
               (project_id, run_id, number, attempt_run_id, started_at, ended_at, outcome,
                agent_output, error, agent_context_json, input_tokens, turns, total_cost_usd)
               VALUES ('proj-x', 'run-14', 1, 'run-14', '2026-01-01T00:00:00+00:00',
                       '2026-01-01T00:01:00+00:00', 'agent_error', 'out', 'boom',
                       '{\"model_id\": \"m\"}', 42, 3, 0.25);
             INSERT INTO attempts (project_id, run_id, number, started_at)
               VALUES ('proj-x', 'run-14', 2, '2026-01-01T00:02:00+00:00');
             INSERT INTO events
               (project_id, run_id, attempt_number, ts, kind, payload_json, sequence)
               VALUES ('proj-x', 'run-14', NULL, '2026-01-01T00:00:00+00:00',
                       'lifecycle_initialized', '{\"task_id\": \"t1\"}', 1);
             INSERT INTO grader_results
               (project_id, run_id, attempt_number, ordinal, grader_type, grader_spec_json,
                passed, duration_ms, payload_json, ts)
               VALUES ('proj-x', 'run-14', 1, 0, 'command',
                       '{\"type\": \"command\", \"run\": \"true\"}', 0, 5,
                       '{\"exit_code\": 1}', '2026-01-01T00:01:00+00:00');
             INSERT INTO control_commands (project_id, run_id, kind, payload_json, enqueued_at)
               VALUES ('proj-x', 'run-14', 'interrupt', '{}', '2026-01-01T00:00:00+00:00');
             INSERT INTO transcripts (project_id, run_id, uri, sha256, bytes, created_at)
               VALUES ('proj-x', 'run-14', 'file:///tmp/run-14.jsonl', 'ab', 9,
                       '2026-01-01T00:01:00+00:00');
             INSERT INTO audit_log (project_id, kind, at, run_id, payload_json)
               VALUES ('proj-x', 'autopilot.cycle', '2026-01-01T00:01:00+00:00', NULL, '{}');",
        )
        .unwrap();
        raw.close().unwrap();
    }

    fn table_rows(
        conn: &Connection,
        table: &str,
        columns: &[String],
    ) -> Vec<Vec<rusqlite::types::Value>> {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {} FROM {table} ORDER BY rowid",
                columns.join(", ")
            ))
            .unwrap();
        stmt.query_map([], |row| {
            (0..columns.len())
                .map(|i| row.get::<_, rusqlite::types::Value>(i))
                .collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    #[test]
    fn a_v14_store_upgrades_keeping_every_row_with_a_null_stop_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v14.db");
        seed_v14(&path);
        let err = SqliteStore::open_partition(&path, "proj-x").unwrap_err();
        assert!(err.to_string().contains("fw db upgrade"), "{err}");
        assert_eq!(recorded(&path), Recorded::Version(Some(14)));
        let before: Vec<(Vec<String>, Vec<Vec<rusqlite::types::Value>>)> = {
            let raw = Connection::open(&path).unwrap();
            assert!(
                !table_columns(&raw, "attempts")
                    .unwrap()
                    .contains(&"stop_reason_json".to_owned())
            );
            PARTITIONED_TABLES
                .iter()
                .map(|table| {
                    let columns = table_columns(&raw, table).unwrap();
                    let rows = table_rows(&raw, table, &columns);
                    assert!(!rows.is_empty(), "{table} seeded");
                    (columns, rows)
                })
                .collect()
        };

        let upgrade = SqliteStore::upgrade(&path, "proj-x").unwrap();
        assert_eq!(upgrade.from, Some(14));
        assert_eq!(upgrade.to, CURRENT_SCHEMA_VERSION);
        assert!(upgrade.partitioned.is_empty());
        assert_eq!(
            recorded(&path),
            Recorded::Version(Some(CURRENT_SCHEMA_VERSION))
        );
        {
            let raw = Connection::open(&path).unwrap();
            for (table, (columns, rows)) in PARTITIONED_TABLES.iter().zip(&before) {
                assert_eq!(&table_rows(&raw, table, columns), rows, "{table}");
            }
            let reasons: Vec<Option<String>> = raw
                .prepare("SELECT stop_reason_json FROM attempts ORDER BY rowid")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(reasons, vec![None, None]);
        }

        let store = SqliteStore::open_partition(&path, "proj-x").unwrap();
        let lifecycle = store.load_lifecycle("run-14").unwrap().unwrap();
        assert_eq!(lifecycle.version, 7);
        assert_eq!(lifecycle.source, "owner/repo#14");
        assert_eq!(lifecycle.attempts.len(), 2);
        assert_eq!(lifecycle.attempts[0].outcome, Some(Outcome::AgentError));
        assert_eq!(lifecycle.attempts[0].input_tokens, 42);
        assert!(lifecycle.attempts.iter().all(|a| a.stop_reason.is_none()));
        let listed = store.list_lifecycles(&LifecycleFilter::default()).unwrap();
        assert!(listed[0].attempts.iter().all(|a| a.stop_reason.is_none()));
        let mut open = store.load_attempt("run-14", 2).unwrap().unwrap();
        open.stop_reason = Some(StopReason::Crash);
        store.save_attempt("run-14", &open, None).unwrap();
        assert_eq!(store.load_attempt("run-14", 2).unwrap().unwrap(), open);
        assert_eq!(
            store
                .load_attempt("run-14", 1)
                .unwrap()
                .unwrap()
                .stop_reason,
            None
        );
        store.close().unwrap();
        assert!(SqliteStore::upgrade(&path, "proj-x").unwrap().is_noop());
    }

    #[test]
    fn ledger_rows_are_partitioned_ordered_and_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.db");
        let a = SqliteStore::open_partition(&path, "a").unwrap();
        let b = SqliteStore::open_partition(&path, "b").unwrap();
        for (kind, secs) in [
            ("autopilot.decision", 3),
            ("autopilot.cycle", 1),
            ("hub.merge", 2),
            ("autopilot.cycle", 4),
        ] {
            a.append_ledger_entry(
                &LedgerEntry::new(kind, at(secs), JsonObject::new()).with_run_id("r"),
            )
            .unwrap();
        }
        let all = a.list_ledger_entries(&LedgerFilter::default()).unwrap();
        let times: Vec<i64> = all
            .iter()
            .map(|e| e.at.timestamp() - at(0).timestamp())
            .collect();
        assert_eq!(times, [1, 2, 3, 4]);
        assert_eq!(all[0].run_id.as_deref(), Some("r"));
        let autopilot = a
            .list_ledger_entries(&LedgerFilter::kind_prefix("autopilot.").with_newest(2))
            .unwrap();
        let kinds: Vec<&str> = autopilot.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(kinds, ["autopilot.decision", "autopilot.cycle"]);
        assert!(
            b.list_ledger_entries(&LedgerFilter::default())
                .unwrap()
                .is_empty()
        );
        assert!(b.list_transcripts().unwrap().is_empty());
    }

    #[test]
    fn a_v11_store_upgrades_through_to_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v11.db");
        seed_v12(&path);
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "ALTER TABLE lifecycles DROP COLUMN source;
             UPDATE schema_version SET version = 11 WHERE id = 1;",
        )
        .unwrap();
        raw.close().unwrap();
        let upgrade = SqliteStore::upgrade(&path, "p").unwrap();
        assert_eq!(upgrade.from, Some(11));
        let store = SqliteStore::open_partition(&path, "p").unwrap();
        assert_eq!(store.load_lifecycle("run-old").unwrap().unwrap().source, "");
    }

    #[test]
    fn a_store_older_than_the_upgrade_floor_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v10.db");
        seed_v12(&path);
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch("UPDATE schema_version SET version = 10 WHERE id = 1;")
            .unwrap();
        raw.close().unwrap();
        let err = SqliteStore::upgrade(&path, "p").unwrap_err();
        assert!(err.to_string().contains("must be re-created"), "{err}");
        assert_eq!(recorded(&path), Recorded::Version(Some(10)));
    }

    #[test]
    fn upgrading_a_missing_store_creates_it_at_the_current_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.db");
        let upgrade = SqliteStore::upgrade(&path, "p").unwrap();
        assert_eq!(upgrade.from, None);
        assert_eq!(
            recorded(&path),
            Recorded::Version(Some(CURRENT_SCHEMA_VERSION))
        );
        SqliteStore::open_partition(&path, "p").unwrap();
    }

    #[test]
    fn a_failed_upgrade_rolls_back_every_step() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orphan.db");
        seed_v12(&path);
        let raw = Connection::open(&path).unwrap();
        raw.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO attempts (run_id, number, started_at)
               VALUES ('ghost', 1, '2026-01-01T00:00:00+00:00');",
        )
        .unwrap();
        raw.close().unwrap();
        let err = SqliteStore::upgrade(&path, "p").unwrap_err();
        assert!(err.to_string().contains("upgrade aborted"), "{err}");
        assert_eq!(recorded(&path), Recorded::Version(Some(12)));
        let raw = Connection::open(&path).unwrap();
        assert!(
            !table_columns(&raw, "lifecycles")
                .unwrap()
                .contains(&"project_id".to_owned())
        );
        assert!(
            !table_names_of(&raw)
                .iter()
                .any(|t| t.ends_with("__rebuild"))
        );
    }

    #[test]
    fn partitions_sharing_one_file_never_see_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        let a = SqliteStore::open_partition(&path, "proj-a").unwrap();
        let b = SqliteStore::open_partition(&path, "proj-b").unwrap();
        assert_eq!(a.partition(), "proj-a");
        for store in [&a, &b] {
            store
                .create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
                .unwrap();
            store
                .save_attempt("r1", &Attempt::new(1, at(0), "r1"), None)
                .unwrap();
            store
                .enqueue_command("r1", "interrupt", JsonObject::new(), at(0))
                .unwrap();
        }
        let mut lc = a.load_lifecycle("r1").unwrap().unwrap();
        lc.transition_to(Status::Ready, "", Some(at(1))).unwrap();
        a.update_lifecycle(&lc, 1).unwrap();
        assert_eq!(a.load_lifecycle("r1").unwrap().unwrap().version, 2);
        assert_eq!(b.load_lifecycle("r1").unwrap().unwrap().version, 1);
        assert_eq!(
            a.list_lifecycles(&LifecycleFilter::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(a.claim_commands("r1", at(2)).unwrap().len(), 1);
        assert_eq!(b.pending_commands("r1").unwrap().len(), 1);
        let unscoped = SqliteStore::open(&path).unwrap();
        assert!(unscoped.load_lifecycle("r1").unwrap().is_none());
        assert_eq!(unscoped.partition(), crate::store::DEFAULT_PARTITION);
    }

    #[test]
    fn fresh_store_records_current_schema_version() {
        let store = SqliteStore::in_memory().unwrap();
        let version: i64 = store.with_connection(|conn| {
            conn.query_row("SELECT version FROM schema_version WHERE id = 1", [], |r| {
                r.get(0)
            })
            .unwrap()
        });
        assert_eq!(version, i64::from(CURRENT_SCHEMA_VERSION));
    }

    #[test]
    fn source_persists_as_null_when_empty_and_round_trips_when_set() {
        let store = SqliteStore::in_memory().unwrap();
        let mut with_source = Lifecycle::new("t1").with_run_id("run-a");
        with_source.source = "owner/repo#7".into();
        store.create_lifecycle(&with_source).unwrap();
        store
            .create_lifecycle(&Lifecycle::new("t1").with_run_id("run-b"))
            .unwrap();
        assert_eq!(
            store.load_lifecycle("run-a").unwrap().unwrap().source,
            "owner/repo#7"
        );
        let raw: Option<String> = store.with_connection(|conn| {
            conn.query_row(
                "SELECT source FROM lifecycles WHERE run_id = 'run-b'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        });
        assert_eq!(raw, None);
        assert_eq!(store.load_lifecycle("run-b").unwrap().unwrap().source, "");
    }

    #[test]
    fn seed_event_carries_source_through_fold_and_replay() {
        let store = SqliteStore::in_memory().unwrap();
        let seed = DomainEvent::new(
            "run-s",
            at(0),
            DomainEventPayload::LifecycleInitialized(LifecycleInitialized {
                task_id: "t1".into(),
                source: ".flywheel/tasks/active/30-history/t1.json".into(),
                ..Default::default()
            }),
        );
        let folded = store.append_domain_event(&seed, 0).unwrap();
        assert_eq!(folded.source, ".flywheel/tasks/active/30-history/t1.json");
        let loaded = store.load_lifecycle("run-s").unwrap().unwrap();
        assert_eq!(loaded.source, folded.source);
        let replayed = crate::events::replay(&store.list_domain_events("run-s").unwrap()).unwrap();
        assert_eq!(replayed.source, folded.source);
        assert_eq!(store.notifier().watermark("run-s"), 1);
    }

    fn fast_backoff() -> SqliteStoreOptions {
        SqliteStoreOptions {
            busy_timeout: Duration::from_millis(25),
            backoff_base: Duration::from_millis(1),
            backoff_factor: 1.0,
            backoff_cap: Duration::from_millis(1),
            ..Default::default()
        }
    }

    #[test]
    fn locked_retry_returns_the_real_result_once_the_lock_clears() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked-retry.db");
        let holder: Arc<Mutex<Option<Connection>>> = Arc::new(Mutex::new(None));
        let release = {
            let holder = Arc::clone(&holder);
            Arc::new(move |_delay: Duration| {
                if let Some(blocker) = holder.lock().unwrap().take() {
                    blocker.execute_batch("ROLLBACK").unwrap();
                    blocker.close().unwrap();
                }
            }) as SleepFn
        };
        let store = SqliteStore::open_with(
            &path,
            SqliteStoreOptions {
                max_transient_retries: 5,
                transient_sleep: Some(release),
                ..fast_backoff()
            },
        )
        .unwrap();
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        *holder.lock().unwrap() = Some(blocker);

        let task = Task::new(
            "survive a held write lock",
            vec![crate::task::Grader::Command(
                crate::task::CommandGrader::new("true").unwrap(),
            )],
        )
        .with_id("t-locked");
        let digest = store.save_task(&task, at(0)).unwrap();
        assert_eq!(digest, task_digest(&task));
        assert_eq!(store.load_task("t-locked", None).unwrap().unwrap(), task);
        assert!(
            holder.lock().unwrap().is_none(),
            "the backoff released the blocker"
        );
    }

    #[test]
    fn locked_past_the_budget_surfaces_the_locked_error_not_a_fake_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("locked-classified.db");
        let waits = Arc::new(Mutex::new(Vec::new()));
        let record = {
            let waits = Arc::clone(&waits);
            Arc::new(move |delay: Duration| waits.lock().unwrap().push(delay)) as SleepFn
        };
        let store = SqliteStore::open_with(
            &path,
            SqliteStoreOptions {
                max_transient_retries: 2,
                transient_sleep: Some(record),
                ..fast_backoff()
            },
        )
        .unwrap();
        let blocker = Connection::open(&path).unwrap();
        blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
        let err = store
            .create_lifecycle(&Lifecycle::new("t").with_run_id("r1"))
            .unwrap_err();
        assert!(is_locked(&err), "{err}");
        assert!(err.to_string().to_lowercase().contains("locked"));
        assert_eq!(waits.lock().unwrap().len(), 2);
        assert!(store.load_lifecycle("r1").unwrap().is_none());
        blocker.execute_batch("ROLLBACK").unwrap();
    }

    #[test]
    fn backoff_schedule_is_capped_exponential() {
        let options = SqliteStoreOptions::default();
        assert_eq!(options.delay_for(0), Duration::from_millis(500));
        assert_eq!(options.delay_for(1), Duration::from_secs(1));
        assert_eq!(options.delay_for(3), Duration::from_secs(4));
        assert_eq!(options.delay_for(30), DEFAULT_BACKOFF_CAP);
        assert!(format!("{options:?}").contains("busy_timeout"));
    }

    #[test]
    fn backoff_past_i32_exponent_range_stays_at_the_cap() {
        let options = SqliteStoreOptions::default();
        let past_i32 = u32::try_from(i32::MAX).unwrap() + 1;
        assert_eq!(options.delay_for(past_i32), DEFAULT_BACKOFF_CAP);
        assert_eq!(options.delay_for(u32::MAX), DEFAULT_BACKOFF_CAP);
    }

    #[test]
    fn is_usable_as_shared_harness_store_across_threads() {
        let shared: Arc<dyn HarnessStore> = Arc::new(SqliteStore::in_memory().unwrap());
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    shared
                        .create_lifecycle(&Lifecycle::new("t").with_run_id(format!("r{i}")))
                        .unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(
            shared
                .list_lifecycles(&LifecycleFilter::default())
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn list_breaks_updated_at_ties_by_descending_run_id() {
        let store = SqliteStore::in_memory().unwrap();
        for run_id in ["r-a", "r-c", "r-b"] {
            store
                .create_lifecycle(&Lifecycle::new("t").with_run_id(run_id))
                .unwrap();
        }
        store.with_connection(|conn| {
            conn.execute(
                "UPDATE lifecycles SET updated_at = '2026-05-28T12:00:00.000000+00:00'",
                [],
            )
            .unwrap();
        });
        let listed: Vec<String> = store
            .list_lifecycles(&LifecycleFilter::default())
            .unwrap()
            .into_iter()
            .map(|lc| lc.run_id)
            .collect();
        assert_eq!(listed, vec!["r-c", "r-b", "r-a"]);
    }

    #[test]
    fn resave_bumps_task_updated_at_and_keeps_first_seen_at() {
        let store = SqliteStore::in_memory().unwrap();
        let task = Task::new(
            "Goal.",
            vec![crate::task::Grader::Command(
                crate::task::CommandGrader::new("true").unwrap(),
            )],
        )
        .with_id("t");
        store.save_task(&task, at(0)).unwrap();
        store.save_task(&task, at(30)).unwrap();
        let (first_seen, updated): (String, String) = store.with_connection(|conn| {
            conn.query_row(
                "SELECT first_seen_at, updated_at FROM tasks WHERE id = 't'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        });
        assert_eq!(first_seen, format_timestamp(&at(0)));
        assert_eq!(updated, format_timestamp(&at(30)));
    }
}
