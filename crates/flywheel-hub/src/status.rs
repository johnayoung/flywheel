use crate::auth::Token;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[cfg(unix)]
#[path = "handoff/status_side.rs"]
pub(crate) mod handoff;

pub const MAX_DETAIL_CHARS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Working,
    Blocked,
    Done,
    Idle,
    Unknown,
}

impl AgentStatus {
    pub fn urgency(self) -> u8 {
        match self {
            Self::Blocked => 4,
            Self::Working => 3,
            Self::Done => 2,
            Self::Idle => 1,
            Self::Unknown => 0,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Blocked,
    Asking,
    Compacting,
    Working,
    Failed,
    Background,
    Done,
    Idle,
    Unknown,
}

impl State {
    pub fn coarse(self) -> AgentStatus {
        match self {
            Self::Blocked => AgentStatus::Blocked,
            Self::Compacting | Self::Working | Self::Background => AgentStatus::Working,
            Self::Asking | Self::Failed | Self::Done => AgentStatus::Done,
            Self::Idle => AgentStatus::Idle,
            Self::Unknown => AgentStatus::Unknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Asking => "asking",
            Self::Compacting => "compacting",
            Self::Working => "working",
            Self::Failed => "failed",
            Self::Background => "background",
            Self::Done => "done",
            Self::Idle => "idle",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refinement {
    pub status: &'static str,
}

pub(crate) type StatusUpdates = HashMap<String, (StatusView, String, Option<AgentStatus>)>;

pub type Refinements = HashMap<String, Refinement>;

pub fn shown_state(status: AgentStatus, screen: bool, telemetry: Option<Refinement>) -> State {
    let refined = telemetry.map(|t| t.status);
    match (status, refined) {
        (AgentStatus::Unknown, _) => State::Unknown,
        (AgentStatus::Blocked, _) => State::Blocked,
        (AgentStatus::Working, Some("compacting")) => State::Compacting,
        (AgentStatus::Working, _) => State::Working,
        (_, Some("compacting")) => State::Compacting,
        (_, Some("asking")) => State::Asking,
        (_, Some("background")) if !screen => State::Background,
        (AgentStatus::Done, Some("failed")) => State::Failed,
        (AgentStatus::Done, _) => State::Done,
        _ => State::Idle,
    }
}

const MOVING: [&str; 5] = ["working", "compacting", "background", "blocked", "asking"];

pub fn hold_for_children(
    refine: &mut Refinements,
    parents: &[(String, String)],
    board: impl Fn(&str) -> Option<AgentStatus>,
) {
    let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
    for (child, parent) in parents {
        if child != parent {
            children
                .entry(parent.as_str())
                .or_default()
                .push(child.as_str());
        }
    }
    let mut memo: HashMap<String, bool> = HashMap::new();
    let mut held = Vec::new();
    for (id, r) in refine.iter() {
        if r.status != "done" {
            continue;
        }
        let waiting = children.get(id.as_str()).is_some_and(|kids| {
            kids.iter().any(|kid| {
                moves(
                    kid,
                    &children,
                    refine,
                    &board,
                    &mut memo,
                    &mut HashSet::new(),
                )
            })
        });
        if waiting {
            held.push(id.clone());
        }
    }
    for id in held {
        if let Some(r) = refine.get_mut(&id) {
            r.status = "background";
        }
    }
}

fn moves(
    id: &str,
    children: &HashMap<&str, Vec<&str>>,
    refine: &Refinements,
    board: &impl Fn(&str) -> Option<AgentStatus>,
    memo: &mut HashMap<String, bool>,
    path: &mut HashSet<String>,
) -> bool {
    if let Some(known) = memo.get(id) {
        return *known;
    }
    if !path.insert(id.to_owned()) {
        return false;
    }
    let own = matches!(board(id), Some(AgentStatus::Working | AgentStatus::Blocked))
        || refine.get(id).is_some_and(|r| MOVING.contains(&r.status));
    let moving = own
        || children.get(id).is_some_and(|kids| {
            kids.iter()
                .any(|kid| moves(kid, children, refine, board, memo, path))
        });
    path.remove(id);
    memo.insert(id.to_owned(), moving);
    moving
}

pub fn rollup(statuses: impl IntoIterator<Item = AgentStatus>) -> Option<AgentStatus> {
    statuses.into_iter().max_by_key(|s| s.urgency())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Graded {
    pub sessions: HashSet<String>,
    pub fanouts: HashMap<String, usize>,
}

impl Graded {
    fn rolled(&self, session_id: &str, status: AgentStatus) -> AgentStatus {
        if status == AgentStatus::Done && self.sessions.contains(session_id) {
            AgentStatus::Idle
        } else {
            status
        }
    }

    fn fanouts_in(&self, workspace_id: &str) -> Option<AgentStatus> {
        (self.fanouts.get(workspace_id).copied().unwrap_or(0) > 0).then_some(AgentStatus::Done)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Ready,
    Working,
    Blocked,
    AwaitingInput,
    Done,
    Ended,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StatusSource {
    #[default]
    None,
    Hook {
        agent: String,
        event: String,
    },
    Manifest {
        file: String,
        rule: String,
    },
    Heuristic {
        reason: String,
    },
    Hub {
        reason: String,
    },
}

impl StatusSource {
    pub fn label(&self) -> String {
        match self {
            Self::None => "none".into(),
            Self::Hook { .. } => "hook".into(),
            Self::Manifest { file, rule } => format!("manifest:{file}#{rule}"),
            Self::Heuristic { .. } => "heuristic".into(),
            Self::Hub { .. } => "hub".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Raw {
    status: AgentStatus,
    heuristic: bool,
}

fn transition(raw: Raw, signal: Signal) -> Option<Raw> {
    let reported = |status| {
        Some(Raw {
            status,
            heuristic: false,
        })
    };
    let next = match signal {
        Signal::Ready => reported(AgentStatus::Idle),
        Signal::Working => reported(AgentStatus::Working),
        Signal::Blocked => reported(AgentStatus::Blocked),
        Signal::AwaitingInput if raw.status == AgentStatus::Working => reported(AgentStatus::Idle),
        Signal::AwaitingInput => None,
        Signal::Done => reported(AgentStatus::Done),
        Signal::Ended => reported(AgentStatus::Unknown),
    };
    next.filter(|n| *n != raw)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StatusView {
    pub status: AgentStatus,
    pub state: State,
    #[serde(skip)]
    pub screen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub since: DateTime<Utc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Question {
    pub question: String,
    pub options: Vec<Choice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

const MAX_QUESTIONS: usize = 4;
const MAX_CHOICES: usize = 8;

pub fn questions_of(tool_input: &serde_json::Value) -> Vec<Question> {
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(serde_json::Value::as_str)
            .map(bounded_detail)
            .unwrap_or_default()
    };
    tool_input
        .get("questions")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_QUESTIONS)
        .filter_map(|q| {
            let options: Vec<Choice> = q
                .get("options")?
                .as_array()?
                .iter()
                .take(MAX_CHOICES)
                .map(|o| Choice {
                    label: text(o, "label"),
                    description: text(o, "description"),
                })
                .filter(|c| !c.label.is_empty())
                .collect();
            let question = text(q, "question");
            (!question.is_empty() && !options.is_empty()).then_some(Question { question, options })
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
pub enum Audience<'a> {
    Client(&'a str),
    Anyone,
}

#[derive(Debug, Clone)]
pub struct SpawnKey {
    pub secret: Token,
    pub generation: u64,
}

#[derive(Debug)]
struct Entry {
    workspace_id: String,
    raw: Raw,
    detail: Option<String>,
    since: DateTime<Utc>,
    seen_by: HashSet<String>,
    key: SpawnKey,
    changes: u64,
    source: StatusSource,
    questions: Vec<Question>,
}

impl Entry {
    fn view(&self, audience: Audience<'_>, refine: Option<Refinement>) -> StatusView {
        let seen = match audience {
            Audience::Client(client) => self.seen_by.contains(client),
            Audience::Anyone => !self.seen_by.is_empty(),
        };
        let status = match self.raw.status {
            AgentStatus::Done if seen => AgentStatus::Idle,
            other => other,
        };
        StatusView {
            status,
            state: shown_state(status, self.raw.heuristic, refine),
            screen: self.raw.heuristic,
            detail: self.detail.clone(),
            since: self.since,
            questions: self.questions.clone(),
        }
    }
}

#[derive(Debug)]
struct Viewer {
    client: String,
    sessions: Vec<String>,
}

pub const MAX_VIEWED: usize = 32;

#[derive(Debug, Default)]
pub struct StatusBoard {
    entries: HashMap<String, Entry>,
    viewers: HashMap<u64, Viewer>,
    next_viewer: u64,
    next_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alert {
    pub status: AgentStatus,
    pub detail: Option<String>,
    pub spell: u64,
    pub watched: bool,
    pub seen: bool,
    pub held: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub sessions: BTreeMap<String, StatusView>,
    pub workspaces: BTreeMap<String, AgentStatus>,
    pub graded: BTreeSet<String>,
    pub fanouts: BTreeMap<String, usize>,
}

impl StatusBoard {
    pub fn track(&mut self, session_id: &str, workspace_id: &str) -> Result<SpawnKey, String> {
        let secret = Token::generate().map_err(|e| e.to_string())?;
        self.next_generation += 1;
        let key = SpawnKey {
            secret,
            generation: self.next_generation,
        };
        self.entries.insert(
            session_id.to_owned(),
            Entry {
                workspace_id: workspace_id.to_owned(),
                raw: Raw {
                    status: AgentStatus::Unknown,
                    heuristic: false,
                },
                detail: None,
                since: Utc::now(),
                seen_by: HashSet::new(),
                key: key.clone(),
                changes: 0,
                source: StatusSource::None,
                questions: Vec::new(),
            },
        );
        Ok(key)
    }

    pub fn tracked(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    pub fn untrack(&mut self, session_id: &str) {
        self.entries.remove(session_id);
        for viewer in self.viewers.values_mut() {
            viewer.sessions.retain(|s| s != session_id);
        }
    }

    pub fn authenticate(&self, session_id: &str, secret: &str) -> Option<u64> {
        let entry = self.entries.get(session_id)?;
        entry
            .key
            .secret
            .matches(secret)
            .then_some(entry.key.generation)
    }

    #[cfg(test)]
    pub(crate) fn apply(
        &mut self,
        session_id: &str,
        generation: u64,
        signal: Signal,
        detail: Option<&str>,
    ) -> bool {
        self.apply_report(session_id, generation, signal, detail, StatusSource::None)
    }

    pub fn apply_report(
        &mut self,
        session_id: &str,
        generation: u64,
        signal: Signal,
        detail: Option<&str>,
        source: StatusSource,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(session_id) else {
            return false;
        };
        if entry.key.generation != generation {
            return false;
        }
        let Some(next) = transition(entry.raw, signal) else {
            return false;
        };
        entry.raw = next;
        entry.changes += 1;
        entry.since = Utc::now();
        entry.source = source;
        entry.detail = match next.status {
            AgentStatus::Blocked => detail.map(bounded_detail),
            _ => None,
        };
        if next.status != AgentStatus::Blocked {
            entry.questions.clear();
        }
        if next.status == AgentStatus::Done {
            entry.seen_by = self
                .viewers
                .values()
                .filter(|v| v.sessions.iter().any(|s| s == session_id))
                .map(|v| v.client.clone())
                .collect();
        }
        true
    }

    pub fn apply_screen(
        &mut self,
        session_id: &str,
        generation: u64,
        spell: u64,
        status: AgentStatus,
        detail: Option<&str>,
        source: StatusSource,
    ) -> bool {
        let Some(entry) = self.entries.get_mut(session_id) else {
            return false;
        };
        if entry.key.generation != generation
            || entry.changes != spell
            || entry.raw.status == status
            || status == AgentStatus::Done
        {
            return false;
        }
        entry.raw = Raw {
            status,
            heuristic: true,
        };
        entry.changes += 1;
        entry.since = Utc::now();
        entry.source = source;
        entry.detail = match status {
            AgentStatus::Blocked => detail.map(bounded_detail),
            _ => None,
        };
        if status != AgentStatus::Blocked {
            entry.questions.clear();
        }
        true
    }

    pub fn note_questions(
        &mut self,
        session_id: &str,
        generation: u64,
        questions: Vec<Question>,
    ) -> bool {
        match self.entries.get_mut(session_id) {
            Some(entry) if entry.key.generation == generation && entry.questions != questions => {
                entry.questions = questions;
                true
            }
            _ => false,
        }
    }

    pub fn source(&self, session_id: &str) -> Option<&StatusSource> {
        self.entries.get(session_id).map(|e| &e.source)
    }

    pub fn connect(&mut self, client: &str) -> u64 {
        self.next_viewer += 1;
        self.viewers.insert(
            self.next_viewer,
            Viewer {
                client: client.to_owned(),
                sessions: Vec::new(),
            },
        );
        self.next_viewer
    }

    pub fn viewer_count(&self) -> usize {
        self.viewers.len()
    }

    pub fn disconnect(&mut self, viewer: u64) -> Vec<String> {
        let Some(left) = self.viewers.remove(&viewer) else {
            return Vec::new();
        };
        left.sessions
            .into_iter()
            .filter(|s| !self.is_watched(s))
            .collect()
    }

    pub fn viewing(&self, viewer: u64) -> &[String] {
        self.viewers
            .get(&viewer)
            .map(|v| v.sessions.as_slice())
            .unwrap_or(&[])
    }

    pub fn is_watched(&self, session_id: &str) -> bool {
        self.viewers
            .values()
            .any(|v| v.sessions.iter().any(|s| s == session_id))
    }

    #[cfg(test)]
    fn view(&mut self, viewer: u64, session_id: Option<&str>) -> bool {
        !self.view_many(viewer, session_id.as_slice()).is_empty()
    }

    pub fn view_many(&mut self, viewer: u64, session_ids: &[&str]) -> Vec<String> {
        let Some(v) = self.viewers.get_mut(&viewer) else {
            return Vec::new();
        };
        let mut sessions: Vec<String> = Vec::new();
        for id in session_ids {
            if sessions.len() >= MAX_VIEWED {
                break;
            }
            if self.entries.contains_key(*id) && !sessions.iter().any(|s| s == id) {
                sessions.push((*id).to_owned());
            }
        }
        v.sessions = sessions.clone();
        let client = v.client.clone();
        sessions
            .into_iter()
            .filter(|id| match self.entries.get_mut(id) {
                Some(entry) if entry.raw.status == AgentStatus::Done => {
                    entry.seen_by.insert(client.clone())
                }
                _ => false,
            })
            .collect()
    }

    pub(crate) fn generation(&self, session_id: &str) -> Option<u64> {
        self.entries.get(session_id).map(|e| e.key.generation)
    }

    pub fn raw_status(
        &self,
        session_id: &str,
        generation: u64,
    ) -> Option<(AgentStatus, u64, bool)> {
        self.entries
            .get(session_id)
            .filter(|e| e.key.generation == generation)
            .map(|e| (e.raw.status, e.changes, !e.raw.heuristic))
    }

    pub fn alert(&self, session_id: &str) -> Option<Alert> {
        let entry = self.entries.get(session_id)?;
        Some(Alert {
            status: entry.raw.status,
            detail: entry.detail.clone(),
            spell: entry.changes,
            watched: self.is_watched(session_id),
            seen: entry.raw.status == AgentStatus::Done && !entry.seen_by.is_empty(),
            held: false,
        })
    }

    pub fn status(
        &self,
        session_id: &str,
        audience: Audience<'_>,
        refine: Option<Refinement>,
    ) -> Option<StatusView> {
        self.entries
            .get(session_id)
            .map(|e| e.view(audience, refine))
    }

    pub fn workspace_of(&self, session_id: &str) -> Option<&str> {
        self.entries
            .get(session_id)
            .map(|e| e.workspace_id.as_str())
    }

    pub fn workspace_status(
        &self,
        workspace_id: &str,
        audience: Audience<'_>,
        graded: &Graded,
        refine: &Refinements,
    ) -> Option<AgentStatus> {
        rollup(
            self.entries
                .iter()
                .filter(|(_, e)| e.workspace_id == workspace_id)
                .map(|(id, e)| {
                    let shown = e.view(audience, refine.get(id).copied()).state;
                    graded.rolled(id, shown.coarse())
                })
                .chain(graded.fanouts_in(workspace_id)),
        )
    }

    pub fn snapshot(
        &self,
        audience: Audience<'_>,
        graded: &Graded,
        refine: &Refinements,
    ) -> Snapshot {
        let mut snapshot = Snapshot {
            graded: graded.sessions.iter().cloned().collect(),
            fanouts: graded
                .fanouts
                .iter()
                .filter(|(_, n)| **n > 0)
                .map(|(w, n)| (w.clone(), *n))
                .collect(),
            ..Snapshot::default()
        };
        for workspace in snapshot.fanouts.keys() {
            snapshot
                .workspaces
                .insert(workspace.clone(), AgentStatus::Done);
        }
        for (id, entry) in &self.entries {
            let view = entry.view(audience, refine.get(id).copied());
            let status = graded.rolled(id, view.state.coarse());
            let rolled = snapshot
                .workspaces
                .entry(entry.workspace_id.clone())
                .or_insert(status);
            if status.urgency() > rolled.urgency() {
                *rolled = status;
            }
            snapshot.sessions.insert(id.clone(), view);
        }
        snapshot
    }
}

fn bounded_detail(raw: &str) -> String {
    let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_DETAIL_CHARS {
        return flat;
    }
    let mut out: String = flat.chars().take(MAX_DETAIL_CHARS - 1).collect();
    out.push('\u{2026}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refined(pairs: &[(&str, &'static str)]) -> Refinements {
        pairs
            .iter()
            .map(|(id, status)| ((*id).to_owned(), Refinement { status }))
            .collect()
    }

    fn tree(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(c, p)| ((*c).to_owned(), (*p).to_owned()))
            .collect()
    }

    #[test]
    fn a_lead_waiting_on_a_moving_child_is_held_not_done() {
        let parents = tree(&[("kid", "lead")]);
        let mut refine = refined(&[("lead", "done"), ("kid", "working")]);
        hold_for_children(&mut refine, &parents, |_| None);
        assert_eq!(refine["lead"].status, "background");
        let mut refine = refined(&[("lead", "done")]);
        hold_for_children(&mut refine, &parents, |id| {
            (id == "kid").then_some(AgentStatus::Blocked)
        });
        assert_eq!(refine["lead"].status, "background");
        let mut refine = refined(&[("lead", "done"), ("kid", "asking")]);
        hold_for_children(&mut refine, &parents, |_| None);
        assert_eq!(refine["lead"].status, "background");
    }

    #[test]
    fn a_lead_whose_children_rest_is_done() {
        let parents = tree(&[("a", "lead"), ("b", "lead")]);
        let mut refine = refined(&[("lead", "done"), ("a", "done"), ("b", "idle")]);
        hold_for_children(&mut refine, &parents, |id| {
            (id == "a").then_some(AgentStatus::Done)
        });
        assert_eq!(refine["lead"].status, "done");
    }

    #[test]
    fn only_a_done_refinement_is_held_and_grandchildren_count() {
        let parents = tree(&[("mid", "top"), ("leaf", "mid"), ("kid", "asker")]);
        let mut refine = refined(&[
            ("top", "done"),
            ("mid", "done"),
            ("leaf", "working"),
            ("asker", "asking"),
            ("kid", "working"),
        ]);
        hold_for_children(&mut refine, &parents, |_| None);
        assert_eq!(refine["top"].status, "background");
        assert_eq!(refine["mid"].status, "background");
        assert_eq!(refine["asker"].status, "asking");
    }

    #[test]
    fn a_parent_loop_does_not_hold_or_hang() {
        let parents = tree(&[("a", "b"), ("b", "a"), ("s", "s")]);
        let mut refine = refined(&[("a", "done"), ("b", "done"), ("s", "done")]);
        hold_for_children(&mut refine, &parents, |_| None);
        assert_eq!(refine["a"].status, "done");
        assert_eq!(refine["b"].status, "done");
        assert_eq!(refine["s"].status, "done");
    }

    fn board_with(session: &str, workspace: &str) -> (StatusBoard, u64) {
        let mut board = StatusBoard::default();
        let key = board.track(session, workspace).unwrap();
        (board, key.generation)
    }

    fn status(board: &StatusBoard, session: &str, client: &str) -> AgentStatus {
        board
            .status(session, Audience::Client(client), None)
            .unwrap()
            .status
    }

    #[test]
    fn reported_signals_drive_the_claude_cycle() {
        let (mut board, g) = board_with("s", "w");
        assert_eq!(status(&board, "s", "a"), AgentStatus::Unknown);
        assert!(board.apply("s", g, Signal::Ready, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Idle);
        assert!(board.apply("s", g, Signal::Working, None));
        assert!(!board.apply("s", g, Signal::Working, None));
        assert!(board.apply(
            "s",
            g,
            Signal::Blocked,
            Some("  Claude needs\n your permission ")
        ));
        let view = board.status("s", Audience::Anyone, None).unwrap();
        assert_eq!(view.status, AgentStatus::Blocked);
        assert_eq!(view.detail.as_deref(), Some("Claude needs your permission"));
        assert!(board.apply("s", g, Signal::Working, None));
        assert_eq!(
            board.status("s", Audience::Anyone, None).unwrap().detail,
            None
        );
        assert!(board.apply("s", g, Signal::Done, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Done);
        assert!(board.apply("s", g, Signal::Ended, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Unknown);
    }

    #[test]
    fn awaiting_input_never_blocks_and_rests_a_working_agent() {
        let (mut board, g) = board_with("s", "w");
        board.apply("s", g, Signal::Done, None);
        assert!(!board.apply("s", g, Signal::AwaitingInput, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Done);
        board.apply("s", g, Signal::Working, None);
        assert!(board.apply("s", g, Signal::AwaitingInput, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Idle);
        board.apply("s", g, Signal::Blocked, None);
        assert!(!board.apply("s", g, Signal::AwaitingInput, None));
        assert_eq!(status(&board, "s", "a"), AgentStatus::Blocked);
    }

    #[test]
    fn the_screen_sets_status_only_on_the_spell_it_read() {
        let (mut board, g) = board_with("s", "w");
        let rule = || StatusSource::Manifest {
            file: "codex.toml".into(),
            rule: "approval".into(),
        };
        assert_eq!(
            board.raw_status("s", g),
            Some((AgentStatus::Unknown, 0, true))
        );
        assert_eq!(board.raw_status("s", g + 1), None);
        assert!(!board.apply_screen("s", g, 1, AgentStatus::Blocked, None, rule()));
        assert!(!board.apply_screen("s", g + 1, 0, AgentStatus::Blocked, None, rule()));
        assert!(!board.apply_screen("s", g, 0, AgentStatus::Unknown, None, rule()));
        assert!(!board.apply_screen("s", g, 0, AgentStatus::Done, None, rule()));
        assert!(board.apply_screen("s", g, 0, AgentStatus::Blocked, Some("run  ls?"), rule()));
        assert_eq!(
            board.raw_status("s", g),
            Some((AgentStatus::Blocked, 1, false))
        );
        let view = board.status("s", Audience::Anyone, None).unwrap();
        assert_eq!(view.detail.as_deref(), Some("run ls?"));
        assert_eq!(
            board.source("s").unwrap().label(),
            "manifest:codex.toml#approval"
        );
        let hook = StatusSource::Hook {
            agent: "codex".into(),
            event: "notify".into(),
        };
        assert!(board.apply_report("s", g, Signal::Done, None, hook.clone()));
        assert!(!board.apply_screen("s", g, 1, AgentStatus::Idle, None, rule()));
        assert_eq!(board.source("s"), Some(&hook));
        assert_eq!(board.raw_status("s", g), Some((AgentStatus::Done, 2, true)));
        assert!(board.apply_screen("s", g, 2, AgentStatus::Working, None, rule()));
        assert_eq!(
            board.status("s", Audience::Anyone, None).unwrap().detail,
            None
        );
    }

    #[test]
    fn done_becomes_idle_per_client_on_view() {
        let (mut board, g) = board_with("s", "w");
        board.track("other", "w").unwrap();
        let laptop = board.connect("laptop");
        let phone = board.connect("phone");
        board.apply("s", g, Signal::Working, None);
        board.apply("s", g, Signal::Done, None);
        assert_eq!(status(&board, "s", "laptop"), AgentStatus::Done);
        assert_eq!(
            board.status("s", Audience::Anyone, None).unwrap().status,
            AgentStatus::Done
        );
        assert!(!board.view(laptop, Some("other")));
        assert!(board.view(laptop, Some("s")));
        assert_eq!(status(&board, "s", "laptop"), AgentStatus::Idle);
        assert_eq!(status(&board, "s", "phone"), AgentStatus::Done);
        assert_eq!(
            board.status("s", Audience::Anyone, None).unwrap().status,
            AgentStatus::Idle
        );
        board.apply("s", g, Signal::Working, None);
        board.apply("s", g, Signal::Done, None);
        assert_eq!(status(&board, "s", "laptop"), AgentStatus::Idle);
        assert_eq!(status(&board, "s", "phone"), AgentStatus::Done);
        board.view(laptop, None);
        board.apply("s", g, Signal::Working, None);
        board.apply("s", g, Signal::Done, None);
        assert_eq!(status(&board, "s", "laptop"), AgentStatus::Done);
        board.disconnect(phone);
        board.disconnect(laptop);
        assert!(!board.view(laptop, Some("s")));
    }

    #[test]
    fn rollups_pick_the_most_urgent_session() {
        let mut board = StatusBoard::default();
        let a = board.track("a", "w1").unwrap().generation;
        let b = board.track("b", "w1").unwrap().generation;
        let c = board.track("c", "w2").unwrap().generation;
        board.apply("a", a, Signal::Done, None);
        board.apply("b", b, Signal::Ready, None);
        board.apply("c", c, Signal::Working, None);
        let anyone = Audience::Anyone;
        let none = Graded::default();
        assert_eq!(
            board.workspace_status("w1", anyone, &none, &Refinements::new()),
            Some(AgentStatus::Done)
        );
        assert_eq!(
            board.workspace_status("w2", anyone, &none, &Refinements::new()),
            Some(AgentStatus::Working)
        );
        assert_eq!(
            board.workspace_status("w3", anyone, &none, &Refinements::new()),
            None
        );
        board.apply("b", b, Signal::Blocked, None);
        let snap = board.snapshot(anyone, &none, &Refinements::new());
        assert_eq!(snap.workspaces["w1"], AgentStatus::Blocked);
        assert_eq!(snap.workspaces["w2"], AgentStatus::Working);
        assert_eq!(snap.sessions.len(), 3);
        assert_eq!(
            rollup([AgentStatus::Idle, AgentStatus::Unknown, AgentStatus::Done]),
            Some(AgentStatus::Done)
        );
        assert_eq!(rollup([]), None);
        board.untrack("b");
        assert_eq!(
            board.workspace_status("w1", anyone, &none, &Refinements::new()),
            Some(AgentStatus::Done)
        );
    }

    #[test]
    fn a_graded_finished_turn_rolls_up_idle_and_keeps_its_own_status() {
        let mut board = StatusBoard::default();
        let a = board.track("a", "w").unwrap().generation;
        let b = board.track("b", "w").unwrap().generation;
        board.apply("a", a, Signal::Done, None);
        board.apply("b", b, Signal::Ready, None);
        let anyone = Audience::Anyone;
        let graded = Graded {
            sessions: ["a".to_owned()].into(),
            ..Graded::default()
        };
        assert_eq!(
            board.workspace_status("w", anyone, &graded, &Refinements::new()),
            Some(AgentStatus::Idle)
        );
        let snap = board.snapshot(anyone, &graded, &Refinements::new());
        assert_eq!(snap.workspaces["w"], AgentStatus::Idle);
        assert_eq!(snap.sessions["a"].status, AgentStatus::Done);
        assert_eq!(snap.graded, ["a".to_owned()].into());
        board.apply("b", b, Signal::Done, None);
        assert_eq!(
            board.workspace_status("w", anyone, &graded, &Refinements::new()),
            Some(AgentStatus::Done)
        );
        board.apply("a", a, Signal::Blocked, None);
        assert_eq!(
            board
                .snapshot(anyone, &graded, &Refinements::new())
                .workspaces["w"],
            AgentStatus::Blocked
        );
    }

    #[test]
    fn a_fanout_needing_you_is_one_done_in_its_workspace() {
        let mut board = StatusBoard::default();
        let a = board.track("a", "w").unwrap().generation;
        board.apply("a", a, Signal::Done, None);
        let anyone = Audience::Anyone;
        let graded = Graded {
            sessions: ["a".to_owned()].into(),
            fanouts: [("w".to_owned(), 1), ("empty".to_owned(), 1)].into(),
        };
        assert_eq!(
            board.workspace_status("w", anyone, &graded, &Refinements::new()),
            Some(AgentStatus::Done)
        );
        assert_eq!(
            board.workspace_status("empty", anyone, &graded, &Refinements::new()),
            Some(AgentStatus::Done)
        );
        let snap = board.snapshot(anyone, &graded, &Refinements::new());
        assert_eq!(snap.workspaces["w"], AgentStatus::Done);
        assert_eq!(snap.workspaces["empty"], AgentStatus::Done);
        assert_eq!(snap.fanouts["w"], 1);
        board.apply("a", a, Signal::Working, None);
        assert_eq!(
            board
                .snapshot(anyone, &graded, &Refinements::new())
                .workspaces["w"],
            AgentStatus::Working
        );
    }

    #[test]
    fn a_relaunch_ignores_the_old_spawn_and_rotates_the_secret() {
        let mut board = StatusBoard::default();
        let old = board.track("s", "w").unwrap();
        assert_eq!(
            board.authenticate("s", old.secret.expose()),
            Some(old.generation)
        );
        assert_eq!(board.authenticate("s", "nope"), None);
        assert_eq!(board.authenticate("missing", old.secret.expose()), None);
        let new = board.track("s", "w").unwrap();
        assert_ne!(old.secret.expose(), new.secret.expose());
        assert_eq!(board.authenticate("s", old.secret.expose()), None);
        assert!(!board.apply("s", old.generation, Signal::Working, None));
        assert!(board.apply("s", new.generation, Signal::Working, None));
    }

    #[test]
    fn details_are_bounded() {
        let long = "x".repeat(500);
        let out = bounded_detail(&long);
        assert_eq!(out.chars().count(), MAX_DETAIL_CHARS);
        assert!(out.ends_with('\u{2026}'));
    }

    #[test]
    fn alerts_carry_the_raw_status_spell_and_who_is_looking() {
        let (mut board, generation) = board_with("s1", "w1");
        assert!(board.alert("nope").is_none());
        board.apply("s1", generation, Signal::Working, None);
        board.apply(
            "s1",
            generation,
            Signal::Blocked,
            Some("permission to use Bash"),
        );
        let blocked = board.alert("s1").unwrap();
        assert_eq!(blocked.status, AgentStatus::Blocked);
        assert_eq!(blocked.detail.as_deref(), Some("permission to use Bash"));
        assert!(!blocked.watched && !blocked.seen);
        let viewer = board.connect("phone");
        board.view(viewer, Some("s1"));
        assert!(board.alert("s1").unwrap().watched);
        board.apply("s1", generation, Signal::Done, None);
        let done = board.alert("s1").unwrap();
        assert_eq!(done.status, AgentStatus::Done);
        assert!(done.watched && done.seen);
        assert!(done.spell > blocked.spell);
        board.view(viewer, None);
        let away = board.alert("s1").unwrap();
        assert!(!away.watched && away.seen, "{away:?}");
    }

    #[test]
    fn every_pane_on_screen_counts_as_viewed() {
        let mut board = StatusBoard::default();
        let g1 = board.track("a", "w").unwrap().generation;
        let g2 = board.track("b", "w").unwrap().generation;
        for (id, g) in [("a", g1), ("b", g2)] {
            board.apply(id, g, Signal::Working, None);
            board.apply(id, g, Signal::Done, None);
        }
        let laptop = board.connect("laptop");
        let mut seen = board.view_many(laptop, &["a", "b", "nope", "a"]);
        seen.sort();
        assert_eq!(seen, ["a", "b"]);
        assert_eq!(board.viewing(laptop), ["a", "b"]);
        assert!(board.is_watched("a") && board.is_watched("b"));
        assert_eq!(status(&board, "b", "laptop"), AgentStatus::Idle);
        board.apply("b", g2, Signal::Working, None);
        board.apply("b", g2, Signal::Done, None);
        assert_eq!(status(&board, "b", "laptop"), AgentStatus::Idle);
        board.untrack("b");
        assert_eq!(board.viewing(laptop), ["a"]);
        assert_eq!(board.disconnect(laptop), ["a"]);
        assert!(!board.is_watched("a"));
    }

    #[test]
    fn a_question_tools_options_are_kept_while_blocked() {
        let input = serde_json::json!({"questions": [
            {"question": "Which color?", "header": "Color", "multiSelect": false, "options": [
                {"label": "Red", "description": "A warm color\nthat stands out"},
                {"label": "Blue"},
                {"label": "", "description": "no label: dropped"},
            ]},
            {"question": "", "options": [{"label": "unasked"}]},
            {"question": "No options?"},
        ]});
        let questions = questions_of(&input);
        assert_eq!(
            questions,
            [Question {
                question: "Which color?".into(),
                options: vec![
                    Choice {
                        label: "Red".into(),
                        description: "A warm color that stands out".into()
                    },
                    Choice {
                        label: "Blue".into(),
                        description: String::new()
                    },
                ],
            }]
        );
        assert!(questions_of(&serde_json::json!({"command": "ls"})).is_empty());
        let many: Vec<serde_json::Value> = (0..10)
            .map(|i| serde_json::json!({"question": format!("q{i}"), "options": (0..20).map(|j| serde_json::json!({"label": format!("o{j}")})).collect::<Vec<_>>()}))
            .collect();
        let bounded = questions_of(&serde_json::json!({ "questions": many }));
        assert_eq!(bounded.len(), MAX_QUESTIONS);
        assert!(bounded.iter().all(|q| q.options.len() == MAX_CHOICES));

        let (mut board, generation) = board_with("a", "w");
        assert!(
            !board.note_questions("a", generation + 1, questions.clone()),
            "a replaced spawn's"
        );
        assert!(board.note_questions("a", generation, questions.clone()));
        assert!(
            !board.note_questions("a", generation, questions.clone()),
            "unchanged"
        );
        assert!(board.apply("a", generation, Signal::Blocked, Some("Which color?")));
        let view = board.status("a", Audience::Anyone, None).unwrap();
        assert_eq!(view.questions, questions);
        let json = serde_json::to_value(&view).unwrap();
        assert_eq!(
            json["questions"][0]["options"][1],
            serde_json::json!({"label": "Blue"})
        );
        assert!(board.apply("a", generation, Signal::Working, None));
        let view = board.status("a", Audience::Anyone, None).unwrap();
        assert!(view.questions.is_empty());
        assert!(
            serde_json::to_value(&view)
                .unwrap()
                .get("questions")
                .is_none()
        );
        board.note_questions("a", generation, questions.clone());
        #[cfg(unix)]
        let copy = StatusBoard::handoff_import(board.handoff_export());
        #[cfg(unix)]
        assert_eq!(
            copy.status("a", Audience::Anyone, None).unwrap().questions,
            questions
        );
    }

    #[test]
    fn the_shown_state_is_the_board_refined_by_telemetry() {
        use AgentStatus::*;
        let t = |status| Some(Refinement { status });
        let cases = [
            (Blocked, false, t("working"), State::Blocked),
            (Working, false, t("done"), State::Working),
            (Working, false, t("compacting"), State::Compacting),
            (Done, false, t("compacting"), State::Compacting),
            (Idle, false, t("compacting"), State::Compacting),
            (Done, false, t("background"), State::Background),
            (Idle, false, t("background"), State::Background),
            (Done, false, t("asking"), State::Asking),
            (Idle, false, t("asking"), State::Asking),
            (Idle, true, t("asking"), State::Asking),
            (Done, false, t("failed"), State::Failed),
            (Idle, false, t("failed"), State::Idle),
            (Idle, true, t("background"), State::Idle),
            (Idle, true, t("working"), State::Idle),
            (Done, false, None, State::Done),
            (Unknown, false, t("working"), State::Unknown),
        ];
        for (status, screen, refine, want) in cases {
            assert_eq!(
                shown_state(status, screen, refine),
                want,
                "{status:?} {screen} {refine:?}"
            );
        }
    }

    #[test]
    fn an_inferred_ask_stays_asking_after_seen_and_after_done_settles_to_idle() {
        let asking = Some(Refinement { status: "asking" });
        let shown =
            |board: &StatusBoard| board.status("s", Audience::Anyone, asking).unwrap().state;
        let (mut board, g) = board_with("s", "w");
        let viewer = board.connect("laptop");
        board.apply("s", g, Signal::Working, None);
        board.apply("s", g, Signal::Done, None);
        assert_eq!(shown(&board), State::Asking);
        assert!(board.view(viewer, Some("s")));
        assert_eq!(
            board.status("s", Audience::Anyone, asking).unwrap().status,
            AgentStatus::Idle
        );
        assert_eq!(shown(&board), State::Asking);

        let (mut board, g) = board_with("s", "w");
        board.apply("s", g, Signal::Working, None);
        board.apply("s", g, Signal::Done, None);
        assert_eq!(shown(&board), State::Asking);
        board.apply("s", g, Signal::Ready, None);
        assert_eq!(
            board.status("s", Audience::Anyone, asking).unwrap().status,
            AgentStatus::Idle
        );
        assert_eq!(shown(&board), State::Asking);
        let refine: Refinements = [("s".to_owned(), Refinement { status: "asking" })].into();
        let snap = board.snapshot(Audience::Anyone, &Graded::default(), &refine);
        assert_eq!(snap.sessions["s"].state, State::Asking);
    }

    #[test]
    fn rollups_count_the_state_shown() {
        let (mut board, generation) = board_with("s", "w");
        board.apply("s", generation, Signal::Done, None);
        let mut refine = Refinements::new();
        let none = Graded::default();
        assert_eq!(
            board.workspace_status("w", Audience::Anyone, &none, &refine),
            Some(AgentStatus::Done)
        );
        refine.insert(
            "s".into(),
            Refinement {
                status: "background",
            },
        );
        assert_eq!(
            board.workspace_status("w", Audience::Anyone, &none, &refine),
            Some(AgentStatus::Working)
        );
        let snap = board.snapshot(Audience::Anyone, &none, &refine);
        assert_eq!(snap.workspaces["w"], AgentStatus::Working);
        assert_eq!(snap.sessions["s"].state, State::Background);
        assert_eq!(snap.sessions["s"].status, AgentStatus::Done);
    }
}
