//! Specs: an operator's request turned into an approved spec by an agent
//! session that asks the operator questions (`spec_ask`) in batches and
//! writes structured drafts (`spec_draft`), kept in `<state-dir>/specs.db`.
//!
//! A spec is bound to one agent session at a time (`session_id`); its
//! state runs `asking` (a batch is open) -> `writing` (answers sent) ->
//! `ready` (a draft and no open batch) -> `approved` (exported; nothing
//! changes it after). [`SpecStore`] is the rules and the file; the hub
//! side (`crate::hub::specs`) resolves sessions, delivers prompts, and
//! raises the `spec:<id>` hold.

use crate::sqlite_store::LazyDb;
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

pub mod build;
pub mod cleanup;
pub mod review;

/// The spec store's file in the state dir.
pub const SPECS_FILE: &str = "specs.db";
/// 3 was the removed build stage's tables; 4 drops them, so a store a hub
/// with that stage wrote still opens.
const SCHEMA: i64 = 9;
/// Questions one `spec_ask` call may open.
pub const MAX_BATCH: usize = 5;
/// Questions over a spec's life.
pub const MAX_QUESTIONS: usize = 10;
/// Options per question.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 4;
/// The longest text field (characters).
pub const MAX_FIELD_CHARS: usize = 4000;
/// The longest request (characters).
pub const MAX_REQUEST_CHARS: usize = 8000;
/// The longest draft, as JSON (bytes).
pub const MAX_DRAFT_BYTES: usize = 64 * 1024;
/// The longest spec name (a kebab slug).
pub const MAX_NAME_CHARS: usize = 64;

/// What `spec_ask` tells the session.
pub const ASK_RECORDED: &str =
    "Recorded. End your turn now; the operator's answers arrive as your next prompt.";

/// Schema 1: the tables M1 shipped.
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

fn migrate(conn: &rusqlite::Connection, from: i64) -> rusqlite::Result<()> {
    if from < 1 {
        conn.execute_batch(V1_DDL)?;
    }
    if from < 2 {
        // What a landed spec actually took (M3 fills these at landing);
        // `history` reads them per size.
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
        // Who posted the request: kept per spec session from its start
        // until its first `spec_ask` creates the spec row, then on the row.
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
        // An approved spec's tasks and where each stands (see `build`).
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
        // Review, landing, and the sessions a build started (see `build`).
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
        // One read-only review per ready draft version (see `review`).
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
    if from < 9 {
        // What the flow started that still exists, and why (see `cleanup`).
        conn.execute_batch(cleanup::DDL)?;
    }
    Ok(())
}

/// Who posted a spec request: the operator, or a session (its id, and
/// its name when it posted).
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

/// Where a spec is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecState {
    Asking,
    Writing,
    Ready,
    Approved,
    /// Approved, then withdrawn: no build, no new draft.
    Withdrawn,
}

impl SpecState {
    /// Approved or withdrawn: the spec takes no more questions, answers,
    /// or drafts.
    pub fn is_locked(self) -> bool {
        matches!(self, Self::Approved | Self::Withdrawn)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Asking => "asking",
            Self::Writing => "writing",
            Self::Ready => "ready",
            Self::Approved => "approved",
            Self::Withdrawn => "withdrawn",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "asking" => Self::Asking,
            "writing" => Self::Writing,
            "ready" => Self::Ready,
            "withdrawn" => Self::Withdrawn,
            _ => Self::Approved,
        }
    }
}

/// One spec's row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Spec {
    pub id: String,
    pub name: String,
    pub request: String,
    pub folder: PathBuf,
    pub session_id: Option<String>,
    pub state: SpecState,
    pub size: Option<String>,
    pub created_at: i64,
    pub approved_at: Option<i64>,
    pub export_path: Option<String>,
    pub export_sha: Option<String>,
    /// `you` or `session`; none for a spec from before posters were kept.
    pub posted_by: Option<String>,
    pub posted_by_session: Option<String>,
    /// The posting session's name when it posted.
    pub posted_by_name: Option<String>,
    /// When its last task landed: the spec reads built.
    pub landed_at: Option<i64>,
    /// What the build took (see [`SpecStore::landed`]).
    pub actual_sessions: Option<i64>,
    pub actual_minutes: Option<i64>,
    pub actual_cost_usd: Option<f64>,
}

/// One option of a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub detail: String,
    /// What the operator will see under this option, in a line.
    #[serde(default)]
    pub effect: Option<String>,
}

/// An answer to a question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub choice: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<String>,
    /// `you` or `recommended`.
    pub source: String,
}

