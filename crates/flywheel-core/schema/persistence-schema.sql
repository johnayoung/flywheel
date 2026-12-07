PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS tasks (
  project_id    TEXT NOT NULL,
  id            TEXT NOT NULL,
  first_seen_at DATETIME NOT NULL,
  updated_at    DATETIME NOT NULL,
  PRIMARY KEY (project_id, id)
);

CREATE TABLE IF NOT EXISTS task_versions (
  project_id    TEXT NOT NULL,
  task_id       TEXT NOT NULL,
  content_hash  TEXT NOT NULL,
  goal          TEXT NOT NULL,
  graders_json  TEXT NOT NULL,
  tags_json     TEXT NOT NULL,
  context_json  TEXT NOT NULL,
  created_at    DATETIME NOT NULL,
  PRIMARY KEY (project_id, task_id, content_hash),
  FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id)
);
CREATE INDEX IF NOT EXISTS idx_task_versions_id_created
  ON task_versions(project_id, task_id, created_at);

CREATE TABLE IF NOT EXISTS lifecycles (
  project_id              TEXT NOT NULL,
  run_id                  TEXT NOT NULL,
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
  PRIMARY KEY (project_id, run_id),
  FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id)
);

CREATE TABLE IF NOT EXISTS attempts (
  project_id                   TEXT NOT NULL,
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
  stop_reason_json             TEXT,
  PRIMARY KEY (project_id, run_id, number),
  FOREIGN KEY (project_id, run_id) REFERENCES lifecycles(project_id, run_id)
);

CREATE TABLE IF NOT EXISTS events (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id      TEXT NOT NULL,
  run_id          TEXT NOT NULL,
  attempt_number  INTEGER,
  ts              DATETIME NOT NULL,
  kind            TEXT NOT NULL,
  payload_json    TEXT NOT NULL,
  sequence        INTEGER NOT NULL,
  FOREIGN KEY (project_id, run_id) REFERENCES lifecycles(project_id, run_id),
  UNIQUE (project_id, run_id, sequence)
);

CREATE TABLE IF NOT EXISTS grader_results (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id        TEXT NOT NULL,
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
  FOREIGN KEY (project_id, run_id, attempt_number) REFERENCES attempts(project_id, run_id, number)
);

CREATE INDEX IF NOT EXISTS idx_grader_results_run_attempt
  ON grader_results(project_id, run_id, attempt_number, ordinal);

CREATE TABLE IF NOT EXISTS control_commands (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id    TEXT NOT NULL,
  run_id        TEXT NOT NULL,
  kind          TEXT NOT NULL,
  payload_json  TEXT NOT NULL,
  enqueued_at   DATETIME NOT NULL,
  claimed_at    DATETIME,
  FOREIGN KEY (project_id, run_id) REFERENCES lifecycles(project_id, run_id)
);
CREATE INDEX IF NOT EXISTS idx_control_commands_pending
  ON control_commands(project_id, run_id, id) WHERE claimed_at IS NULL;

CREATE TABLE IF NOT EXISTS transcripts (
  id          INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id  TEXT NOT NULL,
  run_id      TEXT NOT NULL,
  uri         TEXT NOT NULL,
  sha256      TEXT NOT NULL,
  bytes       INTEGER NOT NULL,
  created_at  DATETIME NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_transcripts_created
  ON transcripts(project_id, created_at, id);
CREATE INDEX IF NOT EXISTS idx_transcripts_run
  ON transcripts(project_id, run_id);

CREATE TABLE IF NOT EXISTS audit_log (
  id            INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id    TEXT NOT NULL,
  kind          TEXT NOT NULL,
  at            DATETIME NOT NULL,
  run_id        TEXT,
  payload_json  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_audit_log_at
  ON audit_log(project_id, at, id);

CREATE TABLE IF NOT EXISTS schema_version (
  version INTEGER NOT NULL,
  id      INTEGER PRIMARY KEY CHECK (id = 1)
);
INSERT OR IGNORE INTO schema_version (version, id) VALUES (15, 1);
