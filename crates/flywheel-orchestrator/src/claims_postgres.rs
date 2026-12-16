use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Timelike, Utc};
use postgres::types::{FromSql, ToSql};
use postgres::{Client, GenericClient, Row, Transaction};
use serde_json::Value;

use flywheel_core::pg_tls::{SyncClient, off_runtime};
use flywheel_core::schema_ddl::without_pragmas;
use flywheel_core::store::{DEFAULT_PARTITION, HarnessStore, SchemaUpgrade};
use flywheel_core::store_postgres::{
    BOOTSTRAP_LOCK_KEY, DEFAULT_SCHEMA, IntegerOutOfRange, PostgresError, PostgresStore,
    add_missing_columns, any_table_exists, partition_tables, recorded_version, validate_schema,
    version_column_first,
};
use flywheel_core::store_sqlite::Recorded;

use crate::claims::{
    CURRENT_ORCH_SCHEMA_VERSION, ClaimLostError, ClaimStore, ClaimStoreError, EVENT_ACQUIRED,
    EVENT_EXPIRED, EVENT_RELEASED, EVENT_RENEWED, EVENT_STOLEN, GraphSnapshotItem,
    GraphSnapshotRecord, HUMAN_REVIEW_QUEUE_REASONS, HumanReviewQueueEntry,
    ORCH_PARTITIONED_TABLES, ORCH_TABLES, ORCH_VERSION_TABLE, OrchestratorEventRecord,
    OrchestratorSchemaError, OrchestratorStopEventRecord, STOP_PREPARE_SKIP, SessionPauseClear,
    SessionPauseRecord, SourceSyncRecord, TaskClaim, WorkItemObservation, WorkItemRecord,
    decode_str_set, encode_str_set, is_human_review_reason, require_pause_clear,
};
use crate::store_factory::{StoreConfigError, resolve_postgres_dsn};
use crate::store_registry::{
    BackendSpec, BuildRequest, ClaimStoreBuilder, CoreStoreBuilder, RegistryError, StoreRegistries,
};

pub const POSTGRES_BACKEND: &str = "postgres";

pub const CLAIM_ACQUIRE_LOCK_KEY: i64 = 0x666C_7977;

pub const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS task_claims (
  project_id         TEXT NOT NULL,
  task_id            TEXT NOT NULL,
  worker_id          TEXT NOT NULL,
  claimed_at         TIMESTAMPTZ NOT NULL,
  lease_expires_at   TIMESTAMPTZ NOT NULL,
  version            INTEGER NOT NULL,
  conflict_keys_json JSONB NOT NULL DEFAULT '[]'::jsonb,
  PRIMARY KEY (project_id, task_id)
);

CREATE TABLE IF NOT EXISTS orchestrator_schema_version (
  version INTEGER NOT NULL,
  id      INTEGER PRIMARY KEY CHECK (id = 1)
);

CREATE TABLE IF NOT EXISTS work_items (
  project_id                 TEXT NOT NULL,
  task_id                    TEXT NOT NULL,
  source_kind                TEXT,
  source_ref                 TEXT,
  source_url                 TEXT,
  source_version             TEXT,
  task_content_hash          TEXT,
  priority                   INTEGER NOT NULL DEFAULT 0,
  required_capabilities_json JSONB NOT NULL DEFAULT '[]'::jsonb,
  conflict_keys_json         JSONB NOT NULL DEFAULT '[]'::jsonb,
  first_seen_at              TIMESTAMPTZ NOT NULL,
  last_seen_at               TIMESTAMPTZ NOT NULL,
  disappeared_at             TIMESTAMPTZ,
  metadata_json              JSONB NOT NULL DEFAULT '{}'::jsonb,
  PRIMARY KEY (project_id, task_id)
);

CREATE TABLE IF NOT EXISTS work_item_dependencies (
  project_id           TEXT NOT NULL,
  task_id              TEXT NOT NULL,
  prerequisite_task_id TEXT NOT NULL,
  created_at           TIMESTAMPTZ NOT NULL,
  PRIMARY KEY (project_id, task_id, prerequisite_task_id)
);

CREATE INDEX IF NOT EXISTS idx_work_item_dependencies_prerequisite
  ON work_item_dependencies (project_id, prerequisite_task_id);