/// One message of a question's discussion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    /// `you` or `agent`.
    pub who: String,
    pub text: String,
    pub at: i64,
}

/// A question as kept.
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
    /// Its answer in words, and who gave it (`you`, `your own words`,
    /// `recommended`).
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

/// A batch of questions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Batch {
    pub batch: i64,
    pub opened_at: i64,
    pub submitted_at: Option<i64>,
}

/// A stored draft.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StoredDraft {
    pub version: i64,
    pub at: i64,
    pub body: Draft,
}

/// Everything about one spec.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpecRecord {
    pub spec: Spec,
    pub batches: Vec<Batch>,
    pub questions: Vec<Question>,
    pub draft: Option<StoredDraft>,
}

impl SpecRecord {
    /// The batch not yet submitted, if any.
    pub fn open_batch(&self) -> Option<&Batch> {
        self.batches.iter().find(|b| b.submitted_at.is_none())
    }

    /// Questions of the open batch with no answer.
    pub fn open_unanswered(&self) -> usize {
        self.open_batch().map_or(0, |open| {
            self.questions
                .iter()
                .filter(|q| q.batch == open.batch && q.answer.is_none())
                .count()
        })
    }

    /// When anything in it last changed (unix ms).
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

/// One question as `spec_ask` gives it.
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

/// `spec_ask`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub name: Option<String>,
    pub request: Option<String>,
    pub questions: Vec<AskQuestion>,
}

/// What `spec_ask` did.
#[derive(Debug, Clone, PartialEq)]
pub struct Asked {
    pub spec: Spec,
    pub batch: i64,
    /// It answered a discussion in the open batch (no new batch).
    pub updated: bool,
    /// This call created the spec.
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

/// Whether `name` is a kebab slug: lowercase letters, digits, and single
/// dashes, starting with a letter or digit.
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

/// `spec_ask`'s arguments, checked; errors name the field.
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

/// How a criterion is checked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// `command` or `manual`.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub how: String,
}

/// One done-when criterion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub check: Option<Check>,
    /// `visible` or `held-out`.
    #[serde(default)]
    pub visibility: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<String>,
    /// It states the limits: two clients, two writers, max sizes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limits: bool,
}

/// One decision and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub text: String,
    pub source: String,
}

/// One milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Milestone {
    pub name: String,
    pub what: String,
    /// Why it is risky (its start waits on the operator); absent: safe.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "risk_of"
    )]
    pub risk: Option<String>,
    /// Parts built in parallel, each by its own builder.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<Part>,
}

/// What a part provides to and uses from the other parts of its milestone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interfaces {
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub uses: Vec<String>,
}

impl Interfaces {
    fn is_empty(&self) -> bool {
        self.provides.iter().all(|x| x.trim().is_empty())
            && self.uses.iter().all(|x| x.trim().is_empty())
    }
}

/// One part of a milestone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub name: String,
    pub what: String,
    /// The criterion ids it delivers.
    #[serde(default)]
    pub criteria: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interfaces: Option<Interfaces>,
}

/// One interaction the mockup shows, mapped to the criterion that checks
/// it or to `out` (not built by this spec).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interaction {
    pub what: String,
    pub criterion: String,
}

/// The effort a spec takes: a structured guess, or (drafts written before
/// the structured shape) free text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Estimate {
    Plan(EstimatePlan),
    Text(String),
}

/// A structured estimate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimatePlan {
    pub sessions: u32,
    pub hours: f64,
    pub cost_usd: f64,
}

impl std::fmt::Display for Estimate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plan(p) => write!(
                f,
                "about {} sessions, {} h, ${}",
                p.sessions, p.hours, p.cost_usd
            ),
            Self::Text(t) => f.write_str(t.trim()),
        }
    }
}

/// `risk` as a reason: a string, `true` (risky, no reason), or nothing.
fn risk_of<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Bool(true) => Some("risky".to_owned()),
        _ => None,
    })
}

/// A structured spec draft (`spec_draft`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Draft {
    pub name: String,
    /// `S`, `M`, or `L`.
    pub size: String,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default)]
    pub scope_in: Vec<String>,
    #[serde(default)]
    pub scope_out: Vec<String>,
    #[serde(default)]
    pub criteria: Vec<Criterion>,
    #[serde(default)]
    pub decisions: Vec<Decision>,
    #[serde(default)]
    pub milestones: Vec<Milestone>,
    /// A mockup of what the operator sees (a path or a URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mockup: Option<String>,
    /// Every interaction the mockup shows.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interactions: Vec<Interaction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimate: Option<Estimate>,
}

