CREATE TABLE IF NOT EXISTS eval_sets (
  project_id  TEXT NOT NULL,
  name        TEXT NOT NULL,
  version     BIGINT NOT NULL,
  hash        TEXT NOT NULL,
  created_at  TEXT NOT NULL,
  task_count  BIGINT NOT NULL,
  path        TEXT NOT NULL,
  PRIMARY KEY (project_id, name, version)
);

CREATE TABLE IF NOT EXISTS eval_variants (
  project_id     TEXT NOT NULL,
  hash           TEXT NOT NULL,
  name           TEXT NOT NULL,
  resolved_json  TEXT NOT NULL,
  created_at     TEXT NOT NULL,
  PRIMARY KEY (project_id, hash)
);

CREATE TABLE IF NOT EXISTS eval_runs (
  project_id        TEXT NOT NULL,
  run_id            TEXT NOT NULL,
  set_name          TEXT NOT NULL,
  set_version       BIGINT NOT NULL,
  set_hash          TEXT NOT NULL,
  k                 BIGINT NOT NULL,
  seed              BIGINT NOT NULL,
  primary_metrics   TEXT NOT NULL,
  budget_usd        DOUBLE PRECISION,
  pipeline          TEXT NOT NULL,
  parallel          BIGINT NOT NULL,
  status            TEXT NOT NULL,
  started_at        TEXT NOT NULL,
  ended_at          TEXT,
  analysis_md_hash  TEXT,
  options_json      TEXT NOT NULL DEFAULT '{}',
  PRIMARY KEY (project_id, run_id)
);

CREATE TABLE IF NOT EXISTS eval_run_variants (
  project_id    TEXT NOT NULL,
  run_id        TEXT NOT NULL,
  ordinal       BIGINT NOT NULL,
  variant_hash  TEXT NOT NULL,
  label         TEXT NOT NULL,
  PRIMARY KEY (project_id, run_id, ordinal)
);

CREATE TABLE IF NOT EXISTS eval_trials (
  project_id        TEXT NOT NULL,
  run_id            TEXT NOT NULL,
  trial_id          TEXT NOT NULL,
  ordinal           BIGINT NOT NULL,
  variant_hash      TEXT NOT NULL,
  task_id           TEXT NOT NULL,
  k                 BIGINT NOT NULL,
  status            TEXT NOT NULL,
  claimed_by        TEXT,
  lease_expires_at  TEXT,
  overlay_hash      TEXT,
  final_commit      TEXT,
  final_where       TEXT,
  oracle            TEXT,
  validity          TEXT,
  validity_detail   TEXT,
  cost_usd          DOUBLE PRECISION NOT NULL DEFAULT 0,
  turns             BIGINT NOT NULL DEFAULT 0,
  attempts          BIGINT NOT NULL DEFAULT 0,
  agent_secs        DOUBLE PRECISION NOT NULL DEFAULT 0,
  wall_secs         DOUBLE PRECISION NOT NULL DEFAULT 0,
  input_tokens      BIGINT NOT NULL DEFAULT 0,
  output_tokens     BIGINT NOT NULL DEFAULT 0,
  cache_read        BIGINT NOT NULL DEFAULT 0,
  cache_write       BIGINT NOT NULL DEFAULT 0,
  flywheel_status   TEXT,
  trace_json        TEXT NOT NULL DEFAULT '{}',
  started_at        TEXT,
  ended_at          TEXT,
  version           BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (project_id, run_id, trial_id)
);

CREATE INDEX IF NOT EXISTS idx_eval_trials_order
  ON eval_trials (project_id, run_id, status, ordinal);

CREATE TABLE IF NOT EXISTS eval_trial_checks (
  project_id  TEXT NOT NULL,
  run_id      TEXT NOT NULL,
  trial_id    TEXT NOT NULL,
  source      TEXT NOT NULL,
  check_id    TEXT NOT NULL,
  passed      BIGINT NOT NULL,
  note        TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (project_id, run_id, trial_id, source, check_id)
);

CREATE TABLE IF NOT EXISTS eval_trial_reviews (
  project_id         TEXT NOT NULL,
  run_id             TEXT NOT NULL,
  trial_id           TEXT NOT NULL,
  reader_model       TEXT NOT NULL,
  verdict            TEXT NOT NULL,
  confidence         TEXT NOT NULL,
  evidence_json      TEXT NOT NULL DEFAULT '[]',
  notes              TEXT NOT NULL DEFAULT '',
  operator_decision  TEXT,
  decided_at         TEXT,
  reviewed_at        TEXT NOT NULL,
  PRIMARY KEY (project_id, run_id, trial_id)
);

CREATE TABLE IF NOT EXISTS eval_trial_artifacts (
  project_id  TEXT NOT NULL,
  run_id      TEXT NOT NULL,
  trial_id    TEXT NOT NULL,
  name        TEXT NOT NULL,
  sha256      TEXT NOT NULL,
  bytes       BIGINT NOT NULL,
  PRIMARY KEY (project_id, run_id, trial_id, name)
);

CREATE TABLE IF NOT EXISTS eval_schema_version (
  version  INTEGER NOT NULL,
  id       INTEGER PRIMARY KEY CHECK (id = 1)
);