CREATE TABLE IF NOT EXISTS source_syncs (
  project_id     TEXT NOT NULL,
  id             BIGSERIAL PRIMARY KEY,
  source_kind    TEXT NOT NULL,
  source_name    TEXT NOT NULL,
  started_at     TIMESTAMPTZ NOT NULL,
  finished_at    TIMESTAMPTZ,
  status         TEXT NOT NULL,
  observed_count INTEGER NOT NULL DEFAULT 0,
  error          TEXT,
  metadata_json  JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX IF NOT EXISTS idx_source_syncs_project
  ON source_syncs (project_id, id);

CREATE TABLE IF NOT EXISTS orchestrator_events (
  project_id       TEXT NOT NULL,
  id               BIGSERIAL PRIMARY KEY,
  task_id          TEXT NOT NULL,
  worker_id        TEXT NOT NULL,
  event_type       TEXT NOT NULL,
  version          INTEGER NOT NULL,
  lease_expires_at TIMESTAMPTZ NOT NULL,
  occurred_at      TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_orchestrator_events_task
  ON orchestrator_events (project_id, task_id, id);

CREATE INDEX IF NOT EXISTS idx_orchestrator_events_project
  ON orchestrator_events (project_id, id);

CREATE TABLE IF NOT EXISTS graph_snapshots (
  project_id    TEXT NOT NULL,
  id            BIGSERIAL PRIMARY KEY,
  captured_at   TIMESTAMPTZ NOT NULL,
  item_count    INTEGER NOT NULL,
  last_event_id BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_graph_snapshots_project
  ON graph_snapshots (project_id, id);

CREATE TABLE IF NOT EXISTS graph_snapshot_items (
  project_id                  TEXT NOT NULL,
  snapshot_id                 BIGINT NOT NULL,
  task_id                     TEXT NOT NULL,
  source_kind                 TEXT,
  source_ref                  TEXT,
  source_url                  TEXT,
  source_version              TEXT,
  priority                    INTEGER NOT NULL DEFAULT 0,
  required_capabilities_json  JSONB NOT NULL DEFAULT '[]'::jsonb,
  conflict_keys_json          JSONB NOT NULL DEFAULT '[]'::jsonb,
  state                       TEXT NOT NULL,
  ready                       BOOLEAN NOT NULL,
  claim_holder                TEXT,
  resolved_prerequisites_json JSONB NOT NULL DEFAULT '[]'::jsonb,
  PRIMARY KEY (project_id, snapshot_id, task_id)
);

CREATE TABLE IF NOT EXISTS orchestrator_stop_events (
  project_id  TEXT NOT NULL,
  id          BIGSERIAL PRIMARY KEY,
  kind        TEXT NOT NULL,
  subject     TEXT NOT NULL,
  detail      TEXT NOT NULL,
  occurred_at TIMESTAMPTZ NOT NULL,
  run_id      TEXT NOT NULL DEFAULT '',
  attribution TEXT NOT NULL DEFAULT ''
);

CREATE INDEX IF NOT EXISTS idx_orchestrator_stop_events_subject
  ON orchestrator_stop_events (project_id, subject, id);

CREATE INDEX IF NOT EXISTS idx_orchestrator_stop_events_kind
  ON orchestrator_stop_events (project_id, kind, id);

CREATE TABLE IF NOT EXISTS orchestrator_session_pauses (
  project_id  TEXT NOT NULL,
  id          BIGSERIAL PRIMARY KEY,
  run_id      TEXT NOT NULL DEFAULT '',
  reset_at    TIMESTAMPTZ NOT NULL,
  pause_until TIMESTAMPTZ NOT NULL,
  recorded_at TIMESTAMPTZ NOT NULL,
  account     TEXT
);

CREATE INDEX IF NOT EXISTS idx_orchestrator_session_pauses_pause_until
  ON orchestrator_session_pauses (project_id, pause_until);

CREATE TABLE IF NOT EXISTS orchestrator_session_pause_clears (
  project_id TEXT NOT NULL,
  id         BIGSERIAL PRIMARY KEY,
  pause_id   BIGINT NOT NULL,
  cleared_at TIMESTAMPTZ NOT NULL,
  via        TEXT NOT NULL,
  reason     TEXT NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_orchestrator_session_pause_clears_pause
  ON orchestrator_session_pause_clears (project_id, pause_id);
";

fn db(err: postgres::Error) -> ClaimStoreError {
    ClaimStoreError::Backend(Box::new(PostgresError::new(err)))
}

fn col<'a, T: FromSql<'a>>(row: &'a Row, idx: usize) -> Result<T, ClaimStoreError> {
    row.try_get(idx).map_err(db)
}

fn col_int4(row: &Row, idx: usize) -> Result<i64, ClaimStoreError> {
    col::<i32>(row, idx).map(i64::from)
}

fn int4(value: i64, column: &'static str) -> Result<i32, ClaimStoreError> {
    i32::try_from(value).map_err(|_| {
        ClaimStoreError::Backend(Box::new(IntegerOutOfRange {
            column,
            width: "INTEGER",
            value: i128::from(value),
        }))
    })
}

fn to_micros(ts: DateTime<Utc>) -> DateTime<Utc> {
    let nanos = ts.nanosecond();
    let trimmed = nanos - nanos % 1_000;
    ts.with_nanosecond(trimmed).unwrap_or(ts)
}

fn lease_duration(lease_seconds: f64) -> Duration {
    let micros = (lease_seconds * 1_000_000.0).round();
    Duration::microseconds(micros as i64)
}

fn lease_expiry(now: DateTime<Utc>, lease_seconds: f64) -> Option<DateTime<Utc>> {
    if lease_seconds.is_nan() {
        return None;
    }
    now.checked_add_signed(lease_duration(lease_seconds))
        .map(to_micros)
}

fn checked_lease_expiry(
    now: DateTime<Utc>,
    lease_seconds: f64,
) -> Result<DateTime<Utc>, ClaimStoreError> {
    lease_expiry(now, lease_seconds).ok_or(ClaimStoreError::LeaseOutOfRange { lease_seconds, now })
}

fn clamp_pause(
    reset_at: DateTime<Utc>,
    now: DateTime<Utc>,
    ceiling_seconds: f64,
) -> Option<DateTime<Utc>> {
    if ceiling_seconds.is_nan() || ceiling_seconds <= 0.0 {
        return None;
    }
    let reset_at = to_micros(reset_at);
    let now = to_micros(now);
    let pause_until = lease_expiry(now, ceiling_seconds).map_or(reset_at, |c| reset_at.min(c));
    (pause_until > now).then_some(pause_until)
}

fn require_review_reason(reason: &str) -> Result<(), ClaimStoreError> {
    if is_human_review_reason(reason) {
        return Ok(());
    }
    let mut known: Vec<&str> = HUMAN_REVIEW_QUEUE_REASONS.to_vec();
    known.sort_unstable();
    Err(ClaimStoreError::UnknownReviewReason {
        reason: reason.to_owned(),
        known: known.into_iter().map(str::to_owned).collect(),
    })
}

fn require_unique_snapshot_items(items: &[GraphSnapshotItem]) -> Result<(), ClaimStoreError> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for item in items {
        if !seen.insert(&item.task_id) {
            return Err(ClaimStoreError::DuplicateSnapshotItem {
                task_id: item.task_id.clone(),
            });
        }
    }
    Ok(())
}

fn set_value(values: &BTreeSet<String>) -> Value {
    Value::Array(values.iter().cloned().map(Value::String).collect())
}

fn canonical_set_text(rendered: &str) -> Result<String, ClaimStoreError> {
    Ok(encode_str_set(&decode_str_set(rendered)?))
}

fn search_path_sql(schema: &str) -> String {
    format!("SET search_path TO \"{schema}\", public")
}

const CLAIM_COLUMNS: &str = "task_id, worker_id, claimed_at, lease_expires_at, version";

fn row_to_claim(row: &Row) -> Result<TaskClaim, ClaimStoreError> {
    Ok(TaskClaim {
        task_id: col(row, 0)?,
        worker_id: col(row, 1)?,
        claimed_at: col(row, 2)?,
        lease_expires_at: col(row, 3)?,
        version: col_int4(row, 4)?,
    })
}

const EVENT_COLUMNS: &str =
    "id, task_id, worker_id, event_type, version, lease_expires_at, occurred_at";

fn row_to_event(row: &Row) -> Result<OrchestratorEventRecord, ClaimStoreError> {
    Ok(OrchestratorEventRecord {
        id: col(row, 0)?,
        task_id: col(row, 1)?,
        worker_id: col(row, 2)?,
        event_type: col(row, 3)?,
        version: col_int4(row, 4)?,
        lease_expires_at: col(row, 5)?,
        occurred_at: col(row, 6)?,
    })
}

const STOP_COLUMNS: &str = "id, kind, subject, detail, occurred_at, run_id, attribution";

fn row_to_stop_event(row: &Row) -> Result<OrchestratorStopEventRecord, ClaimStoreError> {
    Ok(OrchestratorStopEventRecord {
        id: col(row, 0)?,
        kind: col(row, 1)?,
        subject: col(row, 2)?,
        detail: col(row, 3)?,
        occurred_at: col(row, 4)?,
        run_id: col(row, 5)?,
        attribution: col(row, 6)?,
    })
}

fn row_to_review_entry(row: &Row) -> Result<HumanReviewQueueEntry, ClaimStoreError> {
    Ok(HumanReviewQueueEntry {
        id: col(row, 0)?,
        reason: col(row, 1)?,
        task_id: col(row, 2)?,
        detail: col(row, 3)?,
        occurred_at: col(row, 4)?,
        run_id: col(row, 5)?,
    })
}

const PAUSE_COLUMNS: &str = "p.id, p.account, p.run_id, p.reset_at, p.pause_until, \
     p.recorded_at, c.cleared_at, c.via, c.reason";

const PAUSE_JOIN: &str = "orchestrator_session_pauses p \
     LEFT JOIN orchestrator_session_pause_clears c \
     ON c.project_id = p.project_id AND c.pause_id = p.id";

fn row_to_pause(row: &Row) -> Result<SessionPauseRecord, ClaimStoreError> {
    let cleared = match col::<Option<DateTime<Utc>>>(row, 6)? {
        Some(at) => Some(SessionPauseClear {
            at,
            via: col(row, 7)?,
            reason: col(row, 8)?,
        }),
        None => None,
    };
    Ok(SessionPauseRecord {
        id: col(row, 0)?,
        account: col(row, 1)?,
        run_id: col(row, 2)?,
        reset_at: col(row, 3)?,
        pause_until: col(row, 4)?,
        recorded_at: col(row, 5)?,
        cleared,
    })
}

const SNAPSHOT_COLUMNS: &str = "id, captured_at, item_count, last_event_id";

fn row_to_snapshot(row: &Row) -> Result<GraphSnapshotRecord, ClaimStoreError> {
    Ok(GraphSnapshotRecord {
        id: col(row, 0)?,
        captured_at: col(row, 1)?,
        item_count: col_int4(row, 2)?,
        last_event_id: col(row, 3)?,
    })
}

const SNAPSHOT_ITEM_COLUMNS: &str = "task_id, source_kind, source_ref, source_url, \
     source_version, priority, required_capabilities_json::text, conflict_keys_json::text, \
     state, ready, claim_holder, resolved_prerequisites_json::text";

fn row_to_snapshot_item(row: &Row) -> Result<GraphSnapshotItem, ClaimStoreError> {
    Ok(GraphSnapshotItem {
        task_id: col(row, 0)?,
        source_kind: col(row, 1)?,
        source_ref: col(row, 2)?,
        source_url: col(row, 3)?,
        source_version: col(row, 4)?,
        priority: col_int4(row, 5)?,
        required_capabilities: decode_str_set(&col::<String>(row, 6)?)?,
        conflict_keys: decode_str_set(&col::<String>(row, 7)?)?,
        state: col(row, 8)?,
        ready: col(row, 9)?,
        claim_holder: col(row, 10)?,
        resolved_prerequisites: decode_str_set(&col::<String>(row, 11)?)?,
    })
}

const WORK_ITEM_COLUMNS: &str = "task_id, source_kind, source_ref, source_url, source_version, \
     task_content_hash, priority, required_capabilities_json::text, conflict_keys_json::text, \
     first_seen_at, last_seen_at, disappeared_at, metadata_json::text";

fn row_to_work_item(row: &Row) -> Result<WorkItemRecord, ClaimStoreError> {
    Ok(WorkItemRecord {
        task_id: col(row, 0)?,
        source_kind: col(row, 1)?,
        source_ref: col(row, 2)?,
        source_url: col(row, 3)?,
        source_version: col(row, 4)?,
        task_content_hash: col(row, 5)?,
        priority: col_int4(row, 6)?,
        required_capabilities_json: canonical_set_text(&col::<String>(row, 7)?)?,
        conflict_keys_json: canonical_set_text(&col::<String>(row, 8)?)?,
        first_seen_at: col(row, 9)?,
        last_seen_at: col(row, 10)?,
        disappeared_at: col(row, 11)?,
        metadata_json: col(row, 12)?,
    })
}

const SOURCE_SYNC_COLUMNS: &str = "id, source_kind, source_name, started_at, finished_at, \
     status, observed_count, error, metadata_json::text";

fn row_to_source_sync(row: &Row) -> Result<SourceSyncRecord, ClaimStoreError> {
    Ok(SourceSyncRecord {
        id: col(row, 0)?,
        source_kind: col(row, 1)?,
        source_name: col(row, 2)?,
        started_at: col(row, 3)?,
        finished_at: col(row, 4)?,
        status: col(row, 5)?,
        observed_count: col_int4(row, 6)?,
        error: col(row, 7)?,
        metadata_json: col(row, 8)?,
    })
}

fn query_all<C: GenericClient, T>(
    c: &mut C,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    map: fn(&Row) -> Result<T, ClaimStoreError>,
) -> Result<Vec<T>, ClaimStoreError> {
    c.query(sql, params).map_err(db)?.iter().map(map).collect()
}

fn query_one<C: GenericClient, T>(
    c: &mut C,
    sql: &str,
    params: &[&(dyn ToSql + Sync)],
    map: fn(&Row) -> Result<T, ClaimStoreError>,
) -> Result<Option<T>, ClaimStoreError> {
    c.query_opt(sql, params)
        .map_err(db)?
        .as_ref()
        .map(map)
        .transpose()
}

fn nul_free_text(value: &str) -> Cow<'_, str> {
    if value.contains('\0') {
        Cow::Owned(value.replace('\0', "\u{fffd}"))
    } else {
        Cow::Borrowed(value)
    }
}

#[allow(clippy::too_many_arguments)]
fn append_event<C: GenericClient>(
    c: &mut C,
    p: &str,
    task_id: &str,
    worker_id: &str,
    event_type: &str,
    version: i64,
    lease_expires_at: DateTime<Utc>,
    occurred_at: DateTime<Utc>,
) -> Result<(), ClaimStoreError> {
    let version = int4(version, "orchestrator_events.version")?;
    c.execute(
        "INSERT INTO orchestrator_events (task_id, worker_id, event_type, version, \
         lease_expires_at, occurred_at, project_id) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[
            &task_id,
            &worker_id,
            &event_type,
            &version,
            &lease_expires_at,
            &occurred_at,
            &p,
        ],
    )
    .map_err(db)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_stop_event<C: GenericClient>(
    c: &mut C,
    p: &str,
    kind: &str,
    subject: &str,
    detail: &str,
    occurred_at: DateTime<Utc>,
    run_id: &str,
    attribution: &str,
) -> Result<(), ClaimStoreError> {
    c.execute(
        "INSERT INTO orchestrator_stop_events (kind, subject, detail, occurred_at, run_id, \
         attribution, project_id) VALUES ($1, $2, $3, $4, $5, $6, $7)",
        &[
            &kind,
            &subject,
            &nul_free_text(detail),
            &to_micros(occurred_at),
            &run_id,
            &attribution,
            &p,
        ],
    )
    .map_err(db)?;
    Ok(())
}

fn delete_matching<C: GenericClient>(
    c: &mut C,
    p: &str,
    claim: &TaskClaim,
) -> Result<bool, ClaimStoreError> {
    let deleted = c
        .execute(
            "DELETE FROM task_claims WHERE task_id = $1 AND version = $2::bigint \
             AND worker_id = $3 AND project_id = $4",
            &[&claim.task_id, &claim.version, &claim.worker_id, &p],
        )
        .map_err(db)?;
    Ok(deleted == 1)
}

fn schema_error(observed: Option<u32>) -> ClaimStoreError {
    OrchestratorSchemaError {
        observed,
        expected: CURRENT_ORCH_SCHEMA_VERSION,
    }
    .into()
}

fn current_version() -> Result<i32, ClaimStoreError> {
    int4(
        i64::from(CURRENT_ORCH_SCHEMA_VERSION),
        "orchestrator_schema_version.version",
    )
}

fn lock_and_pin(tx: &mut Transaction<'_>, schema: &str) -> Result<(), ClaimStoreError> {
    tx.execute("SELECT pg_advisory_xact_lock($1)", &[&BOOTSTRAP_LOCK_KEY])
        .map_err(db)?;
    tx.batch_execute(&format!(
        "CREATE SCHEMA IF NOT EXISTS \"{schema}\";\n{}",
        search_path_sql(schema)
    ))
    .map_err(db)
}

fn bootstrap(client: &mut Client, schema: &str) -> Result<(), ClaimStoreError> {
    let mut tx = client.transaction().map_err(db)?;
    lock_and_pin(&mut tx, schema)?;
    match recorded_version(&mut tx, schema, ORCH_VERSION_TABLE).map_err(db)? {
        Recorded::Missing => {
            if any_table_exists(&mut tx, schema, &ORCH_TABLES).map_err(db)? {
                return Err(schema_error(None));
            }
        }
        Recorded::Version(Some(v)) if v == CURRENT_ORCH_SCHEMA_VERSION => {}
        Recorded::Version(observed) => return Err(schema_error(observed)),
    }
    tx.batch_execute(SCHEMA_SQL).map_err(db)?;
    tx.execute(
        "INSERT INTO orchestrator_schema_version (version, id) VALUES ($1, 1) \
         ON CONFLICT (id) DO NOTHING",
        &[&current_version()?],
    )
    .map_err(db)?;
    tx.commit().map_err(db)
}

pub fn upgrade_client(
    client: &mut Client,
    schema: &str,
    partition: &str,
) -> Result<SchemaUpgrade, ClaimStoreError> {
    let mut tx = client.transaction().map_err(db)?;
    lock_and_pin(&mut tx, schema)?;
    let from = match recorded_version(&mut tx, schema, ORCH_VERSION_TABLE).map_err(db)? {
        Recorded::Missing => {
            if any_table_exists(&mut tx, schema, &ORCH_TABLES).map_err(db)? {
                return Err(schema_error(None));
            }
            None
        }
        Recorded::Version(None) => return Err(schema_error(None)),
        Recorded::Version(Some(v)) if v > CURRENT_ORCH_SCHEMA_VERSION => {
            return Err(schema_error(Some(v)));
        }
        Recorded::Version(Some(v)) => Some(v),
    };
    let ddl = without_pragmas(SCHEMA_SQL);
    for table in ORCH_TABLES {
        add_missing_columns(&mut tx, schema, &ddl, table, &["project_id"]).map_err(db)?;
    }
    let partitioned =
        partition_tables(&mut tx, schema, &ddl, &ORCH_PARTITIONED_TABLES, partition).map_err(db)?;
    version_column_first(&mut tx, schema, &ddl, ORCH_VERSION_TABLE).map_err(db)?;
    tx.batch_execute(&ddl).map_err(db)?;
    let current = current_version()?;
    tx.execute(
        "INSERT INTO orchestrator_schema_version (version, id) VALUES ($1, 1) \
         ON CONFLICT (id) DO NOTHING",
        &[&current],
    )
    .map_err(db)?;
    tx.execute(
        "UPDATE orchestrator_schema_version SET version = $1 WHERE id = 1",
        &[&current],
    )
    .map_err(db)?;
    tx.commit().map_err(db)?;
    Ok(SchemaUpgrade {
        from,
        to: CURRENT_ORCH_SCHEMA_VERSION,
        partitioned,
    })
}

pub struct PostgresClaimStore {
    client: Mutex<SyncClient>,
    dsn: String,
    schema: String,
    partition: String,
}

impl fmt::Debug for PostgresClaimStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresClaimStore")
            .field("schema", &self.schema)
            .field("partition", &self.partition)
            .finish_non_exhaustive()
    }
}