/// `spec_draft`'s `draft`, checked; errors name the criterion.
pub fn parse_draft(raw: &Value) -> Result<Draft, String> {
    if raw.is_null() {
        return Err("draft is missing".into());
    }
    if serde_json::to_vec(raw).map_or(0, |v| v.len()) > MAX_DRAFT_BYTES {
        return Err(format!("draft is larger than {MAX_DRAFT_BYTES} bytes"));
    }
    match raw.get("estimate") {
        None | Some(Value::Null) => {}
        Some(Value::String(_)) => {
            return Err(
                "draft.estimate must be an object {sessions, hours, cost_usd}, \
                        not a string"
                    .into(),
            );
        }
        Some(e) => {
            let plan: EstimatePlan = serde_json::from_value(e.clone())
                .map_err(|e| format!("draft.estimate: {e} (give {{sessions, hours, cost_usd}})"))?;
            let ok = |x: f64| x.is_finite() && x >= 0.0;
            if !ok(plan.hours) || !ok(plan.cost_usd) {
                return Err("draft.estimate: hours and cost_usd must be 0 or more".into());
            }
        }
    }
    let mut draft: Draft =
        serde_json::from_value(raw.clone()).map_err(|e| format!("draft: {e}"))?;
    draft.size = draft.size.trim().to_ascii_uppercase();
    if !matches!(draft.size.as_str(), "S" | "M" | "L") {
        return Err(format!("draft.size {:?} must be S, M, or L", draft.size));
    }
    if draft.outcome.trim().is_empty() {
        return Err("draft.outcome is empty".into());
    }
    if draft.criteria.is_empty() {
        return Err("draft.criteria is empty: give at least one criterion".into());
    }
    let mut seen = std::collections::HashSet::new();
    for (i, c) in draft.criteria.iter_mut().enumerate() {
        let who = if c.id.trim().is_empty() {
            format!("criterion {}", i + 1)
        } else {
            format!("criterion {}", c.id.trim())
        };
        c.id = c.id.trim().to_owned();
        if c.id.is_empty() {
            return Err(format!("{who} has no id"));
        }
        if !seen.insert(c.id.clone()) {
            return Err(format!("{who} is given twice"));
        }
        if c.text.trim().is_empty() {
            return Err(format!("{who} has no text"));
        }
        let Some(check) = c.check.as_mut() else {
            return Err(format!("{who} has no check"));
        };
        check.kind = check.kind.trim().to_ascii_lowercase();
        if check.how.trim().is_empty() {
            return Err(format!("{who}: check.how is empty"));
        }
        if check.kind != "command" && check.kind != "manual" {
            return Err(format!("{who}: check.kind must be command or manual"));
        }
        c.visibility = c.visibility.trim().to_ascii_lowercase();
        if c.visibility != "visible" && c.visibility != "held-out" {
            return Err(format!("{who}: visibility must be visible or held-out"));
        }
        if c.visibility == "held-out" && check.kind != "command" {
            return Err(format!(
                "{who} is held-out, so its check must be a command (kind command)"
            ));
        }
    }
    check_parts(&mut draft, &seen)?;
    check_mockup(&mut draft, &seen)?;
    if draft.size == "L"
        && !draft.criteria.iter().any(|c| c.limits)
        && !draft
            .decisions
            .iter()
            .any(|d| d.text.trim_start().starts_with(NO_LIMITS))
    {
        return Err(format!(
            "an L draft needs a limits criterion (limits: true; two clients, two writers, max \
             sizes) or a decision starting {NO_LIMITS:?} that says why none apply"
        ));
    }
    Ok(draft)
}

/// The decision prefix that excuses an L draft from a limits criterion.
pub const NO_LIMITS: &str = "No limits:";

/// Parts: a criterion they name exists; with 2+ parts in a milestone,
/// every part states its interfaces.
fn check_parts(draft: &mut Draft, ids: &std::collections::HashSet<String>) -> Result<(), String> {
    for m in &mut draft.milestones {
        let several = m.parts.len() >= 2;
        for (i, p) in m.parts.iter_mut().enumerate() {
            p.name = p.name.trim().to_owned();
            let who = if p.name.is_empty() {
                format!("milestone {} part {}", m.name.trim(), i + 1)
            } else {
                format!("milestone {} part {}", m.name.trim(), p.name)
            };
            if p.name.is_empty() {
                return Err(format!("{who} has no name"));
            }
            if p.what.trim().is_empty() {
                return Err(format!("{who} has no what"));
            }
            for c in &mut p.criteria {
                *c = c.trim().to_owned();
                if !ids.contains(c.as_str()) {
                    return Err(format!(
                        "{who} names criterion {c:?}, which is not in draft.criteria"
                    ));
                }
            }
            if several && p.interfaces.as_ref().is_none_or(Interfaces::is_empty) {
                return Err(format!(
                    "{who} has no interfaces: when a milestone has 2+ parts, each states what it \
                     provides to and uses from the others (interfaces.provides / .uses)"
                ));
            }
        }
    }
    Ok(())
}

