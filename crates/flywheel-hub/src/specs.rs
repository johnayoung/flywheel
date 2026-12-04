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

/// The spec store's file in the state dir.
pub const SPECS_FILE: &str = "specs.db";
const SCHEMA: i64 = 3;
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
    if from < 3 {
        conn.execute_batch(V3_DDL)?;
    }
    Ok(())
}

/// Schema 3: the build seams (see [`build`]): builder and checks-writer
/// sessions, accepted held-out checks (never their source: that lives in
/// the project's verification dir), and the details builders are told.
const V3_DDL: &str = "CREATE TABLE IF NOT EXISTS spec_builders (
                 spec_id    TEXT NOT NULL,
                 milestone  TEXT NOT NULL,
                 part       TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 branch     TEXT NOT NULL,
                 started_at INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, milestone, part, session_id)
             );
             CREATE INDEX IF NOT EXISTS spec_builders_session ON spec_builders (session_id);
             CREATE TABLE IF NOT EXISTS spec_writers (
                 spec_id    TEXT NOT NULL,
                 milestone  TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 started_at INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, milestone, session_id)
             );
             CREATE INDEX IF NOT EXISTS spec_writers_session ON spec_writers (session_id);
             CREATE TABLE IF NOT EXISTS spec_checks (
                 spec_id       TEXT NOT NULL,
                 milestone     TEXT NOT NULL,
                 criterion     TEXT NOT NULL,
                 name          TEXT NOT NULL,
                 path          TEXT NOT NULL,
                 sha           TEXT NOT NULL,
                 bindings_json TEXT NOT NULL,
                 fixtures_json TEXT NOT NULL,
                 accepted_at   INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, milestone, name)
             );
             CREATE TABLE IF NOT EXISTS spec_details (
                 spec_id   TEXT NOT NULL,
                 milestone TEXT NOT NULL,
                 seq       INTEGER NOT NULL,
                 kind      TEXT NOT NULL CHECK (kind IN ('binding', 'fixture')),
                 text      TEXT NOT NULL,
                 PRIMARY KEY (spec_id, milestone, seq)
             );
             CREATE TABLE IF NOT EXISTS spec_bases (
                 spec_id     TEXT NOT NULL,
                 milestone   TEXT NOT NULL,
                 sha         TEXT NOT NULL,
                 recorded_at INTEGER NOT NULL,
                 PRIMARY KEY (spec_id, milestone)
             );";

/// Where a spec is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpecState {
    Asking,
    Writing,
    Ready,
    Approved,
}

