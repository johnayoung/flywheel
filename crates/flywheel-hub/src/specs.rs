use crate::sqlite_store::LazyDb;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub const SPECS_FILE: &str = "specs.db";
const SCHEMA: i64 = 13;
pub const MAX_BATCH: usize = 5;
pub const MAX_QUESTIONS: usize = 10;
pub const MAX_CRITERIA: usize = 5;
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
pub const MAX_FIELD_CHARS: usize = 4000;
pub const MAX_REQUEST_CHARS: usize = 8000;
pub const MAX_DRAFT_BYTES: usize = 16 * 1024;
pub const MAX_NAME_CHARS: usize = 64;

pub const ASK_RECORDED: &str =
    "Recorded. End your turn now; the operator's answers arrive as your next prompt.";

const V1_DDL: &str = "CREATE TABLE IF NOT EXISTS specs (
                 id          TEXT PRIMARY KEY,
                 name        TEXT NOT NULL UNIQUE,
                 request     TEXT NOT NULL,
                 folder      TEXT NOT NULL,
                 session_id  TEXT,
                 state       TEXT NOT NULL,
                 size        TEXT,
                 created_at  INTEGER NOT NULL,
                 approved_at INTEGER,
                 export_path TEXT,
                 export_sha  TEXT
             );
             CREATE INDEX IF NOT EXISTS specs_session ON specs (session_id, created_at);
             CREATE TABLE IF NOT EXISTS spec_questions (
                 spec_id      TEXT NOT NULL,
                 qid          TEXT NOT NULL,
                 batch        INTEGER NOT NULL,
                 ord          INTEGER NOT NULL,
                 theme        TEXT NOT NULL,
                 text         TEXT NOT NULL,
                 why          TEXT NOT NULL,
                 stakes       TEXT NOT NULL,
                 options_json TEXT NOT NULL,
                 recommended  INTEGER NOT NULL,
                 reply        TEXT,
                 answer_json  TEXT,
                 answered_at  INTEGER,
                 PRIMARY KEY (spec_id, qid)
             );
             CREATE TABLE IF NOT EXISTS spec_messages (
                 spec_id TEXT NOT NULL,
                 qid     TEXT NOT NULL,
                 seq     INTEGER NOT NULL,
                 who     TEXT NOT NULL,
                 text    TEXT NOT NULL,
                 at      INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, qid, seq)
             );
             CREATE TABLE IF NOT EXISTS spec_drafts (
                 spec_id   TEXT NOT NULL,
                 version   INTEGER NOT NULL,
                 body_json TEXT NOT NULL,
                 at        INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, version)
             );
             CREATE TABLE IF NOT EXISTS spec_batches (
                 spec_id      TEXT NOT NULL,
                 batch        INTEGER NOT NULL,
                 opened_at    INTEGER NOT NULL,
                 submitted_at INTEGER,
                 PRIMARY KEY (spec_id, batch)
             );";

const SPEC_ROWS: [&str; 4] = [
    "spec_questions",
    "spec_messages",
    "spec_drafts",
    "spec_batches",
];

fn migrate(conn: &rusqlite::Connection, from: i64) -> rusqlite::Result<()> {
    if from < 1 {
        conn.execute_batch(V1_DDL)?;
    }
    if from < 2 {
        conn.execute_batch(
            "ALTER TABLE specs ADD COLUMN landed_at INTEGER;
             ALTER TABLE specs ADD COLUMN actual_sessions INTEGER;
             ALTER TABLE specs ADD COLUMN actual_minutes INTEGER;
             ALTER TABLE specs ADD COLUMN actual_cost_usd REAL;",
        )?;
    }
    if from < 4 {
        conn.execute_batch(
            "DROP TABLE IF EXISTS spec_builders;
             DROP TABLE IF EXISTS spec_writers;
             DROP TABLE IF EXISTS spec_checks;
             DROP TABLE IF EXISTS spec_details;
             DROP TABLE IF EXISTS spec_bases;",
        )?;
    }
    if from < 5 {
        for column in ["posted_by", "posted_by_session", "posted_by_name"] {
            let have: i64 = conn.query_row(
                "SELECT count(*) FROM pragma_table_info('specs') WHERE name = ?1",
                params![column],
                |r| r.get(0),
            )?;
            if have == 0 {
                conn.execute_batch(&format!("ALTER TABLE specs ADD COLUMN {column} TEXT;"))?;
            }
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spec_posters (
                 session_id        TEXT PRIMARY KEY,
                 posted_by         TEXT NOT NULL,
                 posted_by_session TEXT,
                 posted_by_name    TEXT
             );",
        )?;
    }
    if from < 6 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spec_tasks (
                 spec_id      TEXT NOT NULL,
                 task_id      TEXT NOT NULL,
                 ord          INTEGER NOT NULL,
                 milestone    TEXT NOT NULL,
                 part         TEXT,
                 goal         TEXT NOT NULL,
                 checks_json  TEXT NOT NULL,
                 prereqs_json TEXT NOT NULL,
                 path         TEXT NOT NULL,
                 state        TEXT NOT NULL,
                 session_id   TEXT,
                 reason       TEXT,
                 updated_at   INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, task_id)
             );
             CREATE INDEX IF NOT EXISTS spec_tasks_session ON spec_tasks (session_id);",
        )?;
    }
    if from < 7 {
        for column in [
            "branch",
            "base",
            "head",
            "reviewer_id",
            "review_id",
            "report",
            "start_id",
        ] {
            let have: i64 = conn.query_row(
                "SELECT count(*) FROM pragma_table_info('spec_tasks') WHERE name = ?1",
                params![column],
                |r| r.get(0),
            )?;
            if have == 0 {
                conn.execute_batch(&format!("ALTER TABLE spec_tasks ADD COLUMN {column} TEXT;"))?;
            }
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spec_sessions (
                 spec_id    TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 task_id    TEXT NOT NULL,
                 role       TEXT NOT NULL,
                 at         INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, session_id)
             );
             CREATE INDEX IF NOT EXISTS spec_sessions_session ON spec_sessions (session_id);",
        )?;
    }
    if from < 8 {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS spec_reviews (
                 spec_id       TEXT NOT NULL,
                 version       INTEGER NOT NULL,
                 state         TEXT NOT NULL,
                 start_id      TEXT,
                 session_id    TEXT,
                 reason        TEXT,
                 verdict       TEXT,
                 findings_json TEXT,
                 summary       TEXT,
                 created_at    INTEGER NOT NULL,
                 updated_at    INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, version)
             );
             CREATE INDEX IF NOT EXISTS spec_reviews_session ON spec_reviews (session_id);
             CREATE INDEX IF NOT EXISTS spec_reviews_start ON spec_reviews (start_id);",
        )?;
    }
    if from < 12 {
        let have: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('specs') WHERE name = 'build_session_id'",
            [],
            |r| r.get(0),
        )?;
        if have == 0 {
            conn.execute_batch("ALTER TABLE specs ADD COLUMN build_session_id TEXT;")?;
        }
        let have: i64 = conn.query_row(
            "SELECT count(*) FROM pragma_table_info('specs') WHERE name = 'legacy'",
            [],
            |r| r.get(0),
        )?;
        if have == 0 {
            conn.execute_batch(
                "ALTER TABLE specs ADD COLUMN legacy INTEGER NOT NULL DEFAULT 0;
                 UPDATE specs SET legacy = 1 WHERE state = 'approved';",
            )?;
        }
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS spec_task_state_moves;
             DROP TABLE IF EXISTS spec_reviews;
             DROP TABLE IF EXISTS spec_tasks;
             DROP TABLE IF EXISTS spec_sessions;
             DROP TABLE IF EXISTS spec_leftovers;",
        )?;
    }
    if from < 13 {
        for table in SPEC_ROWS {
            conn.execute_batch(&format!(
                "DELETE FROM {table} WHERE spec_id IN \
                 (SELECT id FROM specs WHERE state = 'withdrawn');"
            ))?;
        }
        conn.execute_batch("DELETE FROM specs WHERE state = 'withdrawn';")?;
        conn.execute_batch(&moves_ddl())?;
    }
    Ok(())
}