/// A mockup lists its interactions, each mapped to a criterion or `out`.
fn check_mockup(draft: &mut Draft, ids: &std::collections::HashSet<String>) -> Result<(), String> {
    draft.mockup = draft
        .mockup
        .take()
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty());
    if draft.mockup.is_some() && draft.interactions.is_empty() {
        return Err(
            "draft.mockup is set but draft.interactions is empty: list every interaction the \
             mockup shows, each mapped to a criterion id or \"out\""
                .into(),
        );
    }
    for (i, x) in draft.interactions.iter_mut().enumerate() {
        x.criterion = x.criterion.trim().to_owned();
        if x.what.trim().is_empty() {
            return Err(format!("interaction {} has no what", i + 1));
        }
        if x.criterion != "out" && !ids.contains(x.criterion.as_str()) {
            return Err(format!(
                "interaction {} ({}) names criterion {:?}, which is not in draft.criteria \
                 (give a criterion id or \"out\")",
                i + 1,
                x.what.trim(),
                x.criterion
            ));
        }
    }
    Ok(())
}

/// What the store refuses or fails with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpecError {
    /// Nothing by that id (or the session has no spec).
    NotFound(String),
    /// Not allowed now, or malformed.
    Invalid(String),
    /// The file.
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

/// A refusal raised inside a transaction (carried out through rusqlite).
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

/// A new spec id: `spec-` and 8 hex.
pub fn new_spec_id() -> String {
    format!("spec-{}", &crate::state::new_id()[..8])
}

const SPEC_COLUMNS: &str = "id, name, request, folder, session_id, state, size, created_at, \
                            approved_at, export_path, export_sha, posted_by, posted_by_session, \
                            posted_by_name, landed_at, actual_sessions, actual_minutes, \
                            actual_cost_usd";

