CREATE TABLE IF NOT EXISTS tasks (
  id            TEXT PRIMARY KEY,
  first_seen_at TIMESTAMPTZ NOT NULL,
  updated_at    TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS task_versions (
  task_id       TEXT NOT NULL,
  content_hash  TEXT NOT NULL,
  goal          TEXT NOT NULL,
  graders_json  JSONB NOT NULL,
  tags_json     JSONB NOT NULL,
  context_json  JSONB NOT NULL,
  created_at    TIMESTAMPTZ NOT NULL,
  insertion_seq BIGINT GENERATED ALWAYS AS IDENTITY,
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
  timestamps_json         JSONB NOT NULL,
  updated_at              TIMESTAMPTZ NOT NULL,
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
  started_at                   TIMESTAMPTZ NOT NULL,
  ended_at                     TIMESTAMPTZ,
  outcome                      TEXT,
  agent_output                 TEXT,
  error                        TEXT,
  agent_context_json           JSONB,
  input_tokens                 BIGINT NOT NULL DEFAULT 0,
  output_tokens                BIGINT NOT NULL DEFAULT 0,
  cache_creation_input_tokens  BIGINT NOT NULL DEFAULT 0,
  cache_read_input_tokens      BIGINT NOT NULL DEFAULT 0,
  iterations_completed         INTEGER NOT NULL DEFAULT 0,
  turns                        INTEGER NOT NULL DEFAULT 0,
  total_cost_usd               DOUBLE PRECISION NOT NULL DEFAULT 0,
  last_activity_at             TIMESTAMPTZ,
  PRIMARY KEY (run_id, number),
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id)
);

CREATE TABLE IF NOT EXISTS events (
  id              BIGSERIAL PRIMARY KEY,
  run_id          TEXT NOT NULL,
  attempt_number  INTEGER,
  ts              TIMESTAMPTZ NOT NULL,
  kind            TEXT NOT NULL,
  payload_json    JSONB NOT NULL,
  sequence        BIGINT NOT NULL,
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id),
  UNIQUE (run_id, sequence)
);

CREATE TABLE IF NOT EXISTS grader_results (
  id                BIGSERIAL PRIMARY KEY,
  run_id            TEXT NOT NULL,
  attempt_number    INTEGER NOT NULL,
  ordinal           INTEGER NOT NULL,
  grader_type       TEXT NOT NULL,
  grader_name       TEXT,
  grader_spec_json  JSONB NOT NULL,
  passed            BOOLEAN NOT NULL,
  duration_ms       INTEGER NOT NULL,
  payload_json      JSONB NOT NULL,
  ts                TIMESTAMPTZ NOT NULL,
  FOREIGN KEY (run_id, attempt_number) REFERENCES attempts(run_id, number)
);

CREATE INDEX IF NOT EXISTS idx_grader_results_run_attempt
  ON grader_results(run_id, attempt_number, ordinal);

CREATE TABLE IF NOT EXISTS control_commands (
  id            BIGSERIAL PRIMARY KEY,
  run_id        TEXT        NOT NULL,
  kind          TEXT        NOT NULL,
  payload_json  JSONB       NOT NULL,
  enqueued_at   TIMESTAMPTZ NOT NULL,
  claimed_at    TIMESTAMPTZ,
  FOREIGN KEY (run_id) REFERENCES lifecycles(run_id)
);
CREATE INDEX IF NOT EXISTS idx_control_commands_pending
  ON control_commands(run_id, id) WHERE claimed_at IS NULL;

CREATE TABLE IF NOT EXISTS schema_version (
  id      INTEGER PRIMARY KEY CHECK (id = 1),
  version INTEGER NOT NULL
);
INSERT INTO schema_version (id, version) VALUES (1, 12)
  ON CONFLICT (id) DO NOTHING;

CREATE OR REPLACE FUNCTION grader_results_reject_mutation()
RETURNS TRIGGER AS $$
BEGIN
  RAISE EXCEPTION 'grader_results is append-only; % is not permitted', TG_OP
    USING ERRCODE = 'check_violation';
END;
$$ LANGUAGE plpgsql;

DO $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM pg_trigger
    WHERE tgname = 'grader_results_no_update'
      AND tgrelid = 'grader_results'::regclass
  ) THEN
    CREATE TRIGGER grader_results_no_update
      BEFORE UPDATE ON grader_results
      FOR EACH ROW EXECUTE FUNCTION grader_results_reject_mutation();
  END IF;

  IF NOT EXISTS (
    SELECT 1 FROM pg_trigger
    WHERE tgname = 'grader_results_no_delete'
      AND tgrelid = 'grader_results'::regclass
  ) THEN
    CREATE TRIGGER grader_results_no_delete
      BEFORE DELETE ON grader_results
      FOR EACH ROW EXECUTE FUNCTION grader_results_reject_mutation();
  END IF;
END
$$;