impl PostgresClaimStore {
    pub fn connect(dsn: &str, schema: &str) -> Result<Self, ClaimStoreError> {
        Self::connect_partition(dsn, schema, DEFAULT_PARTITION)
    }

    pub fn connect_partition(
        dsn: &str,
        schema: &str,
        partition: &str,
    ) -> Result<Self, ClaimStoreError> {
        let schema = validate_schema(schema)
            .map_err(|err| ClaimStoreError::Backend(Box::new(err)))?
            .to_owned();
        let (config, tls) = flywheel_core::pg_tls::configure(dsn)
            .map_err(|err| ClaimStoreError::Backend(Box::new(err)))?;
        let client = off_runtime(|| {
            let mut client = SyncClient::new(config.connect(tls).map_err(db)?);
            client
                .batch_execute(&search_path_sql(&schema))
                .map_err(db)?;
            bootstrap(&mut client, &schema)?;
            Ok::<_, ClaimStoreError>(client)
        })?;
        Ok(Self {
            client: Mutex::new(client),
            dsn: dsn.to_owned(),
            schema,
            partition: partition.to_owned(),
        })
    }

    pub fn upgrade(
        dsn: &str,
        schema: &str,
        partition: &str,
    ) -> Result<SchemaUpgrade, ClaimStoreError> {
        let schema =
            validate_schema(schema).map_err(|err| ClaimStoreError::Backend(Box::new(err)))?;
        let (config, tls) = flywheel_core::pg_tls::configure(dsn)
            .map_err(|err| ClaimStoreError::Backend(Box::new(err)))?;
        off_runtime(|| {
            let mut client = config.connect(tls).map_err(db)?;
            let upgrade = upgrade_client(&mut client, schema, partition)?;
            client.close().map_err(db)?;
            Ok(upgrade)
        })
    }