impl SpecState {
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

/// One spec's row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
                            approved_at, export_path, export_sha";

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
                Some(spec) if spec.state == SpecState::Approved => {
                    return Err(invalid(format!(
                        "spec {} is approved: nothing more is asked for it",
                        spec.name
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
                         created_at) VALUES (?1, ?2, ?3, ?4, ?5, 'asking', ?6)",
                        params![id, name, request, folder.to_string_lossy(), session, now],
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
            if spec.state == SpecState::Approved {
                return Err(invalid(format!(
                    "spec {} is approved: it takes no new draft (a new spec supersedes it)",
                    spec.name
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
            }
            Ok((read_spec(tx, &spec.id)?.expect("exists"), version))
        })
    }

    /// The operator's answer to `qid`: one in the open batch, or (editing)
    /// one already sent, while the spec is not approved.
    pub fn answer(&self, id: &str, qid: &str, answer: &Answer, now: i64) -> Res<()> {
        self.transaction(|tx| {
            let spec = read_spec(tx, id)?.ok_or_else(|| not_found(format!("spec {id}")))?;
            if spec.state == SpecState::Approved {
                return Err(invalid(format!("spec {} is approved", spec.name)));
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
            if spec.state == SpecState::Approved {
                return Err(invalid(format!("spec {} is approved", spec.name)));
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
            if record.spec.state == SpecState::Approved {
                return Err(invalid(format!("spec {} is approved", record.spec.name)));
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
        if record.spec.state == SpecState::Approved {
            return Err(SpecError::Invalid(format!(
                "spec {} is approved already",
                record.spec.name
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
            let changed = tx.execute(
                "UPDATE specs SET state = 'approved', approved_at = ?2, export_path = ?3, \
                 export_sha = ?4 WHERE id = ?1 AND state != 'approved'",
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

    /// The base commit of `id`'s `milestone`: the one recorded when its
    /// first writer or builder started, else `head`, recorded now. Checks
    /// are proven on it and builders cut from it, whatever the spec's
    /// folder has checked out later.
    pub fn milestone_base(&self, id: &str, milestone: &str, head: &str, now: i64) -> Res<String> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO spec_bases (spec_id, milestone, sha, recorded_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, milestone, head, now],
            )?;
            c.query_row(
                "SELECT sha FROM spec_bases WHERE spec_id = ?1 AND milestone = ?2",
                params![id, milestone],
                |r| r.get(0),
            )
        })
    }

    /// The recorded base commit of `id`'s `milestone`, if one started.
    pub fn recorded_base(&self, id: &str, milestone: &str) -> Res<Option<String>> {
        self.with(|c| {
            c.query_row(
                "SELECT sha FROM spec_bases WHERE spec_id = ?1 AND milestone = ?2",
                params![id, milestone],
                |r| r.get(0),
            )
            .optional()
        })
    }

    /// Record `session` as the checks writer of `id`'s `milestone`.
    pub fn add_writer(&self, id: &str, milestone: &str, session: &str, now: i64) -> Res<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO spec_writers (spec_id, milestone, session_id, started_at) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, milestone, session, now],
            )
            .map(drop)
        })
    }

    /// The `(spec, milestone)` pairs `session` writes checks for.
    pub fn writer_of(&self, session: &str) -> Res<Vec<(String, String)>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT spec_id, milestone FROM spec_writers WHERE session_id = ?1 \
                 ORDER BY started_at",
            )?
            .query_map(params![session], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
        })
    }

    /// Every checks-writer session of `id`, oldest first.
    pub fn writers(&self, id: &str) -> Res<Vec<String>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT DISTINCT session_id FROM spec_writers WHERE spec_id = ?1 \
                 ORDER BY started_at",
            )?
            .query_map(params![id], |r| r.get(0))?
            .collect()
        })
    }

    /// Record `session` as the builder of `id`'s `milestone` part `part`,
    /// on `branch`.
    pub fn add_builder(&self, builder: &build::Builder) -> Res<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO spec_builders \
                 (spec_id, milestone, part, session_id, branch, started_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    builder.spec_id,
                    builder.milestone,
                    builder.part,
                    builder.session_id,
                    builder.branch,
                    builder.started_at
                ],
            )
            .map(drop)
        })
    }

    /// The builder row of `session`, if it builds a part of a spec.
    pub fn builder_of(&self, session: &str) -> Res<Option<build::Builder>> {
        self.with(|c| {
            c.query_row(
                "SELECT spec_id, milestone, part, session_id, branch, started_at \
                 FROM spec_builders WHERE session_id = ?1 ORDER BY started_at DESC LIMIT 1",
                params![session],
                |r| {
                    Ok(build::Builder {
                        spec_id: r.get(0)?,
                        milestone: r.get(1)?,
                        part: r.get(2)?,
                        session_id: r.get(3)?,
                        branch: r.get(4)?,
                        started_at: r.get(5)?,
                    })
                },
            )
            .optional()
        })
    }

    /// The accepted checks of `id`'s `milestone` (where they live and
    /// what they bind to; never their source), oldest first.
    pub fn checks(&self, id: &str, milestone: &str) -> Res<Vec<build::AcceptedCheck>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT spec_id, milestone, criterion, name, path, sha, bindings_json, \
                 fixtures_json, accepted_at FROM spec_checks \
                 WHERE spec_id = ?1 AND milestone = ?2 ORDER BY accepted_at, rowid",
            )?
            .query_map(params![id, milestone], |r| {
                let list = |raw: String| serde_json::from_str(&raw).unwrap_or_default();
                Ok(build::AcceptedCheck {
                    spec_id: r.get(0)?,
                    milestone: r.get(1)?,
                    criterion: r.get(2)?,
                    name: r.get(3)?,
                    path: PathBuf::from(r.get::<_, String>(4)?),
                    sha: r.get(5)?,
                    bindings: list(r.get(6)?),
                    fixtures: list(r.get(7)?),
                    accepted_at: r.get(8)?,
                })
            })?
            .collect()
        })
    }

    /// Keep an accepted check and the details builders are told because
    /// of it (each new one once, in order); refused when `check.name` is
    /// already accepted for its milestone.
    pub fn accept_check(&self, check: &build::AcceptedCheck, details: &[build::Detail]) -> Res<()> {
        let list = |items: &[String]| serde_json::to_string(items).unwrap_or_else(|_| "[]".into());
        self.transaction(|tx| {
            let taken: Option<i64> = tx
                .query_row(
                    "SELECT 1 FROM spec_checks WHERE spec_id = ?1 AND milestone = ?2 AND name = ?3",
                    params![check.spec_id, check.milestone, check.name],
                    |r| r.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(invalid(format!(
                    "check {} is already accepted for {}",
                    check.name, check.milestone
                )));
            }
            tx.execute(
                "INSERT INTO spec_checks (spec_id, milestone, criterion, name, path, sha, \
                 bindings_json, fixtures_json, accepted_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    check.spec_id,
                    check.milestone,
                    check.criterion,
                    check.name,
                    check.path.to_string_lossy(),
                    check.sha,
                    list(&check.bindings),
                    list(&check.fixtures),
                    check.accepted_at
                ],
            )?;
            for detail in details {
                let known: Option<i64> = tx
                    .query_row(
                        "SELECT 1 FROM spec_details WHERE spec_id = ?1 AND milestone = ?2 \
                         AND kind = ?3 AND text = ?4",
                        params![
                            check.spec_id,
                            check.milestone,
                            detail.kind.as_str(),
                            detail.text
                        ],
                        |r| r.get(0),
                    )
                    .optional()?;
                if known.is_some() {
                    continue;
                }
                tx.execute(
                    "INSERT INTO spec_details (spec_id, milestone, seq, kind, text) \
                     SELECT ?1, ?2, COALESCE(MAX(seq), 0) + 1, ?3, ?4 FROM spec_details \
                     WHERE spec_id = ?1 AND milestone = ?2",
                    params![
                        check.spec_id,
                        check.milestone,
                        detail.kind.as_str(),
                        detail.text
                    ],
                )?;
            }
            Ok(())
        })
    }

    /// The details builders of `id`'s `milestone` are told, in order.
    pub fn details(&self, id: &str, milestone: &str) -> Res<Vec<build::Detail>> {
        self.with(|c| {
            c.prepare_cached(
                "SELECT kind, text FROM spec_details WHERE spec_id = ?1 AND milestone = ?2 \
                 ORDER BY seq",
            )?
            .query_map(params![id, milestone], |r| {
                let kind: String = r.get(0)?;
                Ok(build::Detail {
                    kind: if kind == "fixture" {
                        build::DetailKind::Fixture
                    } else {
                        build::DetailKind::Binding
                    },
                    text: r.get(1)?,
                })
            })?
            .collect()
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
         that option), and the index of your recommended option. End your turn after spec_ask; \
         the answers arrive as your next prompt. On answers, ask follow-ups with spec_ask if they \
         raise new ambiguity (at most 10 questions in all), else write the spec with spec_draft: \
         outcome, scope in and out, criteria (each with id, text, a check of kind command or \
         manual with how, visibility visible or held-out; held-out needs a command check), \
         decisions with their source, milestones (risk on any that spends money or touches \
         protected paths; parts a milestone splits into, each naming its criteria and, with 2+ \
         parts, its interfaces), mockup interactions (each mapped to a criterion or out), a limits \
         criterion on an L spec, size S, M, or L, and an estimate {{sessions, hours, cost_usd}}. \
         spec_draft's description gives the rules. A discussion on a question arrives as a prompt: \
         answer it with spec_ask on that question id and a reply. Never ask the operator in plain \
         text."
    )
}

/// Discussion messages per question carried into a resume prompt, newest kept.
const RESUME_MESSAGES: usize = 4;
/// Characters kept of each of them.
const RESUME_MESSAGE_CHARS: usize = 600;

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
    out.push('\n');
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
    })
}

pub mod build;

#[cfg(test)]
mod tests;