fn move_trigger(name: &str, table: &str, moves: &[(&str, &str)]) -> String {
    let legal: Vec<String> = moves.iter().map(|(f, t)| format!("'{f}>{t}'")).collect();
    format!(
        "DROP TRIGGER IF EXISTS {name};
         CREATE TRIGGER {name} BEFORE UPDATE OF state ON {table}
         WHEN (OLD.state || '>' || NEW.state) NOT IN ({})
         BEGIN SELECT RAISE(ABORT, '{table}: the state move is outside the lifecycle'); END;",
        legal.join(", ")
    )
}

pub(crate) fn moves_ddl() -> String {
    let spec_moves: Vec<(&str, &str)> = SpecState::ALL
        .iter()
        .flat_map(|f| SpecState::ALL.iter().map(move |t| (*f, *t)))
        .filter(|(f, t)| f.can_move(*t))
        .map(|(f, t)| (f.as_str(), t.as_str()))
        .collect();
    move_trigger("spec_state_moves", "specs", &spec_moves)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Poster {
    You,
    Session { id: String, name: String },
}

impl Poster {
    fn columns(&self) -> (&'static str, Option<&str>, Option<&str>) {
        match self {
            Self::You => ("you", None, None),
            Self::Session { id, name } => ("session", Some(id), Some(name)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecState {
    Asking,
    Writing,
    Ready,
    Approved,
}

impl SpecState {
    pub const ALL: [Self; 4] = [Self::Asking, Self::Writing, Self::Ready, Self::Approved];

    pub fn is_locked(self) -> bool {
        matches!(self, Self::Approved)
    }

    pub fn can_move(self, to: Self) -> bool {
        self != Self::Approved || to == Self::Writing
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asking => "asking",
            Self::Writing => "writing",
            Self::Ready => "ready",
            Self::Approved => "approved",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "asking" => Self::Asking,
            "writing" => Self::Writing,
            "ready" => Self::Ready,
            _ => Self::Approved,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Spec {
    pub id: String,
    pub name: String,
    pub request: String,
    pub folder: PathBuf,
    pub session_id: Option<String>,
    pub state: SpecState,
    pub created_at: i64,
    pub approved_at: Option<i64>,
    pub export_path: Option<String>,
    pub export_sha: Option<String>,
    pub posted_by: Option<String>,
    pub posted_by_session: Option<String>,
    pub posted_by_name: Option<String>,
    pub build_session_id: Option<String>,
    #[serde(default)]
    pub legacy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub detail: String,
    #[serde(default)]
    pub effect: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub who: String,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Question {
    pub qid: String,
    pub batch: i64,
    pub ord: i64,
    pub theme: String,
    pub text: String,
    pub why: String,
    pub stakes: String,
    pub options: Vec<QuestionOption>,
    pub recommended: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    pub answer: Option<Answer>,
    pub answered_at: Option<i64>,
    pub messages: Vec<Message>,
}

impl Question {
    pub fn answer_words(&self) -> Option<(String, &'static str)> {
        let answer = self.answer.as_ref()?;
        if let Some(own) = &answer.own {
            return Some((own.clone(), "your own words"));
        }
        let label = answer
            .choice
            .and_then(|c| self.options.get(c))
            .map(|o| o.label.clone())?;
        let by = if answer.source == "recommended" {
            "recommended"
        } else {
            "you"
        };
        Some((label, by))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Batch {
    pub batch: i64,
    pub opened_at: i64,
    pub submitted_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredDraft {
    pub version: i64,
    pub at: i64,
    pub body: Draft,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpecRecord {
    pub spec: Spec,
    pub batches: Vec<Batch>,
    pub questions: Vec<Question>,
    pub draft: Option<StoredDraft>,
}

impl SpecRecord {
    pub fn open_batch(&self) -> Option<&Batch> {
        self.batches.iter().find(|b| b.submitted_at.is_none())
    }

    pub fn open_unanswered(&self) -> usize {
        self.open_batch().map_or(0, |open| {
            self.questions
                .iter()
                .filter(|q| q.batch == open.batch && q.answer.is_none())
                .count()
        })
    }

    pub fn updated(&self) -> i64 {
        let mut at = self.spec.created_at.max(self.spec.approved_at.unwrap_or(0));
        for b in &self.batches {
            at = at.max(b.opened_at).max(b.submitted_at.unwrap_or(0));
        }
        for q in &self.questions {
            at = at.max(q.answered_at.unwrap_or(0));
            for m in &q.messages {
                at = at.max(m.at);
            }
        }
        if let Some(d) = &self.draft {
            at = at.max(d.at);
        }
        at
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskQuestion {
    pub id: String,
    pub theme: String,
    pub text: String,
    pub why: String,
    pub stakes: String,
    pub options: Vec<QuestionOption>,
    pub recommended: usize,
    pub reply: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub name: Option<String>,
    pub request: Option<String>,
    pub questions: Vec<AskQuestion>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Asked {
    pub spec: Spec,
    pub batch: i64,
    pub updated: bool,
    pub created: bool,
}

fn too_long(field: &str, text: &str, max: usize) -> Result<(), String> {
    if text.chars().count() > max {
        return Err(format!("{field} is longer than {max} characters"));
    }
    Ok(())
}

fn required_text(value: &Value, key: &str, field: &str) -> Result<String, String> {
    let text = value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if text.is_empty() {
        return Err(format!("{field} is missing or empty"));
    }
    too_long(field, text, MAX_FIELD_CHARS)?;
    Ok(text.to_owned())
}

fn optional_text(value: &Value, key: &str, field: &str) -> Result<Option<String>, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => {
            too_long(field, s.trim(), MAX_FIELD_CHARS)?;
            Ok(Some(s.trim().to_owned()))
        }
        Some(_) => Err(format!("{field} must be a string")),
    }
}

pub fn valid_slug(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

fn valid_qid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
}

pub fn parse_ask(args: &Value) -> Result<Ask, String> {
    let name = optional_text(args, "name", "name")?;
    if let Some(name) = &name
        && !valid_slug(name)
    {
        return Err(format!(
            "name {name:?} must be a kebab slug (lowercase letters, digits, single dashes; at \
             most {MAX_NAME_CHARS})"
        ));
    }
    let request = match args.get("request") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(Value::String(s)) => {
            too_long("request", s.trim(), MAX_REQUEST_CHARS)?;
            Some(s.trim().to_owned())
        }
        Some(_) => return Err("request must be a string".into()),
    };
    let list = args
        .get("questions")
        .and_then(Value::as_array)
        .ok_or("questions is missing: give 1-5 questions")?;
    if list.is_empty() || list.len() > MAX_BATCH {
        return Err(format!("questions has {}: give 1-{MAX_BATCH}", list.len()));
    }
    let mut questions = Vec::with_capacity(list.len());
    for (i, q) in list.iter().enumerate() {
        let at = |field: &str| format!("questions[{i}].{field}");
        let id = q
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        if !valid_qid(&id) {
            return Err(format!(
                "{} must be a short id (letters, digits, - _ .; at most 32)",
                at("id")
            ));
        }
        if questions.iter().any(|o: &AskQuestion| o.id == id) {
            return Err(format!("{}: {id} is given twice", at("id")));
        }
        let stakes = required_text(q, "stakes", &at("stakes"))?.to_ascii_lowercase();
        if stakes != "high" && stakes != "low" {
            return Err(format!("{} must be high or low", at("stakes")));
        }
        let raw_options = q
            .get("options")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} is missing", at("options")))?;
        if raw_options.len() < MIN_OPTIONS || raw_options.len() > MAX_OPTIONS {
            return Err(format!(
                "{} has {}: give {MIN_OPTIONS}-{MAX_OPTIONS}",
                at("options"),
                raw_options.len()
            ));
        }
        let mut options = Vec::with_capacity(raw_options.len());
        for (j, o) in raw_options.iter().enumerate() {
            let field = |f: &str| format!("questions[{i}].options[{j}].{f}");
            options.push(QuestionOption {
                label: required_text(o, "label", &field("label"))?,
                detail: required_text(o, "detail", &field("detail"))?,
                effect: optional_text(o, "effect", &field("effect"))?,
            });
        }
        let recommended = q
            .get("recommended")
            .and_then(Value::as_u64)
            .and_then(|r| usize::try_from(r).ok())
            .ok_or_else(|| format!("{} is missing: an option index", at("recommended")))?;
        if recommended >= options.len() {
            return Err(format!(
                "{} is {recommended}: an index into its {} options",
                at("recommended"),
                options.len()
            ));
        }
        questions.push(AskQuestion {
            theme: required_text(q, "theme", &at("theme"))?,
            text: required_text(q, "text", &at("text"))?,
            why: required_text(q, "why", &at("why"))?,
            stakes,
            options,
            recommended,
            reply: optional_text(q, "reply", &at("reply"))?,
            id,
        });
    }
    Ok(Ask {
        name,
        request,
        questions,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub scope_in: Vec<String>,
    #[serde(default)]
    pub scope_out: Vec<String>,
    #[serde(default)]
    pub criteria: Vec<Criterion>,
}

const DRAFT_FIELDS: [&str; 5] = ["name", "outcome", "scope_in", "scope_out", "criteria"];
const CRITERION_FIELDS: [&str; 2] = ["id", "text"];

fn only_fields(value: &Value, allowed: &[&str], who: &str) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err(format!("{who} must be an object"));
    };
    let extra: Vec<&str> = object
        .keys()
        .map(String::as_str)
        .filter(|k| !allowed.contains(k))
        .collect();
    if extra.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{who} has {}, which a spec does not take: a spec says what the operator wants ({}), \
         never how it is built or checked",
        extra.join(", "),
        allowed.join(", ")
    ))
}

fn clean_list(items: &mut Vec<String>) {
    *items = items
        .iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
}

pub fn parse_draft(raw: &Value) -> Result<Draft, String> {
    if raw.is_null() {
        return Err("draft is missing".into());
    }
    if serde_json::to_vec(raw).map_or(0, |v| v.len()) > MAX_DRAFT_BYTES {
        return Err(format!("draft is larger than {MAX_DRAFT_BYTES} bytes"));
    }
    only_fields(raw, &DRAFT_FIELDS, "draft")?;
    if let Some(list) = raw.get("criteria").and_then(Value::as_array) {
        for (i, c) in list.iter().enumerate() {
            only_fields(c, &CRITERION_FIELDS, &format!("criterion {}", i + 1))?;
        }
    }
    let mut draft: Draft =
        serde_json::from_value(raw.clone()).map_err(|e| format!("draft: {e}"))?;
    draft.name = draft.name.trim().to_owned();
    draft.outcome = draft.outcome.trim().to_owned();
    if draft.name.is_empty() {
        return Err("draft.name is empty".into());
    }
    if draft.outcome.is_empty() {
        return Err("draft.outcome is empty".into());
    }
    clean_list(&mut draft.scope_in);
    clean_list(&mut draft.scope_out);
    if draft.criteria.is_empty() {
        return Err("draft.criteria is empty: give 1 to 5 criteria".into());
    }
    if draft.criteria.len() > MAX_CRITERIA {
        return Err(format!(
            "draft has {} criteria; a spec has at most {MAX_CRITERIA}: keep the ones the \
             operator would check, and merge or drop the rest",
            draft.criteria.len()
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, c) in draft.criteria.iter_mut().enumerate() {
        c.id = c.id.trim().to_owned();
        c.text = c.text.trim().to_owned();
        let who = if c.id.is_empty() {
            format!("criterion {}", i + 1)
        } else {
            format!("criterion {}", c.id)
        };
        if c.id.is_empty() {
            return Err(format!("{who} has no id"));
        }
        if !seen.insert(c.id.clone()) {
            return Err(format!("{who} is given twice"));
        }
        if c.text.is_empty() {
            return Err(format!("{who} has no text"));
        }
        too_long(&who, &c.text, MAX_FIELD_CHARS)?;
    }
    Ok(draft)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    NotFound(String),
    Invalid(String),
    Store(String),
}

impl std::fmt::Display for SpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::Invalid(m) | Self::Store(m) => f.write_str(m),
        }
    }
}

type Res<T> = Result<T, SpecError>;

#[derive(Debug)]
struct Refuse(SpecError);

impl std::fmt::Display for Refuse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for Refuse {}

fn refuse(e: SpecError) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(Refuse(e)))
}

fn invalid(m: impl Into<String>) -> rusqlite::Error {
    refuse(SpecError::Invalid(m.into()))
}

fn not_found(m: impl Into<String>) -> rusqlite::Error {
    refuse(SpecError::NotFound(m.into()))
}

pub fn new_spec_id() -> String {
    format!("spec-{}", &crate::state::new_id()[..8])
}

const SPEC_COLUMNS: &str = "id, name, request, folder, session_id, state, created_at, \
                            approved_at, export_path, export_sha, posted_by, posted_by_session, \
                            posted_by_name, build_session_id, legacy";

fn spec_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Spec> {
    Ok(Spec {
        id: row.get(0)?,
        name: row.get(1)?,
        request: row.get(2)?,
        folder: PathBuf::from(row.get::<_, String>(3)?),
        session_id: row.get(4)?,
        state: SpecState::parse(&row.get::<_, String>(5)?),
        created_at: row.get(6)?,
        approved_at: row.get(7)?,
        export_path: row.get(8)?,
        export_sha: row.get(9)?,
        posted_by: row.get(10)?,
        posted_by_session: row.get(11)?,
        posted_by_name: row.get(12)?,
        build_session_id: row.get(13)?,
        legacy: row.get(14)?,
    })
}

fn read_spec(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Spec>> {
    conn.query_row(
        &format!("SELECT {SPEC_COLUMNS} FROM specs WHERE id = ?1"),
        params![id],
        spec_row,
    )
    .optional()
}

fn read_record(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<SpecRecord>> {
    let Some(spec) = read_spec(conn, id)? else {
        return Ok(None);
    };
    let mut statement = conn.prepare_cached(
        "SELECT batch, opened_at, submitted_at FROM spec_batches WHERE spec_id = ?1 \
         ORDER BY batch",
    )?;
    let batches = statement
        .query_map(params![id], |r| {
            Ok(Batch {
                batch: r.get(0)?,
                opened_at: r.get(1)?,
                submitted_at: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut statement = conn.prepare_cached(
        "SELECT qid, who, text, at FROM spec_messages WHERE spec_id = ?1 ORDER BY qid, seq",
    )?;
    let mut messages: std::collections::HashMap<String, Vec<Message>> =
        std::collections::HashMap::new();
    for row in statement.query_map(params![id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            Message {
                who: r.get(1)?,
                text: r.get(2)?,
                at: r.get(3)?,
            },
        ))
    })? {
        let (qid, message) = row?;
        messages.entry(qid).or_default().push(message);
    }
    let mut statement = conn.prepare_cached(
        "SELECT qid, batch, ord, theme, text, why, stakes, options_json, recommended, reply, \
         answer_json, answered_at FROM spec_questions WHERE spec_id = ?1 ORDER BY batch, ord",
    )?;
    let questions = statement
        .query_map(params![id], |r| {
            let qid: String = r.get(0)?;
            Ok(Question {
                batch: r.get(1)?,
                ord: r.get(2)?,
                theme: r.get(3)?,
                text: r.get(4)?,
                why: r.get(5)?,
                stakes: r.get(6)?,
                options: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                recommended: usize::try_from(r.get::<_, i64>(8)?).unwrap_or(0),
                reply: r.get(9)?,
                answer: r
                    .get::<_, Option<String>>(10)?
                    .and_then(|a| serde_json::from_str(&a).ok()),
                answered_at: r.get(11)?,
                messages: Vec::new(),
                qid,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|mut q| {
            q.messages = messages.remove(&q.qid).unwrap_or_default();
            q
        })
        .collect();
    let draft = conn
        .query_row(
            "SELECT version, at, body_json FROM spec_drafts WHERE spec_id = ?1 \
             ORDER BY version DESC LIMIT 1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?
        .and_then(|(version, at, body)| {
            serde_json::from_str(&body)
                .ok()
                .map(|body| StoredDraft { version, at, body })
        });
    Ok(Some(SpecRecord {
        spec,
        batches,
        questions,
        draft,
    }))
}

fn set_state(tx: &Transaction<'_>, id: &str, state: SpecState) -> rusqlite::Result<()> {
    let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
    if !spec.state.can_move(state) {
        return Err(invalid(format!(
            "spec {} never moves from {} to {}: the move is outside the spec lifecycle",
            spec.name,
            spec.state.as_str(),
            state.as_str()
        )));
    }
    tx.execute(
        "UPDATE specs SET state = ?2 WHERE id = ?1 AND state = ?3",
        params![id, state.as_str(), spec.state.as_str()],
    )?;
    Ok(())
}

fn remap_answer(
    answer_json: Option<&str>,
    old_options_json: &str,
    new_options: &[QuestionOption],
) -> Option<String> {
    let mut answer: Answer = serde_json::from_str(answer_json?).ok()?;
    if answer.own.is_some() {
        return serde_json::to_string(&answer).ok();
    }
    let old: Vec<QuestionOption> = serde_json::from_str(old_options_json).ok()?;
    let label = &old.get(answer.choice?)?.label;
    answer.choice = Some(new_options.iter().position(|o| &o.label == label)?);
    serde_json::to_string(&answer).ok()
}

fn add_message(
    tx: &Transaction<'_>,
    spec: &str,
    qid: &str,
    who: &str,
    text: &str,
    at: i64,
) -> rusqlite::Result<()> {
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM spec_messages WHERE spec_id = ?1 AND qid = ?2",
        params![spec, qid],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO spec_messages (spec_id, qid, seq, who, text, at) VALUES (?1, ?2, ?3, ?4, \
         ?5, ?6)",
        params![spec, qid, seq, who, text, at],
    )?;
    Ok(())
}

pub type StoreHook = std::sync::Arc<dyn Fn(bool) + Send + Sync>;

pub struct SpecStore {
    db: LazyDb,
    hook: std::sync::RwLock<Option<StoreHook>>,
}

impl std::fmt::Debug for SpecStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpecStore").field("db", &self.db).finish()
    }
}

impl SpecStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            db: LazyDb::new(state_dir.join(SPECS_FILE), SCHEMA, migrate),
            hook: std::sync::RwLock::new(None),
        }
    }

    pub fn set_hook(&self, hook: Option<StoreHook>) {
        *self
            .hook
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = hook;
    }

    pub fn hooked(&self) -> bool {
        self.hook
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    fn after(&self, wrote: bool) {
        let hook = self
            .hook
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(hook) = hook {
            hook(wrote);
        }
    }

    fn with<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Res<T> {
        let mut wrote = false;
        let out = self.db.with(|c| {
            let before = c.total_changes();
            let out = f(c);
            wrote = out.is_ok() && c.total_changes() != before;
            out
        });
        self.after(wrote);
        out.map_err(SpecError::Store)
    }

    fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>) -> Res<T> {
        let mut wrote = false;
        let out = self.transaction_unhooked(|tx| {
            let before = tx.total_changes();
            let out = f(tx);
            wrote = out.is_ok() && tx.total_changes() != before;
            out
        });
        self.after(wrote && out.is_ok());
        out
    }

    fn transaction_unhooked<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> Res<T> {
        let mut refused = None;
        let out = self.db.transaction(|tx| {
            f(tx).map_err(|e| match e {
                rusqlite::Error::ToSqlConversionFailure(inner) => {
                    match inner.downcast::<Refuse>() {
                        Ok(r) => {
                            refused = Some(r.0.clone());
                            rusqlite::Error::InvalidQuery
                        }
                        Err(other) => rusqlite::Error::ToSqlConversionFailure(other),
                    }
                }
                other => other,
            })
        });
        match (out, refused) {
            (_, Some(why)) => Err(why),
            (Ok(v), None) => Ok(v),
            (Err(e), None) => Err(SpecError::Store(e)),
        }
    }

    pub fn bound(&self, session: &str) -> Res<Option<Spec>> {
        self.with(|c| {
            c.query_row(
                &format!(
                    "SELECT {SPEC_COLUMNS} FROM specs WHERE session_id = ?1 \
                     ORDER BY created_at DESC, rowid DESC LIMIT 1"
                ),
                params![session],
                spec_row,
            )
            .optional()
        })
    }

    pub fn get(&self, id: &str) -> Res<SpecRecord> {
        self.with(|c| read_record(c, id))?
            .ok_or_else(|| SpecError::NotFound(format!("spec {id}")))
    }

    pub fn list(&self) -> Res<Vec<SpecRecord>> {
        self.with(|c| {
            let ids: Vec<String> = c
                .prepare("SELECT id FROM specs ORDER BY created_at DESC, rowid DESC")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut out = Vec::with_capacity(ids.len());
            for id in ids {
                if let Some(record) = read_record(c, &id)? {
                    out.push(record);
                }
            }
            Ok(out)
        })
    }

    pub fn post(&self, session: &str, poster: &Poster) -> Res<()> {
        let (by, by_session, by_name) = poster.columns();
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO spec_posters \
                 (session_id, posted_by, posted_by_session, posted_by_name) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![session, by, by_session, by_name],
            )
            .map(drop)
        })
    }

    pub fn ask(&self, session: &str, folder: &Path, ask: &Ask, now: i64) -> Res<Asked> {
        self.transaction(|tx| {
            let bound: Option<Spec> = tx
                .query_row(
                    &format!(
                        "SELECT {SPEC_COLUMNS} FROM specs WHERE session_id = ?1 \
                         ORDER BY created_at DESC, rowid DESC LIMIT 1"
                    ),
                    params![session],
                    spec_row,
                )
                .optional()?;
            let created = bound.is_none();
            let spec = match bound {
                Some(spec) if spec.state.is_locked() => {
                    return Err(invalid(format!(
                        "spec {} is {}: nothing more is asked for it",
                        spec.name,
                        spec.state.as_str()
                    )));
                }
                Some(spec) => spec,
                None => {
                    let name = ask.name.clone().ok_or_else(|| {
                        invalid("name is missing: the first spec_ask names the spec")
                    })?;
                    let request = ask.request.clone().ok_or_else(|| {
                        invalid(
                            "request is missing: the first spec_ask gives the operator's request",
                        )
                    })?;
                    let taken: bool = tx
                        .query_row("SELECT 1 FROM specs WHERE name = ?1", params![name], |_| {
                            Ok(true)
                        })
                        .optional()?
                        .unwrap_or(false);
                    if taken {
                        return Err(invalid(format!(
                            "name {name:?} is taken by another spec: choose another"
                        )));
                    }
                    let id = new_spec_id();
                    tx.execute(
                        "INSERT INTO specs (id, name, request, folder, session_id, state, \
                         created_at, posted_by, posted_by_session, posted_by_name) \
                         SELECT ?1, ?2, ?3, ?4, ?5, 'asking', ?6, p.posted_by, \
                         p.posted_by_session, p.posted_by_name \
                         FROM (SELECT ?5 AS sid) LEFT JOIN spec_posters p ON p.session_id = sid",
                        params![id, name, request, folder.to_string_lossy(), session, now],
                    )?;
                    tx.execute(
                        "DELETE FROM spec_posters WHERE session_id = ?1",
                        params![session],
                    )?;
                    read_spec(tx, &id)?.expect("just inserted")
                }
            };
            let open: Option<i64> = tx
                .query_row(
                    "SELECT batch FROM spec_batches WHERE spec_id = ?1 AND submitted_at IS NULL",
                    params![spec.id],
                    |r| r.get(0),
                )
                .optional()?;
            let known: Vec<(String, i64)> = tx
                .prepare_cached("SELECT qid, batch FROM spec_questions WHERE spec_id = ?1")?
                .query_map(params![spec.id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            if let Some(open) = open {
                let missing: Vec<&str> = ask
                    .questions
                    .iter()
                    .filter(|q| !known.iter().any(|(id, b)| *id == q.id && *b == open))
                    .map(|q| q.id.as_str())
                    .collect();
                if !missing.is_empty() {
                    return Err(invalid(format!(
                        "batch {open} is open and does not hold {}: while a batch is open, \
                         spec_ask only updates its questions (the operator sends their answers \
                         first)",
                        missing.join(", ")
                    )));
                }
                for q in &ask.questions {
                    let options = serde_json::to_string(&q.options).unwrap_or_default();
                    let (old_options, old_answer): (String, Option<String>) = tx.query_row(
                        "SELECT options_json, answer_json FROM spec_questions \
                         WHERE spec_id = ?1 AND qid = ?2",
                        params![spec.id, q.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    let answer = remap_answer(old_answer.as_deref(), &old_options, &q.options);
                    let cleared = old_answer.is_some() && answer.is_none();
                    tx.execute(
                        "UPDATE spec_questions SET theme = ?3, text = ?4, why = ?5, stakes = ?6, \
                         options_json = ?7, recommended = ?8, reply = COALESCE(?9, reply), \
                         answer_json = ?11, \
                         answered_at = CASE WHEN ?10 THEN NULL ELSE answered_at END \
                         WHERE spec_id = ?1 AND qid = ?2",
                        params![
                            spec.id,
                            q.id,
                            q.theme,
                            q.text,
                            q.why,
                            q.stakes,
                            options,
                            i64::try_from(q.recommended).unwrap_or(0),
                            q.reply,
                            cleared,
                            answer,
                        ],
                    )?;
                    if let Some(reply) = &q.reply {
                        add_message(tx, &spec.id, &q.id, "agent", reply, now)?;
                    }
                }
                set_state(tx, &spec.id, SpecState::Asking)?;
                let spec = read_spec(tx, &spec.id)?.expect("exists");
                return Ok(Asked {
                    spec,
                    batch: open,
                    updated: true,
                    created,
                });
            }
            if let Some(q) = ask
                .questions
                .iter()
                .find(|q| known.iter().any(|(id, _)| *id == q.id))
            {
                return Err(invalid(format!(
                    "question id {} was asked in an earlier batch: give a new id",
                    q.id
                )));
            }
            if known.len() + ask.questions.len() > MAX_QUESTIONS {
                return Err(invalid(format!(
                    "spec {} has had {} questions; at most {MAX_QUESTIONS} over its life: \
                     settle the rest yourself and write the spec with spec_draft",
                    spec.name,
                    known.len()
                )));
            }
            let batch: i64 = tx.query_row(
                "SELECT COALESCE(MAX(batch), 0) + 1 FROM spec_batches WHERE spec_id = ?1",
                params![spec.id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO spec_batches (spec_id, batch, opened_at) VALUES (?1, ?2, ?3)",
                params![spec.id, batch, now],
            )?;
            for (ord, q) in ask.questions.iter().enumerate() {
                tx.execute(
                    "INSERT INTO spec_questions (spec_id, qid, batch, ord, theme, text, why, \
                     stakes, options_json, recommended, reply) VALUES (?1, ?2, ?3, ?4, ?5, ?6, \
                     ?7, ?8, ?9, ?10, ?11)",
                    params![
                        spec.id,
                        q.id,
                        batch,
                        i64::try_from(ord).unwrap_or(0),
                        q.theme,
                        q.text,
                        q.why,
                        q.stakes,
                        serde_json::to_string(&q.options).unwrap_or_default(),
                        i64::try_from(q.recommended).unwrap_or(0),
                        q.reply,
                    ],
                )?;
            }
            set_state(tx, &spec.id, SpecState::Asking)?;
            let spec = read_spec(tx, &spec.id)?.expect("exists");
            Ok(Asked {
                spec,
                batch,
                updated: false,
                created,
            })
        })
    }

    pub fn draft(&self, session: &str, draft: &Draft, now: i64) -> Res<(Spec, i64)> {
        let body = serde_json::to_string(draft).map_err(|e| SpecError::Invalid(e.to_string()))?;
        self.transaction(|tx| {
            let spec: Spec = tx
                .query_row(
                    &format!(
                        "SELECT {SPEC_COLUMNS} FROM specs WHERE session_id = ?1 \
                         ORDER BY created_at DESC, rowid DESC LIMIT 1"
                    ),
                    params![session],
                    spec_row,
                )
                .optional()?
                .ok_or_else(|| {
                    invalid(
                        "this session has no spec: call spec_ask first (it names the spec and \
                         records the request)",
                    )
                })?;
            if spec.state.is_locked() {
                return Err(invalid(format!(
                    "spec {} is {}: it takes no new draft (a new spec supersedes it)",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            let version: i64 = tx.query_row(
                "SELECT COALESCE(MAX(version), 0) + 1 FROM spec_drafts WHERE spec_id = ?1",
                params![spec.id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO spec_drafts (spec_id, version, body_json, at) VALUES (?1, ?2, ?3, ?4)",
                params![spec.id, version, body, now],
            )?;
            let open: bool = tx
                .query_row(
                    "SELECT 1 FROM spec_batches WHERE spec_id = ?1 AND submitted_at IS NULL",
                    params![spec.id],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !open {
                set_state(tx, &spec.id, SpecState::Ready)?;
            }
            Ok((read_spec(tx, &spec.id)?.expect("exists"), version))
        })
    }

    pub fn answer(&self, id: &str, qid: &str, answer: &Answer, now: i64) -> Res<()> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state.is_locked() {
                return Err(invalid(format!(
                    "spec {} is {}",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            let options: String = tx
                .query_row(
                    "SELECT options_json FROM spec_questions WHERE spec_id = ?1 AND qid = ?2",
                    params![id, qid],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| not_found(format!("question {qid} of spec {}", spec.name)))?;
            let count =
                serde_json::from_str::<Vec<QuestionOption>>(&options).map_or(0, |o| o.len());
            match (answer.choice, &answer.own) {
                (Some(c), None) if c < count => {}
                (Some(c), None) => {
                    return Err(invalid(format!(
                        "choice {c}: question {qid} has {count} options"
                    )));
                }
                (None, Some(own)) if !own.trim().is_empty() => {
                    if own.chars().count() > MAX_FIELD_CHARS {
                        return Err(invalid(format!(
                            "own is longer than {MAX_FIELD_CHARS} characters"
                        )));
                    }
                }
                _ => return Err(invalid("give choice (an option index) or own (text)")),
            }
            let json = serde_json::to_string(answer).unwrap_or_default();
            tx.execute(
                "UPDATE spec_questions SET answer_json = ?3, answered_at = ?4 WHERE spec_id = ?1 \
                 AND qid = ?2",
                params![id, qid, json, now],
            )?;
            Ok(())
        })
    }

    pub fn discuss(&self, id: &str, qid: &str, text: &str, now: i64) -> Res<(Spec, Question)> {
        let text = text.trim();
        if text.is_empty() {
            return Err(SpecError::Invalid("text is empty".into()));
        }
        if text.chars().count() > MAX_FIELD_CHARS {
            return Err(SpecError::Invalid(format!(
                "text is longer than {MAX_FIELD_CHARS} characters"
            )));
        }
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state.is_locked() {
                return Err(invalid(format!(
                    "spec {} is {}",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            let open: Option<i64> = tx
                .query_row(
                    "SELECT q.batch FROM spec_questions q JOIN spec_batches b \
                     ON b.spec_id = q.spec_id AND b.batch = q.batch \
                     WHERE q.spec_id = ?1 AND q.qid = ?2 AND b.submitted_at IS NULL",
                    params![id, qid],
                    |r| r.get(0),
                )
                .optional()?;
            if open.is_none() {
                return Err(invalid(format!(
                    "question {qid} is not in the open batch of spec {}",
                    spec.name
                )));
            }
            add_message(tx, id, qid, "you", text, now)?;
            let record = read_record(tx, id)?.expect("exists");
            let question = record
                .questions
                .into_iter()
                .find(|q| q.qid == qid)
                .expect("checked above");
            Ok((record.spec, question))
        })
    }

    pub fn submit(&self, id: &str, now: i64) -> Res<(Spec, Option<i64>, Vec<Question>)> {
        self.transaction(|tx| {
            let record = read_record(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if record.spec.state.is_locked() {
                return Err(invalid(format!(
                    "spec {} is {}",
                    record.spec.name,
                    record.spec.state.as_str()
                )));
            }
            let number = if let Some(open) = record.open_batch() {
                for q in record
                    .questions
                    .iter()
                    .filter(|q| q.batch == open.batch && q.answer.is_none())
                {
                    let answer = Answer {
                        choice: Some(q.recommended),
                        own: None,
                        source: "recommended".into(),
                    };
                    tx.execute(
                        "UPDATE spec_questions SET answer_json = ?3, answered_at = ?4 \
                         WHERE spec_id = ?1 AND qid = ?2",
                        params![id, q.qid, serde_json::to_string(&answer).unwrap_or_default(), now],
                    )?;
                }
                tx.execute(
                    "UPDATE spec_batches SET submitted_at = ?3 WHERE spec_id = ?1 AND batch = ?2",
                    params![id, open.batch, now],
                )?;
                open.batch
            } else {
                let sent = |q: &Question| {
                    record
                        .batches
                        .iter()
                        .find(|b| b.batch == q.batch)
                        .and_then(|b| b.submitted_at)
                };
                let changed: Vec<&Question> = record
                    .questions
                    .iter()
                    .filter(|q| q.answered_at.zip(sent(q)).is_some_and(|(a, s)| a > s))
                    .collect();
                if changed.is_empty() {
                    return Err(invalid(format!(
                        "spec {} has no open batch and no answer changed since it was sent",
                        record.spec.name
                    )));
                }
                for q in &changed {
                    tx.execute(
                        "UPDATE spec_batches SET submitted_at = ?3 WHERE spec_id = ?1 AND batch = ?2",
                        params![id, q.batch, now],
                    )?;
                }
                let ids: Vec<String> = changed.iter().map(|q| q.qid.clone()).collect();
                set_state(tx, id, SpecState::Writing)?;
                let after = read_record(tx, id)?.expect("exists");
                let questions = after
                    .questions
                    .into_iter()
                    .filter(|q| ids.contains(&q.qid))
                    .collect();
                return Ok((after.spec, None, questions));
            };
            set_state(tx, id, SpecState::Writing)?;
            let after = read_record(tx, id)?.expect("exists");
            let questions = after
                .questions
                .into_iter()
                .filter(|q| q.batch == number)
                .collect();
            Ok((after.spec, Some(number), questions))
        })
    }

    pub fn approvable(&self, id: &str) -> Res<(SpecRecord, StoredDraft)> {
        let record = self.get(id)?;
        if record.spec.state.is_locked() {
            return Err(SpecError::Invalid(format!(
                "spec {} is {} already",
                record.spec.name,
                record.spec.state.as_str()
            )));
        }
        if let Some(open) = record.open_batch() {
            return Err(SpecError::Invalid(format!(
                "spec {} has batch {} open: send its answers first",
                record.spec.name, open.batch
            )));
        }
        let draft = record.draft.clone().ok_or_else(|| {
            SpecError::Invalid(format!("spec {} has no draft yet", record.spec.name))
        })?;
        Ok((record, draft))
    }

    pub fn approved(&self, id: &str, version: i64, path: &Path, sha: &str, now: i64) -> Res<Spec> {
        self.transaction(|tx| {
            let latest: Option<i64> = tx.query_row(
                "SELECT MAX(version) FROM spec_drafts WHERE spec_id = ?1",
                params![id],
                |r| r.get(0),
            )?;
            if latest != Some(version) {
                return Err(invalid(format!(
                    "spec {id} got a new draft while it was being approved: read it and approve again"
                )));
            }
            let changed = tx.execute(
                "UPDATE specs SET state = 'approved', approved_at = ?2, export_path = ?3, \
                 export_sha = ?4, build_session_id = NULL \
                 WHERE id = ?1 AND state <> 'approved'",
                params![id, now, path.to_string_lossy(), sha],
            )?;
            if changed == 0 {
                return Err(invalid(format!("spec {id} is approved already, or gone")));
            }
            Ok(read_spec(tx, id)?.expect("exists"))
        })
    }

    pub fn rebind(&self, id: &str, from: Option<&str>, session: &str) -> Res<Spec> {
        self.transaction(|tx| {
            let changed = tx.execute(
                "UPDATE specs SET session_id = ?2 WHERE id = ?1 AND session_id IS ?3",
                params![id, session, from],
            )?;
            if changed == 0 {
                return Err(invalid(format!(
                    "spec {id} moved to another session while this one started: resume it again"
                )));
            }
            read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))
        })
    }

    pub fn set_build(&self, id: &str, session: &str) -> Res<Spec> {
        self.transaction(|tx| {
            let changed = tx.execute(
                "UPDATE specs SET build_session_id = ?2 WHERE id = ?1 AND state = 'approved'",
                params![id, session],
            )?;
            if changed == 0 {
                return Err(invalid(format!(
                    "spec {id} is no longer approved: its build session is not recorded"
                )));
            }
            read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))
        })
    }

    pub fn follow_build(&self, from: &str, to: &str) -> Res<Vec<String>> {
        self.transaction(|tx| {
            let ids = tx
                .prepare_cached("SELECT id FROM specs WHERE build_session_id = ?1")?
                .query_map(params![from], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            tx.execute(
                "UPDATE specs SET build_session_id = ?2 WHERE build_session_id = ?1",
                params![from, to],
            )?;
            Ok(ids)
        })
    }

    pub fn reopen(&self, id: &str, build: Option<&str>) -> Res<Spec> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state != SpecState::Approved {
                return Err(invalid(format!(
                    "spec {} is {}: only an approved spec is reopened",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            let changed = tx.execute(
                "UPDATE specs SET state = 'writing', approved_at = NULL, export_path = NULL, \
                 export_sha = NULL, build_session_id = NULL \
                 WHERE id = ?1 AND state = 'approved' AND build_session_id IS ?2",
                params![id, build],
            )?;
            if changed == 0 {
                return Err(invalid(format!(
                    "spec {} got a build session while it was being reopened",
                    spec.name
                )));
            }
            read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))
        })
    }

    pub fn scrap(&self, id: &str) -> Res<()> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state.is_locked() {
                return Err(invalid(format!(
                    "spec {} is {}: only a spec that is not approved is scrapped",
                    spec.name,
                    spec.state.as_str()
                )));
            }
            for table in SPEC_ROWS {
                tx.execute(
                    &format!("DELETE FROM {table} WHERE spec_id = ?1"),
                    params![id],
                )?;
            }
            tx.execute("DELETE FROM specs WHERE id = ?1", params![id])?;
            Ok(())
        })
    }

    pub fn unpost(&self, session: &str) -> Res<()> {
        self.with(|c| {
            c.execute(
                "DELETE FROM spec_posters WHERE session_id = ?1",
                params![session],
            )
            .map(drop)
        })
    }

    pub fn open_spec_sessions(&self) -> Res<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT session_id FROM specs WHERE session_id IS NOT NULL \
                 AND state IN ('asking', 'writing', 'ready')",
            )?
            .query_map([], |r| r.get(0))?
            .collect()
        })
    }
}

pub fn answers_prompt(name: &str, batch: Option<i64>, questions: &[Question]) -> String {
    let mut out = match batch {
        Some(n) => format!("Spec answers for {name}, round {n}:\n"),
        None => format!("Changed spec answers for {name}:\n"),
    };
    for q in questions {
        if let Some((text, by)) = q.answer_words() {
            let _ = writeln!(out, "- {}: {} ({by})", q.theme, text);
        }
    }
    out.push_str(
        "Next: if an answer leaves something only the operator can settle, ask it with spec_ask; \
         else write the spec with spec_draft.",
    );
    out
}

pub fn discussion_prompt(question: &Question, text: &str) -> String {
    format!(
        "Discussion on spec question {} ({}): {}\nReply with spec_ask on that question id and a \
         reply; change its options if the discussion warrants it.",
        question.qid,
        question.theme,
        text.trim()
    )
}

pub fn start_prompt(request: &str) -> String {
    format!(
        "You are the spec session for this request from the operator:\n\n{request}\n\n\
         Read the code enough to ask good questions. Then ask only what the code cannot settle: \
         1-5 questions with mcp__flywheel__spec_ask (the first call also names the spec, a kebab \
         slug, and gives the request exactly as written above), each with your recommended \
         option and always the simplest option offered. End your turn after spec_ask; the \
         answers arrive as your next prompt, and so does any discussion on a question. Then \
         write what we want with mcp__flywheel__spec_draft, in the operator's terms: no claims \
         about code, no file paths, no test commands, no implementation. Never ask the operator \
         in plain text."
    )
}

pub fn approved_prompt(name: &str, version: i64) -> String {
    format!(
        "From the flywheel hub: the operator approved spec {name} (draft v{version}) and a build \
         session has it now. Your part is done: change nothing and end your turn."
    )
}

pub fn scrapped_prompt(name: &str) -> String {
    format!(
        "From the flywheel hub: the operator scrapped spec {name}; it is gone. Ask and draft \
         nothing more for it."
    )
}

pub fn build_prompt(name: &str, export: &str) -> String {
    format!(
        "Build the approved spec {name} at {export}. Plan it, use workers, and land it through \
         the repo's normal path. Report when done."
    )
}

pub fn reopen_prompt(name: &str, version: Option<i64>) -> String {
    let last = version.map_or_else(String::new, |v| format!(" Its last draft was v{v}."));
    format!(
        "From the flywheel hub: the operator reopened spec {name}.{last} Ask what they want \
         changed with spec_ask if you need to, then record the revised spec with spec_draft."
    )
}

pub fn resume_prompt(record: &SpecRecord) -> String {
    let spec = &record.spec;
    let mut out = format!(
        "You are resuming the spec session for spec {} (the session before you ended). The \
         operator's request:\n\n{}\n\nAnswers so far:\n",
        spec.name, spec.request
    );
    for q in &record.questions {
        let answer = q
            .answer_words()
            .map_or_else(|| "not answered yet".to_owned(), |(text, _)| text);
        let _ = writeln!(out, "- {} [{}]: {answer}", q.theme, q.qid);
    }
    if let Some(draft) = &record.draft {
        let _ = writeln!(
            out,
            "\nLatest draft (v{}): {}",
            draft.version,
            serde_json::to_string(&draft.body).unwrap_or_default()
        );
    }
    out.push_str(if record.open_batch().is_some() {
        "\nA batch of questions is open: end your turn; the answers arrive as your next prompt."
    } else {
        "\nAsk what only the operator can settle with spec_ask, else write the spec with \
         spec_draft: what we want in the operator's terms, no code claims, file paths, test \
         commands, or implementation."
    });
    out
}

pub fn render_markdown(spec: &Spec, draft: &StoredDraft, approved_at: i64) -> String {
    let d = &draft.body;
    let date = chrono::DateTime::from_timestamp_millis(approved_at)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let title = if d.name.trim().is_empty() {
        spec.name.as_str()
    } else {
        d.name.trim()
    };
    let mut out = format!("# {title}\n\n");
    let _ = writeln!(
        out,
        "Approved {date} by the operator in the hub (spec {}, draft v{}).\n",
        spec.id, draft.version
    );
    let _ = writeln!(out, "## Request\n\n{}\n", spec.request.trim());
    let _ = writeln!(out, "## Outcome\n\n{}\n", d.outcome.trim());
    let list = |out: &mut String, title: &str, items: &[String]| {
        let items: Vec<&str> = items
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if items.is_empty() {
            return;
        }
        let _ = writeln!(out, "## {title}\n");
        for item in items {
            let _ = writeln!(out, "- {item}");
        }
        out.push('\n');
    };
    list(&mut out, "In scope", &d.scope_in);
    list(&mut out, "Out of scope", &d.scope_out);
    out.push_str("## Done when\n\n");
    for c in &d.criteria {
        let _ = writeln!(out, "- **{}**: {}", c.id.trim(), c.text.trim());
    }
    out
}

pub fn summary(record: &SpecRecord) -> Value {
    json!({
        "id": record.spec.id,
        "name": record.spec.name,
        "state": record.spec.state,
        "folder": record.spec.folder,
        "session": record.spec.session_id,
        "open": record.open_unanswered(),
        "updated": record.updated(),
        "build": record.spec.build_session_id,
    })
}

#[cfg(test)]
mod tests;