    pub fn partition(&self) -> &str {
        &self.partition
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    pub fn with_client<T: Send>(&self, f: impl FnOnce(&mut Client) -> T + Send) -> T {
        off_runtime(|| {
            let mut client = self
                .client
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = flywheel_core::pg_tls::ensure_open(
                &mut client,
                &self.dsn,
                &search_path_sql(&self.schema),
            );
            f(&mut client)
        })
    }

    pub fn close(self) -> Result<(), ClaimStoreError> {
        let client = self
            .client
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        off_runtime(move || client.into_inner().close().map_err(db))
    }

    fn conn<T: Send>(
        &self,
        body: impl FnOnce(&mut Client) -> Result<T, ClaimStoreError> + Send,
    ) -> Result<T, ClaimStoreError> {
        off_runtime(|| {
            let mut client = self.client.lock().map_err(|_| ClaimStoreError::Poisoned)?;
            flywheel_core::pg_tls::ensure_open(
                &mut client,
                &self.dsn,
                &search_path_sql(&self.schema),
            )
            .map_err(|err| ClaimStoreError::Backend(Box::new(err)))?;
            body(&mut client)
        })
    }

    fn write<T: Send>(
        &self,
        body: impl FnOnce(&mut Transaction<'_>) -> Result<T, ClaimStoreError> + Send,
    ) -> Result<T, ClaimStoreError> {
        self.conn(|client| {
            let mut tx = client.transaction().map_err(db)?;
            let value = body(&mut tx)?;
            tx.commit().map_err(db)?;
            Ok(value)
        })
    }

    fn read<T: Send>(
        &self,
        body: impl FnOnce(&mut Client) -> Result<T, ClaimStoreError> + Send,
    ) -> Result<T, ClaimStoreError> {
        self.conn(body)
    }
}

impl ClaimStore for PostgresClaimStore {
    fn acquire_claim(
        &self,
        task_id: &str,
        worker_id: &str,
        now: DateTime<Utc>,
        lease_seconds: f64,
        conflict_keys: &BTreeSet<String>,
    ) -> Result<Option<TaskClaim>, ClaimStoreError> {
        let now = to_micros(now);
        let lease_expires = checked_lease_expiry(now, lease_seconds)?;
        let keys_value = set_value(conflict_keys);
        let keys: Vec<&str> = conflict_keys.iter().map(String::as_str).collect();
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&CLAIM_ACQUIRE_LOCK_KEY],
            )
            .map_err(db)?;
            if !keys.is_empty() {
                let blocked: bool = tx
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM task_claims WHERE project_id = $4 \
                         AND task_id <> $1 AND lease_expires_at > $2 \
                         AND conflict_keys_json ?| $3::text[])",
                        &[&task_id, &now, &keys, &p],
                    )
                    .map_err(db)?
                    .try_get(0)
                    .map_err(db)?;
                if blocked {
                    return Ok(None);
                }
            }
            let row = tx
                .query_opt(
                    "WITH prev AS (\
                         SELECT worker_id AS prev_worker FROM task_claims \
                         WHERE project_id = $6 AND task_id = $1\
                     ), upserted AS (\
                         INSERT INTO task_claims (project_id, task_id, worker_id, claimed_at, \
                             lease_expires_at, version, conflict_keys_json) \
                         VALUES ($6, $1, $2, $3, $4, 1, $5::jsonb) \
                         ON CONFLICT (project_id, task_id) DO UPDATE SET \
                             worker_id = EXCLUDED.worker_id, \
                             claimed_at = EXCLUDED.claimed_at, \
                             lease_expires_at = EXCLUDED.lease_expires_at, \
                             version = task_claims.version + 1, \
                             conflict_keys_json = EXCLUDED.conflict_keys_json \
                         WHERE task_claims.lease_expires_at <= EXCLUDED.claimed_at \
                            OR task_claims.worker_id = EXCLUDED.worker_id \
                         RETURNING version\
                     ) \
                     SELECT upserted.version, prev.prev_worker \
                     FROM upserted LEFT JOIN prev ON true",
                    &[&task_id, &worker_id, &now, &lease_expires, &keys_value, &p],
                )
                .map_err(db)?;
            let Some(row) = row else {
                return Ok(None);
            };
            let version = col_int4(&row, 0)?;
            let prev_worker: Option<String> = col(&row, 1)?;
            let event_type = match prev_worker.as_deref() {
                None => EVENT_ACQUIRED,
                Some(prev) if prev == worker_id => EVENT_ACQUIRED,
                Some(_) => EVENT_STOLEN,
            };
            append_event(
                tx,
                p,
                task_id,
                worker_id,
                event_type,
                version,
                lease_expires,
                now,
            )?;
            Ok(Some(TaskClaim {
                task_id: task_id.to_owned(),
                worker_id: worker_id.to_owned(),
                claimed_at: now,
                lease_expires_at: lease_expires,
                version,
            }))
        })
    }

    fn renew_claim(
        &self,
        claim: &TaskClaim,
        now: DateTime<Utc>,
        lease_seconds: f64,
    ) -> Result<TaskClaim, ClaimStoreError> {
        let now = to_micros(now);
        let lease_expires = checked_lease_expiry(now, lease_seconds)?;
        let p = self.partition.as_str();
        self.write(|tx| {
            let row = tx
                .query_opt(
                    "UPDATE task_claims SET lease_expires_at = $1, version = version + 1 \
                     WHERE task_id = $2 AND version = $3::bigint AND worker_id = $4 \
                     AND project_id = $5 AND lease_expires_at > $6 RETURNING version",
                    &[
                        &lease_expires,
                        &claim.task_id,
                        &claim.version,
                        &claim.worker_id,
                        &p,
                        &now,
                    ],
                )
                .map_err(db)?;
            let Some(row) = row else {
                return Err(ClaimLostError {
                    task_id: claim.task_id.clone(),
                }
                .into());
            };
            let version = col_int4(&row, 0)?;
            append_event(
                tx,
                p,
                &claim.task_id,
                &claim.worker_id,
                EVENT_RENEWED,
                version,
                lease_expires,
                now,
            )?;
            Ok(TaskClaim {
                task_id: claim.task_id.clone(),
                worker_id: claim.worker_id.clone(),
                claimed_at: claim.claimed_at,
                lease_expires_at: lease_expires,
                version,
            })
        })
    }

    fn release_claim(
        &self,
        claim: &TaskClaim,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), ClaimStoreError> {
        let occurred_at = to_micros(now.unwrap_or(claim.lease_expires_at));
        let p = self.partition.as_str();
        self.write(|tx| {
            if delete_matching(tx, p, claim)? {
                append_event(
                    tx,
                    p,
                    &claim.task_id,
                    &claim.worker_id,
                    EVENT_RELEASED,
                    claim.version,
                    to_micros(claim.lease_expires_at),
                    occurred_at,
                )?;
            }
            Ok(())
        })
    }

    fn load_claim(&self, task_id: &str) -> Result<Option<TaskClaim>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_one(
                c,
                &format!(
                    "SELECT {CLAIM_COLUMNS} FROM task_claims WHERE project_id = $1 AND task_id = $2"
                ),
                &[&p, &task_id],
                row_to_claim,
            )
        })
    }

    fn list_claims(&self) -> Result<Vec<TaskClaim>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {CLAIM_COLUMNS} FROM task_claims WHERE project_id = $1 ORDER BY task_id"
                ),
                &[&p],
                row_to_claim,
            )
        })
    }

    fn sweep_expired_claims(&self, now: DateTime<Utc>) -> Result<Vec<String>, ClaimStoreError> {
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.write(|tx| {
            let rows = tx
                .query(
                    "WITH reaped AS (\
                         DELETE FROM task_claims WHERE project_id = $3 \
                         AND lease_expires_at <= $1 \
                         RETURNING task_id, worker_id, version, lease_expires_at\
                     ), journaled AS (\
                         INSERT INTO orchestrator_events (project_id, task_id, worker_id, \
                             event_type, version, lease_expires_at, occurred_at) \
                         SELECT $3, task_id, worker_id, $2::text, version, lease_expires_at, \
                             $1 \
                         FROM reaped ORDER BY task_id \
                         RETURNING task_id\
                     ) \
                     SELECT task_id FROM journaled ORDER BY task_id",
                    &[&now, &EVENT_EXPIRED, &p],
                )
                .map_err(db)?;
            rows.iter().map(|row| col(row, 0)).collect()
        })
    }

    fn list_events(&self) -> Result<Vec<OrchestratorEventRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {EVENT_COLUMNS} FROM orchestrator_events WHERE project_id = $1 \
                     ORDER BY id"
                ),
                &[&p],
                row_to_event,
            )
        })
    }

    fn list_task_events(
        &self,
        task_id: &str,
    ) -> Result<Vec<OrchestratorEventRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {EVENT_COLUMNS} FROM orchestrator_events \
                     WHERE project_id = $1 AND task_id = $2 ORDER BY id"
                ),
                &[&p, &task_id],
                row_to_event,
            )
        })
    }

    fn record_stop_event(
        &self,
        kind: &str,
        subject: &str,
        detail: &str,
        occurred_at: DateTime<Utc>,
        attribution: &str,
    ) -> Result<(), ClaimStoreError> {
        let p = self.partition.as_str();
        self.write(|tx| {
            insert_stop_event(tx, p, kind, subject, detail, occurred_at, "", attribution)
        })
    }

    fn record_prepare_skip(
        &self,
        claim: &TaskClaim,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<(), ClaimStoreError> {
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.write(|tx| {
            if delete_matching(tx, p, claim)? {
                append_event(
                    tx,
                    p,
                    &claim.task_id,
                    &claim.worker_id,
                    EVENT_RELEASED,
                    claim.version,
                    to_micros(claim.lease_expires_at),
                    now,
                )?;
            }
            insert_stop_event(
                tx,
                p,
                STOP_PREPARE_SKIP,
                &claim.task_id,
                detail,
                now,
                "",
                "",
            )
        })
    }

    fn list_stop_events(&self) -> Result<Vec<OrchestratorStopEventRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {STOP_COLUMNS} FROM orchestrator_stop_events WHERE project_id = $1 \
                     ORDER BY id"
                ),
                &[&p],
                row_to_stop_event,
            )
        })
    }

    fn list_subject_stop_events(
        &self,
        subject: &str,
    ) -> Result<Vec<OrchestratorStopEventRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {STOP_COLUMNS} FROM orchestrator_stop_events \
                     WHERE project_id = $1 AND subject = $2 ORDER BY id"
                ),
                &[&p, &subject],
                row_to_stop_event,
            )
        })
    }

    fn record_session_pause(
        &self,
        reset_at: DateTime<Utc>,
        now: DateTime<Utc>,
        ceiling_seconds: f64,
        run_id: &str,
        account: &str,
    ) -> Result<Option<DateTime<Utc>>, ClaimStoreError> {
        let Some(pause_until) = clamp_pause(reset_at, now, ceiling_seconds) else {
            return Ok(None);
        };
        let reset_at = to_micros(reset_at);
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "INSERT INTO orchestrator_session_pauses (run_id, reset_at, pause_until, \
                 recorded_at, project_id, account) VALUES ($1, $2, $3, $4, $5, $6)",
                &[&run_id, &reset_at, &pause_until, &now, &p, &account],
            )
            .map_err(db)?;
            Ok(())
        })?;
        Ok(Some(pause_until))
    }

    fn session_pause_until(
        &self,
        now: DateTime<Utc>,
        account: &str,
    ) -> Result<Option<DateTime<Utc>>, ClaimStoreError> {
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.read(|c| {
            let row = c
                .query_one(
                    "SELECT MAX(p.pause_until) FROM orchestrator_session_pauses p \
                     WHERE p.project_id = $2 AND p.pause_until > $1 \
                     AND (p.account IS NULL OR p.account = $3) \
                     AND NOT EXISTS (SELECT 1 FROM orchestrator_session_pause_clears c \
                       WHERE c.project_id = p.project_id AND c.pause_id = p.id)",
                    &[&now, &p, &account],
                )
                .map_err(db)?;
            col(&row, 0)
        })
    }

    fn list_session_pauses(&self) -> Result<Vec<SessionPauseRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {PAUSE_COLUMNS} FROM {PAUSE_JOIN} WHERE p.project_id = $1 \
                     ORDER BY p.id"
                ),
                &[&p],
                row_to_pause,
            )
        })
    }

    fn clear_session_pause(
        &self,
        pause_id: i64,
        now: DateTime<Utc>,
        via: &str,
        reason: &str,
    ) -> Result<bool, ClaimStoreError> {
        require_pause_clear(via, reason)?;
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.write(|tx| {
            let pause = query_one(
                tx,
                &format!(
                    "SELECT {PAUSE_COLUMNS} FROM {PAUSE_JOIN} WHERE p.project_id = $1 AND p.id = $2"
                ),
                &[&p, &pause_id],
                row_to_pause,
            )?;
            if !pause.is_some_and(|pause| pause.is_active(now)) {
                return Ok(false);
            }
            let appended = tx
                .execute(
                    "INSERT INTO orchestrator_session_pause_clears (project_id, pause_id, \
                     cleared_at, via, reason) VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (project_id, pause_id) DO NOTHING",
                    &[&p, &pause_id, &now, &via, &reason],
                )
                .map_err(db)?;
            Ok(appended == 1)
        })
    }

    fn record_human_review(
        &self,
        reason: &str,
        task_id: &str,
        occurred_at: DateTime<Utc>,
        run_id: &str,
        detail: &str,
    ) -> Result<(), ClaimStoreError> {
        require_review_reason(reason)?;
        let p = self.partition.as_str();
        self.write(|tx| insert_stop_event(tx, p, reason, task_id, detail, occurred_at, run_id, ""))
    }

    fn list_human_review_queue(&self) -> Result<Vec<HumanReviewQueueEntry>, ClaimStoreError> {
        let mut reasons: Vec<&str> = HUMAN_REVIEW_QUEUE_REASONS.to_vec();
        reasons.sort_unstable();
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                "SELECT id, kind, subject, detail, occurred_at, run_id \
                 FROM orchestrator_stop_events WHERE project_id = $2 AND kind = ANY($1::text[]) \
                 ORDER BY id",
                &[&reasons, &p],
                row_to_review_entry,
            )
        })
    }

    fn record_graph_snapshot(
        &self,
        items: &[GraphSnapshotItem],
        captured_at: DateTime<Utc>,
    ) -> Result<GraphSnapshotRecord, ClaimStoreError> {
        require_unique_snapshot_items(items)?;
        let captured_at = to_micros(captured_at);
        let item_count = int4(items.len() as i64, "graph_snapshots.item_count")?;
        let priorities = items
            .iter()
            .map(|item| int4(item.priority, "graph_snapshot_items.priority"))
            .collect::<Result<Vec<i32>, _>>()?;
        let task_ids: Vec<&str> = items.iter().map(|i| i.task_id.as_str()).collect();
        let source_kinds: Vec<Option<&str>> =
            items.iter().map(|i| i.source_kind.as_deref()).collect();
        let source_refs: Vec<Option<&str>> =
            items.iter().map(|i| i.source_ref.as_deref()).collect();
        let source_urls: Vec<Option<&str>> =
            items.iter().map(|i| i.source_url.as_deref()).collect();
        let source_versions: Vec<Option<&str>> =
            items.iter().map(|i| i.source_version.as_deref()).collect();
        let capabilities: Vec<String> = items
            .iter()
            .map(|i| encode_str_set(&i.required_capabilities))
            .collect();
        let conflict_keys: Vec<String> = items
            .iter()
            .map(|i| encode_str_set(&i.conflict_keys))
            .collect();
        let states: Vec<&str> = items.iter().map(|i| i.state.as_str()).collect();
        let readiness: Vec<bool> = items.iter().map(|i| i.ready).collect();
        let holders: Vec<Option<&str>> = items.iter().map(|i| i.claim_holder.as_deref()).collect();
        let resolved: Vec<String> = items
            .iter()
            .map(|i| encode_str_set(&i.resolved_prerequisites))
            .collect();
        let p = self.partition.as_str();
        self.write(|tx| {
            let last_event_id: i64 = tx
                .query_one(
                    "SELECT COALESCE(MAX(id), 0) FROM orchestrator_events WHERE project_id = $1",
                    &[&p],
                )
                .map_err(db)?
                .try_get(0)
                .map_err(db)?;
            let snapshot_id: i64 = tx
                .query_one(
                    "INSERT INTO graph_snapshots (captured_at, item_count, last_event_id, \
                     project_id) VALUES ($1, $2, $3, $4) RETURNING id",
                    &[&captured_at, &item_count, &last_event_id, &p],
                )
                .map_err(db)?
                .try_get(0)
                .map_err(db)?;
            tx.execute(
                "INSERT INTO graph_snapshot_items (project_id, snapshot_id, task_id, \
                     source_kind, source_ref, source_url, source_version, priority, \
                     required_capabilities_json, conflict_keys_json, state, ready, \
                     claim_holder, resolved_prerequisites_json) \
                 SELECT $14::text, $1::bigint, u.task_id, u.source_kind, u.source_ref, u.source_url, \
                     u.source_version, u.priority, u.required_capabilities::jsonb, \
                     u.conflict_keys::jsonb, u.state, u.ready, u.claim_holder, \
                     u.resolved_prerequisites::jsonb \
                 FROM unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], \
                     $7::int4[], $8::text[], $9::text[], $10::text[], $11::bool[], \
                     $12::text[], $13::text[]) \
                 AS u(task_id, source_kind, source_ref, source_url, source_version, \
                     priority, required_capabilities, conflict_keys, state, ready, \
                     claim_holder, resolved_prerequisites)",
                &[
                    &snapshot_id,
                    &task_ids,
                    &source_kinds,
                    &source_refs,
                    &source_urls,
                    &source_versions,
                    &priorities,
                    &capabilities,
                    &conflict_keys,
                    &states,
                    &readiness,
                    &holders,
                    &resolved,
                    &p,
                ],
            )
            .map_err(db)?;
            Ok(GraphSnapshotRecord {
                id: snapshot_id,
                captured_at,
                item_count: i64::from(item_count),
                last_event_id,
            })
        })
    }

    fn list_graph_snapshots(&self) -> Result<Vec<GraphSnapshotRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {SNAPSHOT_COLUMNS} FROM graph_snapshots WHERE project_id = $1 ORDER BY id"
                ),
                &[&p],
                row_to_snapshot,
            )
        })
    }

    fn list_graph_snapshot_items(
        &self,
        snapshot_id: i64,
    ) -> Result<Vec<GraphSnapshotItem>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {SNAPSHOT_ITEM_COLUMNS} FROM graph_snapshot_items \
                     WHERE project_id = $1 AND snapshot_id = $2 ORDER BY task_id"
                ),
                &[&p, &snapshot_id],
                row_to_snapshot_item,
            )
        })
    }

    fn latest_graph_snapshot(&self) -> Result<Option<GraphSnapshotRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_one(
                c,
                &format!(
                    "SELECT {SNAPSHOT_COLUMNS} FROM graph_snapshots WHERE project_id = $1 \
                     ORDER BY id DESC LIMIT 1"
                ),
                &[&p],
                row_to_snapshot,
            )
        })
    }

    fn upsert_work_item(
        &self,
        item: &WorkItemObservation,
        now: DateTime<Utc>,
    ) -> Result<(), ClaimStoreError> {
        let now = to_micros(now);
        let priority = int4(item.priority, "work_items.priority")?;
        let capabilities = set_value(&item.required_capabilities);
        let conflict_keys = set_value(&item.conflict_keys);
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "INSERT INTO work_items (task_id, source_kind, source_ref, source_url, \
                     source_version, task_content_hash, priority, required_capabilities_json, \
                     conflict_keys_json, first_seen_at, last_seen_at, disappeared_at, \
                     project_id) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8::jsonb, $9::jsonb, $10, $10, NULL, $11) \
                 ON CONFLICT (project_id, task_id) DO UPDATE SET \
                     source_kind = EXCLUDED.source_kind, source_ref = EXCLUDED.source_ref, \
                     source_url = EXCLUDED.source_url, source_version = EXCLUDED.source_version, \
                     task_content_hash = EXCLUDED.task_content_hash, \
                     priority = EXCLUDED.priority, \
                     required_capabilities_json = EXCLUDED.required_capabilities_json, \
                     conflict_keys_json = EXCLUDED.conflict_keys_json, \
                     last_seen_at = EXCLUDED.last_seen_at, disappeared_at = NULL",
                &[
                    &item.task_id,
                    &item.source_kind,
                    &item.source_ref,
                    &item.source_url,
                    &item.source_version,
                    &item.task_content_hash,
                    &priority,
                    &capabilities,
                    &conflict_keys,
                    &now,
                    &p,
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn replace_work_item_dependencies(
        &self,
        task_id: &str,
        prerequisite_task_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), ClaimStoreError> {
        let now = to_micros(now);
        let unique: Vec<&str> = prerequisite_task_ids
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "DELETE FROM work_item_dependencies WHERE project_id = $1 AND task_id = $2",
                &[&p, &task_id],
            )
            .map_err(db)?;
            tx.execute(
                "INSERT INTO work_item_dependencies (project_id, task_id, prerequisite_task_id, \
                     created_at) \
                 SELECT $4, $1, prereq, $3 FROM unnest($2::text[]) AS prereq",
                &[&task_id, &unique, &now, &p],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn mark_work_items_disappeared(
        &self,
        observed_task_ids: &[String],
        now: DateTime<Utc>,
    ) -> Result<(), ClaimStoreError> {
        let now = to_micros(now);
        let observed: Vec<&str> = observed_task_ids.iter().map(String::as_str).collect();
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "UPDATE work_items SET disappeared_at = $1 \
                 WHERE project_id = $3 AND disappeared_at IS NULL \
                 AND task_id <> ALL($2::text[])",
                &[&now, &observed, &p],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn load_work_item(&self, task_id: &str) -> Result<Option<WorkItemRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_one(
                c,
                &format!(
                    "SELECT {WORK_ITEM_COLUMNS} FROM work_items WHERE project_id = $1 \
                     AND task_id = $2"
                ),
                &[&p, &task_id],
                row_to_work_item,
            )
        })
    }

    fn list_work_items(&self) -> Result<Vec<WorkItemRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {WORK_ITEM_COLUMNS} FROM work_items WHERE project_id = $1 \
                     ORDER BY task_id"
                ),
                &[&p],
                row_to_work_item,
            )
        })
    }

    fn load_work_item_dependencies(&self, task_id: &str) -> Result<Vec<String>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                "SELECT prerequisite_task_id FROM work_item_dependencies \
                 WHERE project_id = $1 AND task_id = $2 ORDER BY prerequisite_task_id",
                &[&p, &task_id],
                |row| col(row, 0),
            )
        })
    }

    fn list_work_item_dependencies(&self) -> Result<Vec<(String, String)>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                "SELECT task_id, prerequisite_task_id FROM work_item_dependencies \
                 WHERE project_id = $1 ORDER BY task_id, prerequisite_task_id",
                &[&p],
                |row| Ok((col(row, 0)?, col(row, 1)?)),
            )
        })
    }

    fn record_source_sync_start(
        &self,
        source_kind: &str,
        source_name: &str,
        now: DateTime<Utc>,
    ) -> Result<i64, ClaimStoreError> {
        let now = to_micros(now);
        let p = self.partition.as_str();
        self.write(|tx| {
            let row = tx
                .query_one(
                    "INSERT INTO source_syncs (source_kind, source_name, started_at, status, \
                     observed_count, project_id) VALUES ($1, $2, $3, 'running', 0, $4) \
                     RETURNING id",
                    &[&source_kind, &source_name, &now, &p],
                )
                .map_err(db)?;
            col(&row, 0)
        })
    }

    fn record_source_sync_finish(
        &self,
        sync_id: i64,
        status: &str,
        observed_count: i64,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<(), ClaimStoreError> {
        let now = to_micros(now);
        let observed_count = int4(observed_count, "source_syncs.observed_count")?;
        let error = error.map(nul_free_text);
        let p = self.partition.as_str();
        self.write(|tx| {
            tx.execute(
                "UPDATE source_syncs SET status = $1, observed_count = $2, error = $3, \
                 finished_at = $4 WHERE id = $5 AND project_id = $6",
                &[&status, &observed_count, &error, &now, &sync_id, &p],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn load_source_sync(&self, sync_id: i64) -> Result<Option<SourceSyncRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_one(
                c,
                &format!(
                    "SELECT {SOURCE_SYNC_COLUMNS} FROM source_syncs WHERE project_id = $1 \
                     AND id = $2"
                ),
                &[&p, &sync_id],
                row_to_source_sync,
            )
        })
    }

    fn list_source_syncs(&self) -> Result<Vec<SourceSyncRecord>, ClaimStoreError> {
        let p = self.partition.as_str();
        self.read(|c| {
            query_all(
                c,
                &format!(
                    "SELECT {SOURCE_SYNC_COLUMNS} FROM source_syncs WHERE project_id = $1 \
                     ORDER BY id"
                ),
                &[&p],
                row_to_source_sync,
            )
        })
    }
}

fn requested_schema<'a>(request: &'a BuildRequest<'_>) -> &'a str {
    request.config.schema.as_deref().unwrap_or(DEFAULT_SCHEMA)
}

fn requested_dsn(request: &BuildRequest<'_>) -> Result<String, StoreConfigError> {
    if let Some(dsn) = &request.config.dsn {
        return Ok(dsn.expose().to_owned());
    }
    resolve_postgres_dsn(request.environ).ok_or_else(|| StoreConfigError::MissingDsn {
        backend: POSTGRES_BACKEND.to_owned(),
    })
}

pub fn build_postgres_claim_store(
    request: &BuildRequest<'_>,
) -> Result<Arc<dyn ClaimStore>, StoreConfigError> {
    let dsn = requested_dsn(request)?;
    let store = PostgresClaimStore::connect_partition(
        &dsn,
        requested_schema(request),
        &request.config.project_id,
    )?;
    Ok(Arc::new(store))
}

pub fn build_postgres_core_store(
    request: &BuildRequest<'_>,
) -> Result<Arc<dyn HarnessStore>, StoreConfigError> {
    let dsn = requested_dsn(request)?;
    let store = PostgresStore::connect_partition(
        &dsn,
        requested_schema(request),
        &request.config.project_id,
    )?;
    Ok(Arc::new(store))
}

fn postgres_spec<B>(build: B) -> BackendSpec<B> {
    BackendSpec::new(POSTGRES_BACKEND, "durable Postgres backend", build)
}

pub fn register_postgres_claim_backend(
    registries: &mut StoreRegistries,
) -> Result<(), RegistryError> {
    let builder: ClaimStoreBuilder = Arc::new(build_postgres_claim_store);
    registries.claims.register(postgres_spec(builder))
}

pub fn register_postgres_core_backend(
    registries: &mut StoreRegistries,
) -> Result<(), RegistryError> {
    let builder: CoreStoreBuilder = Arc::new(build_postgres_core_store);
    registries.core.register(postgres_spec(builder))
}

pub fn register_postgres_backends(registries: &mut StoreRegistries) -> Result<(), RegistryError> {
    register_postgres_core_backend(registries)?;
    register_postgres_claim_backend(registries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_factory::{
        PG_DSN_ENV, PG_DSN_FALLBACK_ENV, build_claim_store, build_store, preflight_store,
    };
    use crate::store_registry::{Environ, SqliteCoreOpener, StoreConfig};
    use chrono::TimeZone;
    use flywheel_core::store::StoreError;
    use std::path::Path;

    fn t(second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 5, 28, 12, 0, second).unwrap()
    }

    fn registries() -> StoreRegistries {
        let opener: SqliteCoreOpener = Arc::new(|_path: &Path, _partition: &str| {
            Err(StoreError::backend(std::io::Error::other(
                "core sqlite opener unused in these tests",
            )))
        });
        StoreRegistries::with_sqlite(opener)
    }

    fn postgres_config(schema: Option<&str>) -> StoreConfig {
        StoreConfig {
            backend: POSTGRES_BACKEND.to_owned(),
            db_path: "/tmp/never-created.db".into(),
            schema: schema.map(str::to_owned),
            dsn: None,
            project_id: flywheel_core::store::DEFAULT_PARTITION.to_owned(),
        }
    }

    #[test]
    fn lock_keys_are_distinct_and_pinned() {
        assert_eq!(CLAIM_ACQUIRE_LOCK_KEY, 0x666C_7977);
        assert_eq!(BOOTSTRAP_LOCK_KEY, 0x666C_7962);
        assert_ne!(CLAIM_ACQUIRE_LOCK_KEY, BOOTSTRAP_LOCK_KEY);
        const {
            assert!(
                CLAIM_ACQUIRE_LOCK_KEY >= i32::MIN as i64
                    && CLAIM_ACQUIRE_LOCK_KEY <= i32::MAX as i64
            )
        };
    }

    #[test]
    fn ddl_declares_every_table_with_temporal_and_jsonb_columns() {
        for table in [
            "task_claims",
            "orchestrator_schema_version",
            "work_items",
            "work_item_dependencies",
            "source_syncs",
            "orchestrator_events",
            "graph_snapshots",
            "graph_snapshot_items",
            "orchestrator_stop_events",
            "orchestrator_session_pauses",
        ] {
            assert!(
                SCHEMA_SQL.contains(&format!("CREATE TABLE IF NOT EXISTS {table} (")),
                "{table} missing"
            );
        }
        assert!(SCHEMA_SQL.contains("lease_expires_at   TIMESTAMPTZ NOT NULL"));
        assert!(SCHEMA_SQL.contains("conflict_keys_json JSONB NOT NULL DEFAULT '[]'::jsonb"));
        assert!(!SCHEMA_SQL.contains("DATETIME"));
        assert!(!SCHEMA_SQL.contains("AUTOINCREMENT"));
        for table in ORCH_TABLES {
            let columns = flywheel_core::schema_ddl::declared_columns(SCHEMA_SQL, table);
            assert_eq!(columns[0], "project_id", "{table}");
        }
        assert_eq!(
            flywheel_core::schema_ddl::declared_columns(SCHEMA_SQL, ORCH_VERSION_TABLE),
            vec!["version", "id"]
        );
    }

    #[test]
    fn invalid_schema_fails_before_any_connection_attempt() {
        let err = PostgresClaimStore::connect("postgresql://nobody@203.0.113.1:1/x", "bad-name")
            .unwrap_err();
        assert!(matches!(err, ClaimStoreError::Backend(_)), "{err:?}");
        assert!(err.to_string().contains("invalid schema name"));
        assert!(!err.to_string().contains("203.0.113.1"));
    }

    #[test]
    fn unreachable_server_fails_loudly_without_leaking_the_password() {
        let err = PostgresClaimStore::connect(
            "postgresql://user:hunter2@127.0.0.1:1/postgres?connect_timeout=2",
            "fw",
        )
        .unwrap_err();
        assert!(matches!(err, ClaimStoreError::Backend(_)), "{err:?}");
        assert!(!err.to_string().contains("hunter2"));
        assert!(!err.to_string().is_empty());
    }

    #[test]
    fn registration_adds_postgres_to_both_families_once() {
        let mut registries = registries();
        register_postgres_backends(&mut registries).unwrap();
        assert_eq!(registries.core.names(), vec!["postgres", "sqlite"]);
        assert_eq!(registries.claims.names(), vec!["postgres", "sqlite"]);
        let spec = registries.claims.resolve(POSTGRES_BACKEND).unwrap();
        assert_eq!(spec.summary, "durable Postgres backend");
        let again = register_postgres_claim_backend(&mut registries).unwrap_err();
        assert_eq!(
            again,
            RegistryError::Duplicate {
                family: "claim store".to_owned(),
                name: POSTGRES_BACKEND.to_owned()
            }
        );
        assert!(register_postgres_core_backend(&mut registries).is_err());
    }

    #[test]
    fn builders_fail_fast_without_a_dsn_and_name_both_variables() {
        let mut registries = registries();
        register_postgres_backends(&mut registries).unwrap();
        let config = postgres_config(Some("fw"));
        for result in [
            build_claim_store(&registries, &config, &Environ::new()).map(|_| ()),
            build_store(&registries, &config, &Environ::new()).map(|_| ()),
            preflight_store(&registries, &config, &Environ::new()),
        ] {
            let err = result.unwrap_err();
            assert!(matches!(err, StoreConfigError::MissingDsn { .. }), "{err}");
            let message = err.to_string();
            assert!(message.contains(PG_DSN_ENV) && message.contains(PG_DSN_FALLBACK_ENV));
        }
        assert!(!Path::new("/tmp/never-created.db").exists());
    }

    #[test]
    fn builders_surface_connection_failures_without_the_dsn_value() {
        let mut registries = registries();
        register_postgres_backends(&mut registries).unwrap();
        let secret = "postgresql://user:hunter2@127.0.0.1:1/postgres?connect_timeout=2";
        let environ: Environ = [(PG_DSN_FALLBACK_ENV.to_owned(), secret.to_owned())]
            .into_iter()
            .collect();
        let config = postgres_config(None);
        let claims = build_claim_store(&registries, &config, &environ)
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(claims, StoreConfigError::Claims(_)), "{claims}");
        assert!(!claims.to_string().contains("hunter2"));
        let core = build_store(&registries, &config, &environ)
            .map(|_| ())
            .unwrap_err();
        assert!(matches!(core, StoreConfigError::Core(_)), "{core}");
        assert!(!core.to_string().contains("hunter2"));
        let preflight = preflight_store(&registries, &config, &environ).unwrap_err();
        assert!(
            matches!(preflight, StoreConfigError::Unreachable { .. }),
            "{preflight}"
        );
        assert!(!preflight.to_string().contains("hunter2"));
    }

    #[test]
    fn requested_schema_defaults_to_public() {
        let environ = Environ::new();
        let with = postgres_config(Some("fw_ci"));
        let without = postgres_config(None);
        assert_eq!(
            requested_schema(&BuildRequest {
                config: &with,
                environ: &environ
            }),
            "fw_ci"
        );
        assert_eq!(
            requested_schema(&BuildRequest {
                config: &without,
                environ: &environ
            }),
            "public"
        );
    }

    #[test]
    fn integer_columns_reject_out_of_range_values() {
        let err = int4(i64::from(i32::MAX) + 1, "work_items.priority").unwrap_err();
        assert!(err.to_string().contains("work_items.priority"));
        assert_eq!(int4(-7, "x").unwrap(), -7);
    }

    #[test]
    fn helpers_match_the_shared_backend_semantics() {
        assert_eq!(lease_duration(0.5), Duration::milliseconds(500));
        assert_eq!(
            to_micros(t(0) + Duration::nanoseconds(1_234_567)),
            t(0) + Duration::microseconds(1_234)
        );
        assert_eq!(clamp_pause(t(50), t(0), 30.0), Some(t(30)));
        assert_eq!(clamp_pause(t(10), t(0), 30.0), Some(t(10)));
        assert_eq!(clamp_pause(t(0), t(5), 30.0), None);
        assert_eq!(clamp_pause(t(50), t(0), 0.0), None);
        assert_eq!(clamp_pause(t(50), t(0), f64::INFINITY), Some(t(50)));
        assert_eq!(clamp_pause(t(50), t(0), f64::NAN), None);
        assert!(lease_expiry(t(0), 1e30).is_none());
        assert_eq!(lease_expiry(t(0), 30.0), Some(t(30)));
        assert!(require_review_reason("the build was flaky").is_err());
        assert!(require_review_reason("awaiting-approval").is_ok());
        let dup = [
            GraphSnapshotItem::new("a", "pending", true),
            GraphSnapshotItem::new("a", "running", true),
        ];
        assert!(matches!(
            require_unique_snapshot_items(&dup).unwrap_err(),
            ClaimStoreError::DuplicateSnapshotItem { .. }
        ));
    }

    #[test]
    fn set_columns_round_trip_through_the_servers_jsonb_rendering() {
        let keys: BTreeSet<String> = ["linux", "caf\u{e9}"].map(str::to_owned).into();
        assert_eq!(set_value(&keys), serde_json::json!(["caf\u{e9}", "linux"]));
        assert_eq!(
            canonical_set_text("[\"caf\u{e9}\", \"linux\"]").unwrap(),
            "[\"caf\\u00e9\", \"linux\"]"
        );
        assert_eq!(canonical_set_text("[]").unwrap(), "[]");
    }
}