fn spec_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Spec> {
    Ok(Spec {
        id: row.get(0)?,
        name: row.get(1)?,
        request: row.get(2)?,
        folder: PathBuf::from(row.get::<_, String>(3)?),
        session_id: row.get(4)?,
        state: SpecState::parse(&row.get::<_, String>(5)?),
        size: row.get(6)?,
        created_at: row.get(7)?,
        approved_at: row.get(8)?,
        export_path: row.get(9)?,
        export_sha: row.get(10)?,
        posted_by: row.get(11)?,
        posted_by_session: row.get(12)?,
        posted_by_name: row.get(13)?,
        landed_at: row.get(14)?,
        actual_sessions: row.get(15)?,
        actual_minutes: row.get(16)?,
        actual_cost_usd: row.get(17)?,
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
    tx.execute(
        "UPDATE specs SET state = ?2 WHERE id = ?1",
        params![id, state.as_str()],
    )?;
    Ok(())
}

/// The saved answer after a question's options are replaced: an own-words
/// answer stands, a picked option follows its label to its new index, and a
/// pick whose option is gone is cleared.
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

/// The specs of one hub.
#[derive(Debug)]
pub struct SpecStore {
    db: LazyDb,
}

impl SpecStore {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            db: LazyDb::new(state_dir.join(SPECS_FILE), SCHEMA, migrate),
        }
    }

    fn with<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T>) -> Res<T> {
        self.db.with(f).map_err(SpecError::Store)
    }

    /// Run `f` in one transaction; a refusal it raises comes back as such.
    fn transaction<T>(&self, f: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<T>) -> Res<T> {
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

    /// The spec `session` is bound to (its newest), if any.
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

    /// One spec with its batches, questions, and latest draft.
    pub fn get(&self, id: &str) -> Res<SpecRecord> {
        self.with(|c| read_record(c, id))?
            .ok_or_else(|| SpecError::NotFound(format!("spec {id}")))
    }

    /// Every spec, newest first.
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

    /// Keep who posted the request that started spec session `session`,
    /// until its first `spec_ask` copies it onto the spec.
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

    /// `spec_ask` from `session` (its repo folder `folder`): a new spec on
    /// the first call, a new batch, or the open batch's questions updated
    /// in place (answering a discussion).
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
                    // A pick follows its option by label when the session
                    // reorders or adds options; it is cleared only when the
                    // picked option is gone.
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

    /// `spec_draft` from `session`: version N+1; `ready` unless a batch is
    /// open.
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
            tx.execute(
                "UPDATE specs SET size = ?2 WHERE id = ?1",
                params![spec.id, draft.size],
            )?;
            if !open {
                set_state(tx, &spec.id, SpecState::Ready)?;
                // The draft is ready: it gets one review, and every older
                // one is superseded by this very write.
                review::begin_in(tx, &spec.id, version, now)?;
            }
            Ok((read_spec(tx, &spec.id)?.expect("exists"), version))
        })
    }

    /// The operator's answer to `qid`: one in the open batch, or (editing)
    /// one already sent, while the spec is not approved.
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

    /// The operator's discussion message on `qid` (in the open batch);
    /// the spec and the question as they are now.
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

    /// Send the answers: the open batch's unanswered questions take their
    /// recommendation, the batch closes, state `writing`. With no batch
    /// open, the answers edited since their batch was sent (refused when
    /// none). The spec, the batch number (`None`: edits), and the
    /// questions to tell the session.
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

    /// The spec and its latest draft, when it may be approved: a draft and
    /// no open batch, not approved yet.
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
        if self.transaction(|tx| review::revising_in(tx, id, draft.version))? {
            return Err(SpecError::Invalid(review::revising_refusal(
                &record.spec.name,
                draft.version,
            )));
        }
        Ok((record, draft))
    }

    /// Mark `id` approved, exported to `path` with content hash `sha`,
    /// as exported from draft `version`; refused when a
    /// newer draft arrived meanwhile (the export is then stale).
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
            if review::revising_in(tx, id, version)? {
                return Err(invalid(review::revising_refusal(id, version)));
            }
            let changed = tx.execute(
                "UPDATE specs SET state = 'approved', approved_at = ?2, export_path = ?3, \
                 export_sha = ?4 WHERE id = ?1 AND state NOT IN ('approved', 'withdrawn')",
                params![id, now, path.to_string_lossy(), sha],
            )?;
            if changed == 0 {
                return Err(invalid(format!("spec {id} is approved already, or gone")));
            }
            Ok(read_spec(tx, id)?.expect("exists"))
        })
    }

    /// Bind `id` to `session` (a resumed session).
    pub fn rebind(&self, id: &str, session: &str) -> Res<Spec> {
        self.transaction(|tx| {
            tx.execute(
                "UPDATE specs SET session_id = ?2 WHERE id = ?1",
                params![id, session],
            )?;
            read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))
        })
    }

    /// Record that approved spec `id` landed at `at`, and what it took:
    /// agent sessions, wall minutes, and cost (from telemetry).
    pub fn landed(&self, id: &str, at: i64, sessions: i64, minutes: i64, cost_usd: f64) -> Res<()> {
        if sessions < 0 || minutes < 0 || !(cost_usd.is_finite() && cost_usd >= 0.0) {
            return Err(SpecError::Invalid(format!(
                "spec {id}: landing actuals must be 0 or more"
            )));
        }
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state != SpecState::Approved {
                return Err(invalid(format!(
                    "spec {} is not approved: only an approved spec lands",
                    spec.name
                )));
            }
            tx.execute(
                "UPDATE specs SET landed_at = ?2, actual_sessions = ?3, actual_minutes = ?4, \
                 actual_cost_usd = ?5 WHERE id = ?1",
                params![id, at, sessions, minutes, cost_usd],
            )?;
            Ok(())
        })
    }

    /// What landed specs of `size` actually took: how many landed, and
    /// their median once there are at least [`HISTORY_MIN`].
    pub fn history(&self, size: &str) -> Res<History> {
        let rows: Vec<(i64, i64, f64)> = self.with(|c| {
            c.prepare_cached(
                "SELECT actual_sessions, actual_minutes, actual_cost_usd FROM specs \
                 WHERE size = ?1 AND landed_at IS NOT NULL AND actual_sessions IS NOT NULL \
                 AND actual_minutes IS NOT NULL AND actual_cost_usd IS NOT NULL",
            )?
            .query_map(params![size], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
        })?;
        let median = (rows.len() >= HISTORY_MIN).then(|| {
            #[allow(clippy::cast_precision_loss)]
            let col = |f: fn(&(i64, i64, f64)) -> f64| median(rows.iter().map(f).collect());
            Median {
                sessions: col(|r| r.0 as f64),
                minutes: col(|r| r.1 as f64),
                cost_usd: col(|r| r.2),
            }
        });
        Ok(History {
            size: size.to_owned(),
            landed: rows.len(),
            median,
        })
    }
}

