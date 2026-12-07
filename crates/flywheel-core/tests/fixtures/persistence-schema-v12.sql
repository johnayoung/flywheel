PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS tasks (
  id            TEXT PRIMARY KEY,
  first_seen_at DATETIME NOT NULL,
  updated_at    DATETIME NOT NULL
);

CREATE TABLE IF NOT EXISTS task_versions (
  task_id       TEXT NOT NULL,
  content_hash  TEXT NOT NULL,
  goal          TEXT NOT NULL,
  graders_json  TEXT NOT NULL,
  tags_json     TEXT NOT NULL,
  context_json  TEXT NOT NULL,
  created_at    DATETIME NOT NULL,
  PRIMARY KEY (task_id, content_hash),
  FOREIGN KEY (task_id) REFERENCES tasks(id)
);
CREATE INDEX IF NOT EXISTS idx_task_versions_id_created
  ON task_versions(task_id, created_at);

CREATE TABLE IF NOT EXISTS lifecycles (
  run_id                  TEXT PRIMARY KEY,
  task_id                 TEXT NOT NULL,
  status                  TEXT NOT NULL,
  version                 INTEGER NOT NULL,
  retries                 INTEGER NOT NULL,
  error                   TEXT,
  agent_output            TEXT,
  session_id              TEXT,
  artifacts_dir           TEXT,
  worker_id               TEXT,
  timestamps_json         TEXT NOT NULL,
  updated_at              DATETIME NOT NULL,
  blocked_requires_json   TEXT,
  task_content_hash       TEXT,
  awaiting_manual_ordinal INTEGER,
  source                  TEXT,
  FOREIGN KEY (task_id) REFERENCES tasks(id)
);

CREATE TABLE IF NOT EXISTS attempts (
  run_id                       TEXT NOT NULL,
  number                       INTEGER NOT NULL,
  attempt_run_id               TEXT,
  started_at                   DATETIME NOT NULL,
  ended_at                     DATETIME,
  outcome                      TEXT,
  agent_output                 TEXT,
  error                        TEXT,
  agent_context_json           TEXT,
  input_tokens                 INTEGER NOT NULL DEFAULT 0,
  output_tokens                INTEGER NOT NULL DEFAULT 0,
  cache_creation_input_tokens  INTEGER NOT NULL DEFAULT 0,
  cache_read_input_tokens      INTEGER NOT NULL DEFAULT 0,
  iterations_completed         INTEGER NOT NULL DEFAULT 0,
  turns                        INTEGER NOT NULL DEFAULT 0,
  total_cost_usd               REAL NOT NULL DEFAULT 0,
  last_activity_at             DATETIME,
  PRIMARY KEY (run_id, number),
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id)
);

CREATE TABLE IF NOT EXISTS events (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id          TEXT NOT NULL,
  attempt_number  INTEGER,
  ts              DATETIME NOT NULL,
  kind            TEXT NOT NULL,
  payload_json    TEXT NOT NULL,
  sequence        INTEGER NOT NULL,
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id),
  UNIQUE (run_id, sequence)
);

CREATE TABLE IF NOT EXISTS grader_results (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id            TEXT NOT NULL,
  attempt_number    INTEGER NOT NULL,
  ordinal           INTEGER NOT NULL,
  grader_type       TEXT NOT NULL,
  grader_name       TEXT,
  grader_spec_json  TEXT NOT NULL,
  passed            INTEGER NOT NULL,
  duration_ms       INTEGER NOT NULL,
  payload_json      TEXT NOT NULL,
  ts                DATETIME NOT NULL,
  FOREIGN KEY (run_id, attempt_number) REFERENCES attempts(run_id, number)
);

CREATE INDEX IF NOT EXISTS idx_grader_results_run_attempt ON grader_results(run_id, attempt_number, ordinal);

CREATE TABLE IF NOT EXISTS control_commands (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  run_id        TEXT NOT NULL,
  kind          TEXT NOT NULL,
  payload_json  TEXT NOT NULL,
  enqueued_at   DATETIME NOT NULL,
  claimed_at    DATETIME,
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id)
);
CREATE INDEX IF NOT EXISTS idx_control_commands_pending
  ON control_commands(run_id, id) WHERE claimed_at IS NULL;

CREATE TABLE IF NOT EXISTS schema_version (
  id      INTEGER PRIMARY KEY CHECK (id = 1),
  version INTEGER NOT NULL
);
INSERT OR IGNORE INTO schema_version (id, version) VALUES (1, 12);