/// Landed specs of one size needed before their median is shown.
pub const HISTORY_MIN: usize = 3;

/// What landed specs of one size took (`GET /api/specs/{id}` `history`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct History {
    pub size: String,
    pub landed: usize,
    /// Present once `landed` >= [`HISTORY_MIN`].
    pub median: Option<Median>,
}

/// The median actuals of landed specs.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Median {
    pub sessions: f64,
    pub minutes: f64,
    pub cost_usd: f64,
}

/// The median of a non-empty list (the mean of the middle two when even).
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let n = values.len();
    if n % 2 == 1 {
        values[n / 2]
    } else {
        f64::midpoint(values[n / 2 - 1], values[n / 2])
    }
}

/// `text` on one line, `|` escaped (a table cell).
fn cell(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('|', "\\|")
}

/// The answers prompt for `name`: round `batch`, or (`None`) edits.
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
        "Next: ask follow-ups with spec_ask if the answers raise new ambiguity, else write the \
         spec with spec_draft.",
    );
    out
}

/// The discussion prompt for `qid`.
pub fn discussion_prompt(question: &Question, text: &str) -> String {
    format!(
        "Discussion on spec question {} ({}): {}\nReply by calling spec_ask with that question id \
         and a reply (change its options if the discussion warrants it). The other answers are \
         kept.",
        question.qid,
        question.theme,
        text.trim()
    )
}

/// How the spec session is told to work (`POST /api/specs`).
pub fn start_prompt(request: &str) -> String {
    format!(
        "You are the spec session for this request from the operator:\n\n{request}\n\n\
         Turn it into an approved spec through the hub's spec tools \
         (mcp__flywheel__spec_ask, mcp__flywheel__spec_draft). Read the code the request touches \
         first and settle everything the code can settle. Then ask the operator 1-5 questions the \
         code cannot settle with spec_ask (the first call also gives name, a kebab slug, and \
         request, the operator's words above): each with theme, text, why it matters, stakes \
         (high or low), 2-4 options (label, detail, and effect: what the operator will see under \
         that option), and the index of your recommended option. Give request exactly as \
         written above: add no requirement of your own to it. Ask whether before how: do not \
         ask how to do something the operator did not ask for. Always offer the simplest option \
         that meets the request, recommend it unless the request rules it out, and say in each \
         option's detail what it adds to build and maintain. End your turn after spec_ask; \
         the answers arrive as your next prompt. On answers, ask follow-ups with spec_ask if they \
         raise new ambiguity (at most 10 questions in all), else write the spec with spec_draft: \
         outcome, scope in and out, criteria (each with id, text, a check of kind command or \
         manual with how, visibility visible or held-out; held-out needs a command check), \
         decisions with their source, milestones (risk on any that spends money or touches \
         protected paths; parts a milestone splits into, each naming its criteria and, with 2+ \
         parts, its interfaces), mockup interactions (each mapped to a criterion or out), a limits \
         criterion on an L spec, size S, M, or L, and an estimate {{sessions, hours, cost_usd}}. \
         spec_draft's description gives the rules. Criteria state outcomes the operator can \
         see; a mechanism goes in a decision, never in a criterion. Give each criterion a command check wherever the \
         behaviour can be tested without a person, and keep manual checks for look and feel \
         only; a command check must fail before the work exists, so a test-name filter that \
         matches nothing is not a check. {COMMAND_CHECK_PROMPT} Before drafting, ask what happens when the feature \
         stalls, fails, or hits a limit, and cover each case that matters with a criterion or \
         name it out of scope. For any new tool a session can call, say in a decision which \
         existing policy and limits apply to it. The agents that build the \
         spec work with the operator: no criterion or decision defends against them. A \
         discussion on a question arrives as a prompt: \
         answer it with spec_ask on that question id and a reply. Never ask the operator in plain \
         text."
    )
}

/// Discussion messages per question carried into a resume prompt, newest kept.
const RESUME_MESSAGES: usize = 4;
/// Characters kept of each of them.
const RESUME_MESSAGE_CHARS: usize = 600;

/// What a command check is, told to the spec session at start and resume;
/// spec_draft refuses what does not parse as shell.
const COMMAND_CHECK_PROMPT: &str = "A command check is one shell command line whose exit status is \
     the result, with no words of explanation, no <placeholders>, and no text like \"exits 0 and \
     ...\" or \"Fails today ...\" (explanation goes in the criterion text). Good: `cargo test -p \
     app parse::`. Bad, and spec_draft refuses it (it does not parse as shell): `scripts/x.sh \
     --base b03b390d; exit 0 and output has a row. Fails today: no script (exit 127).` Bad, and \
     spec_draft does NOT catch it (it parses, but is prose; the draft reviewer reports it): \
     `scripts/x.sh; exit 0 and output has a row`. A check that needs several steps is a script \
     or test the work adds, called by one command.";

/// What the spec session is told once its spec is approved: its part is
/// over.
pub fn approved_prompt(name: &str, version: i64) -> String {
    format!(
        "From the flywheel hub: the operator approved spec {name} (draft v{version}). It is \
         locked and its build has started. Your part is done: ask the operator nothing more, \
         change nothing, and do not message its builders or reviewers. If you know of a problem \
         in the approved draft, say it once in your closing message. End your turn."
    )
}

/// What the spec session is told when the operator reopens its approved
/// spec: it writes a new draft; the export and tasks are rewritten when the
/// operator approves it.
pub fn reopen_prompt(name: &str, version: Option<i64>) -> String {
    let last = version.map_or_else(String::new, |v| format!(" Its last draft was v{v}."));
    format!(
        "From the flywheel hub: the operator reopened spec {name} before any builder started.{last} \
         Ask what they want changed with spec_ask if you need to, then record the revised spec \
         with spec_draft; nothing is built until they approve it again."
    )
}

/// What a new session for `record` is told: the request, every saved
/// answer and the latest discussion, the latest draft, and where it stands.
pub fn resume_prompt(record: &SpecRecord) -> String {
    let spec = &record.spec;
    let mut out = format!(
        "You are resuming the spec session for spec {} (the session before you ended). Use the \
         hub's spec tools (mcp__flywheel__spec_ask, mcp__flywheel__spec_draft) as it did; never \
         ask the operator in plain text.\n\nThe operator's request:\n\n{}\n",
        spec.name, spec.request
    );
    for batch in &record.batches {
        let _ = writeln!(
            out,
            "\nRound {}{}:",
            batch.batch,
            if batch.submitted_at.is_some() {
                ""
            } else {
                " (open: the operator has not sent it yet)"
            }
        );
        for q in record.questions.iter().filter(|q| q.batch == batch.batch) {
            let _ = writeln!(out, "- {} [{}]: {}", q.theme, q.qid, q.text);
            let options: Vec<String> = q
                .options
                .iter()
                .enumerate()
                .map(|(i, o)| {
                    format!(
                        "{i}. {}{}",
                        o.label,
                        if i == q.recommended {
                            " (recommended)"
                        } else {
                            ""
                        }
                    )
                })
                .collect();
            let _ = writeln!(out, "  options: {}", options.join("; "));
            match q.answer_words() {
                Some((text, by)) => {
                    let _ = writeln!(out, "  answer: {text} ({by})");
                }
                None => out.push_str("  answer: none yet\n"),
            }
            // Bounded: discussion is unbounded in the store, the prompt is not.
            let skip = q.messages.len().saturating_sub(RESUME_MESSAGES);
            if skip > 0 {
                let _ = writeln!(out, "  ({skip} earlier discussion messages omitted)");
            }
            for m in &q.messages[skip..] {
                let text: String = m.text.chars().take(RESUME_MESSAGE_CHARS).collect();
                let cut = if text.len() < m.text.len() {
                    " [cut]"
                } else {
                    ""
                };
                let _ = writeln!(out, "  {}: {text}{cut}", m.who);
            }
        }
    }
    match &record.draft {
        Some(draft) => {
            let _ = writeln!(
                out,
                "\nThe latest draft (version {}):\n{}",
                draft.version,
                serde_json::to_string(&draft.body).unwrap_or_default()
            );
        }
        None => out.push_str("\nNo draft yet.\n"),
    }
    let _ = write!(out, "\n{COMMAND_CHECK_PROMPT}\n\n");
    out.push_str(if record.open_batch().is_some() {
        "Where it stands: a batch of questions is open. Wait: end your turn now; the operator's \
         answers arrive as your next prompt (a discussion on a question also arrives as a prompt: \
         answer it with spec_ask on that question id and a reply)."
    } else if record.questions.is_empty() {
        "Where it stands: nothing asked yet. Read the code the request touches, then ask with \
         spec_ask or write the spec with spec_draft."
    } else {
        "Where it stands: every batch is answered. Read the code the request touches, then ask \
         follow-ups with spec_ask if the answers leave real ambiguity, else write (or revise) the \
         spec with spec_draft."
    });
    out
}

/// The approved spec as markdown (what the project specs dir keeps).
pub fn render_markdown(spec: &Spec, draft: &StoredDraft, approved_at: i64) -> String {
    let d = &draft.body;
    let date = chrono::DateTime::from_timestamp_millis(approved_at)
        .map(|t| t.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let mut out = format!("# {}\n\n", d.name.trim());
    let _ = writeln!(
        out,
        "Approved {date} by the operator in the hub (spec {}, draft v{}). Size {}.\n",
        spec.id, draft.version, d.size
    );
    let _ = writeln!(out, "## Request\n\n{}\n", spec.request.trim());
    let _ = writeln!(out, "## Outcome\n\n{}\n", d.outcome.trim());
    if let Some(background) = d.background.as_deref().filter(|b| !b.trim().is_empty()) {
        let _ = writeln!(out, "## Background\n\n{}\n", background.trim());
    }
    if !d.scope_in.is_empty() || !d.scope_out.is_empty() {
        out.push_str("## Scope\n\n");
        let join = |v: &[String]| {
            v.iter()
                .map(|s| s.trim().to_owned())
                .collect::<Vec<_>>()
                .join("; ")
        };
        let _ = writeln!(out, "In: {}.", join(&d.scope_in));
        let _ = writeln!(out, "Out: {}.\n", join(&d.scope_out));
    }
    out.push_str("## Done when\n\n| id | M | criterion | check | vis |\n|----|---|-----------|-------|-----|\n");
    for c in &d.criteria {
        let check = c
            .check
            .as_ref()
            .map(|k| format!("{}: {}", k.kind, k.how))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} |",
            cell(&c.id),
            cell(c.milestone.as_deref().unwrap_or("")),
            cell(&if c.limits {
                format!("{} (limits)", c.text.trim())
            } else {
                c.text.clone()
            }),
            cell(&check),
            cell(&c.visibility)
        );
    }
    if !d.decisions.is_empty() {
        out.push_str("\n## Decisions\n\n| decision | source |\n|----------|--------|\n");
        for x in &d.decisions {
            let _ = writeln!(out, "| {} | {} |", cell(&x.text), cell(&x.source));
        }
    }
    if !d.milestones.is_empty() {
        out.push_str(
            "\n## Milestones\n\n| milestone | delivers | risk |\n|-----------|----------|------|\n",
        );
        for m in &d.milestones {
            let _ = writeln!(
                out,
                "| {} | {} | {} |",
                cell(&m.name),
                cell(&m.what),
                cell(m.risk.as_deref().unwrap_or("none"))
            );
        }
        for m in d.milestones.iter().filter(|m| !m.parts.is_empty()) {
            let _ = write!(
                out,
                "\n### Parts of {}\n\n| part | builds | criteria | provides | uses |\n\
                 |------|--------|----------|----------|------|\n",
                m.name.trim()
            );
            for p in &m.parts {
                let i = p.interfaces.clone().unwrap_or_default();
                let _ = writeln!(
                    out,
                    "| {} | {} | {} | {} | {} |",
                    cell(&p.name),
                    cell(&p.what),
                    cell(&p.criteria.join(", ")),
                    cell(&i.provides.join("; ")),
                    cell(&i.uses.join("; "))
                );
            }
        }
    }
    if d.mockup.is_some() || !d.interactions.is_empty() {
        out.push_str("\n## Mockup\n\n");
        if let Some(mockup) = d.mockup.as_deref() {
            let _ = writeln!(out, "{}\n", mockup.trim());
        }
        out.push_str("| interaction | criterion |\n|-------------|-----------|\n");
        for x in &d.interactions {
            let _ = writeln!(out, "| {} | {} |", cell(&x.what), cell(&x.criterion));
        }
    }
    if let Some(estimate) = d.estimate.as_ref() {
        let estimate = estimate.to_string();
        if !estimate.is_empty() {
            let _ = writeln!(out, "\nEstimate: {estimate}");
        }
    }
    out
}

/// A list row (`GET /api/specs`).
pub fn summary(record: &SpecRecord) -> Value {
    json!({
        "id": record.spec.id,
        "name": record.spec.name,
        "state": record.spec.state,
        "size": record.spec.size,
        "folder": record.spec.folder,
        "session": record.spec.session_id,
        "open": record.open_unanswered(),
        "updated": record.updated(),
        "built": record.spec.landed_at.is_some(),
    })
}

#[cfg(test)]
mod tests;
