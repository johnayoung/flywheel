use super::ask::{self, Ask};
use super::event::{AskKind, Event, ItemStatus, Outcome, PlanStep, SessionLinks, WaitReason, What};
use crate::agent::SessionKind;
use serde::{Deserialize, Serialize};

pub const MAX_WORK: usize = 240;
pub const MAX_PLAN: usize = 200;
const MAX_OPEN: usize = 64;
const PLAN_TOOLS: &[&str] = &[
    super::claude::PROGRESS_TOOL,
    "TodoWrite",
    "TaskCreate",
    "TaskUpdate",
    "update_plan",
];
fn is_hub_tool(name: &str) -> bool {
    PLAN_TOOLS.contains(&name)
        || name.starts_with("mcp__flywheel__")
        || name.starts_with("flywheel__")
        || name.starts_with("flywheel.")
}

fn new_process(source: Option<&str>) -> bool {
    matches!(source, Some("startup" | "resume"))
}

const SPAWNING: &[&str] = &["Agent", "Task"];
pub const BACKGROUND_LOST: &str = "lost";
pub const BACKGROUND_MAX_MS: i64 = 2 * 60 * 60 * 1000;
const BACKGROUND_GRACE_MS: i64 = 60 * 1000;
const MAX_ENDED_TASKS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkSource {
    Turn,
    Subagent,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStatus {
    Active,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub source: WorkSource,
    pub title: String,
    pub status: WorkStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub started: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<i64>,
    #[serde(default)]
    pub tools: u32,
    #[serde(default)]
    pub tool_errors: u32,
    #[serde(default)]
    pub tool_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doing: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub id: String,
    pub title: String,
    pub status: ItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<i64>,
    #[serde(default)]
    pub tools: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub source: String,
    pub revision: u32,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub dropped: u32,
    pub updated: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub items: Vec<PlanEntry>,
}

impl Plan {
    fn progress(&self) -> PlanProgress {
        let counted = || {
            self.items
                .iter()
                .filter(|i| i.status != ItemStatus::Cancelled)
        };
        let current = counted()
            .find(|i| i.status == ItemStatus::Active)
            .or_else(|| counted().find(|i| i.status == ItemStatus::Pending));
        PlanProgress {
            source: self.source.clone(),
            revision: self.revision,
            done: counted().filter(|i| i.status == ItemStatus::Done).count() as u32,
            total: counted().count() as u32,
            current: current.map(|i| i.title.clone()),
        }
    }

    fn active(&self) -> Option<&PlanEntry> {
        self.items.iter().find(|i| i.status == ItemStatus::Active)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OpenTool {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    summary: Option<String>,
    ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Deadline {
    task: String,
    until: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Wait {
    reason: WaitReason,
    since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Context {
    pub used: u64,
    pub window: u64,
    pub pct: f64,
    pub exact: bool,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RateWindow {
    pub window: String,
    pub used_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct SessionState {
    pub host: String,
    pub session: String,
    pub seq: u64,
    #[serde(default)]
    harness: Option<String>,
    #[serde(default)]
    conversation: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    dir: Option<String>,
    #[serde(default)]
    links: SessionLinks,
    #[serde(default)]
    continued_by: Option<String>,
    #[serde(default)]
    started: Option<i64>,
    #[serde(default)]
    pub last_ts: i64,
    #[serde(default)]
    ended: bool,
    #[serde(default)]
    turns: u32,
    #[serde(default)]
    turn: Option<String>,
    #[serde(default)]
    last_turn_failed: bool,
    #[serde(default)]
    idle_since: Option<i64>,
    #[serde(default)]
    awaiting_ms: u64,
    #[serde(default)]
    wait: Option<Wait>,
    #[serde(default)]
    ask: Option<Ask>,
    #[serde(default)]
    held: Option<Ask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dialog: Option<Ask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fyi_from: Option<String>,
    #[serde(default)]
    blocked_ms: u64,
    #[serde(default)]
    waits: u32,
    #[serde(default)]
    open: Vec<OpenTool>,
    #[serde(default)]
    tools: u64,
    #[serde(default)]
    tool_errors: u64,
    #[serde(default)]
    denied: u64,
    #[serde(default)]
    errors: u32,
    #[serde(default)]
    last_error: Option<String>,
    #[serde(default)]
    work: Vec<WorkItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    deadlines: Vec<Deadline>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ended_tasks: Vec<String>,
    #[serde(default)]
    plans: Vec<Plan>,
    #[serde(default)]
    context: Option<Context>,
    #[serde(default)]
    usage: Option<Totals>,
    #[serde(default)]
    rate: Vec<RateWindow>,
    #[serde(default)]
    limited_at: Option<i64>,
    #[serde(default)]
    compactions: u32,
    #[serde(default)]
    compacting: Option<i64>,
    #[serde(default)]
    prompted: Option<i64>,
    #[serde(default)]
    subagents: u32,
    #[serde(default)]
    last_call: Option<ToolNow>,
    #[serde(default)]
    next_item: u32,
    #[serde(default)]
    labels: crate::labels::Labels,
    #[serde(default = "observed")]
    observed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    observed_ts: Option<i64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hooked: bool,
}

fn observed() -> bool {
    true
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolNow {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub since: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanProgress {
    pub source: String,
    pub revision: u32,
    pub done: u32,
    pub total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub host: String,
    pub session: String,
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "SessionLinks::is_empty")]
    pub links: SessionLinks,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continued_by: Option<String>,
    pub status: String,
    pub since: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on: Option<WaitReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<Ask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unanswered: Option<Ask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<i64>,
    pub last_ts: i64,
    pub turns: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started: Option<i64>,
    pub turn_tools: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolNow>,
    pub open_tools: u32,
    pub tools: u64,
    pub tool_errors: u64,
    pub denied: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<PlanProgress>,
    pub subagents_active: u32,
    pub subagents_total: u32,
    #[serde(default)]
    pub background: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub shells: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_call: Option<ToolNow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<Context>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Totals>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rate: Vec<RateWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limited_at: Option<i64>,
    pub errors: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub blocked_ms: u64,
    pub waits: u32,
    pub awaiting_ms: u64,
    pub compactions: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacting: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompted: Option<i64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub labels: crate::labels::Labels,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Detail {
    #[serde(flatten)]
    pub snapshot: Snapshot,
    pub work: Vec<WorkItem>,
    pub plans: Vec<Plan>,
}

impl SessionState {
    pub fn new(host: &str, session: &str) -> Self {
        Self {
            host: host.to_owned(),
            session: session.to_owned(),
            ..Self::default()
        }
    }

    pub fn log_read_to(&self) -> i64 {
        match self.observed_ts {
            Some(at) => at.max(self.started.unwrap_or(at)),
            None if self.observed => self.last_ts,
            None => self.started.unwrap_or(self.last_ts),
        }
    }

    pub fn unchanged(&self, what: &What, ts: i64) -> bool {
        match what {
            What::ContextUsage { used, window, .. } => self
                .context
                .as_ref()
                .is_some_and(|c| c.used == *used && c.window == *window),
            What::Usage {
                input,
                output,
                cache_read,
                cache_write,
                cost_usd,
            } => self.usage.as_ref().is_some_and(|u| {
                u.input == *input
                    && u.output == *output
                    && u.cache_read == *cache_read
                    && u.cache_write == *cache_write
                    && u.cost_usd == *cost_usd
            }),
            What::RateLimit {
                window,
                used_pct,
                resets_at,
            } => self.rate.iter().any(|r| {
                r.window == *window && r.used_pct == *used_pct && r.resets_at == *resets_at
            }),
            What::SessionStarted {
                conversation,
                model,
                label,
                dir,
                links,
                source,
                ..
            } => {
                !new_process(source.as_deref())
                    && links.as_ref().is_none_or(|l| *l == self.links)
                    && !self.ended
                    && self.harness.is_some()
                    && (conversation.is_none() || *conversation == self.conversation)
                    && (model.is_none() || *model == self.model)
                    && (label.is_none() || *label == self.label)
                    && (dir.is_none() || *dir == self.dir)
            }
            What::SessionFinished { .. } => self.ended,
            What::WaitStarted { .. } => self.wait.is_some(),
            What::BackgroundFinished { task, queued, .. } => {
                (*queued && self.delivered_later(ts))
                    || self
                        .item(&format!("b:{task}"))
                        .is_some_and(|item| item.status != WorkStatus::Active)
            }
            _ => false,
        }
    }

    pub fn apply(&mut self, event: &mut Event) {
        let ts = event.ts;
        if !event.what.is_hub_record() {
            let read_to = self.log_read_to();
            self.observed = true;
            self.observed_ts = Some(if event.what.is_hub_action() {
                read_to
            } else {
                read_to.max(ts)
            });
        }
        self.seq = self.seq.max(event.seq);
        self.last_ts = self.last_ts.max(ts);
        self.started.get_or_insert(ts);
        let agent = event.agent.clone();
        let measured = matches!(
            &event.what,
            What::ToolFinished {
                duration_ms: Some(_),
                ..
            }
        );
        if let What::ToolFinished {
            id,
            name,
            summary,
            duration_ms,
            ..
        } = &mut event.what
        {
            let known = self.open.iter().find(|o| o.id == *id);
            let paired = known.or_else(|| {
                self.open
                    .iter()
                    .find(|o| o.agent == agent && (name.is_empty() || o.name == *name))
                    .filter(|_| name.is_empty() || id.ends_with('?'))
            });
            if let Some(open) = paired {
                id.clone_from(&open.id);
                name.clone_from(&open.name);
                if summary.is_none() {
                    summary.clone_from(&open.summary);
                }
                if duration_ms.is_none() {
                    *duration_ms = u64::try_from(ts - open.ts).ok();
                }
            } else if name.is_empty() {
                "tool".clone_into(name);
            }
        }
        if let What::TurnFinished { quiet_for, .. } = &mut event.what {
            let fyi = self.fyi_from.take();
            if quiet_for.is_none() {
                *quiet_for = fyi;
            }
        }
        match &event.what {
            What::SessionStarted {
                harness,
                conversation,
                model,
                label,
                dir,
                links,
                source,
            } => {
                if new_process(source.as_deref()) && !self.ended && self.harness.is_some() {
                    self.process_gone(ts);
                }
                self.hooked |= source.is_some();
                self.harness = Some(harness.clone());
                if let Some(links) = links {
                    self.links = links.clone();
                }
                if label.is_some() {
                    self.label.clone_from(label);
                }
                if dir.is_some() {
                    self.dir.clone_from(dir);
                }
                let status_line = source.is_none()
                    && match SessionKind::parse(harness) {
                        Some(SessionKind::Claude) => true,
                        Some(SessionKind::Codex | SessionKind::Gemini | SessionKind::Shell)
                        | None => false,
                    };
                if conversation.is_some() && (!status_line || self.conversation.is_none()) {
                    if *conversation != self.conversation {
                        self.ask = None;
                        self.held = None;
                        if self.conversation.is_some() {
                            self.close_wait(ts);
                            self.finish_turn(ts, WorkStatus::Cancelled);
                            self.finish_subagents(ts);
                        }
                    }
                    self.conversation = conversation.clone();
                }
                if model.is_some() {
                    self.model = model.clone();
                }
                self.ended = false;
            }
            What::Continued { successor } | What::Replaced { successor } => {
                self.ask = None;
                self.held = None;
                self.continued_by = Some(successor.clone());
            }
            What::EndRequested { .. }
            | What::EndCancelled { .. }
            | What::Ended { .. }
            | What::OwnerChanged { .. }
            | What::Relaunched { .. }
            | What::QueueCancelled { .. } => {}
            What::SessionFinished { .. } => {
                self.process_gone(ts);
                self.ended = true;
                self.hooked = false;
            }
            What::TurnStarted {
                title,
                relayed,
                from,
                fyi,
            } => {
                self.close_wait(ts);
                self.prompted = Some(self.prompted.map_or(ts, |at| at.max(ts)));
                self.ended = false;
                let untitled = self.turn.clone().filter(|id| {
                    self.item(id)
                        .is_some_and(|t| t.title.is_empty() && t.tools == 0)
                });
                if let Some(id) = untitled {
                    if let Some(turn) = self.item_mut(&id) {
                        turn.title.clone_from(title);
                    }
                    self.fyi_from = from.clone().filter(|_| *fyi);
                    event.work = Some(id);
                    return;
                }
                if !*relayed {
                    self.ask = None;
                    self.held = None;
                } else if self.turn.is_none()
                    && let Some(ask) = self.ask.take()
                {
                    self.held = Some(ask);
                }
                self.compacting = None;
                if let Some(running) = self.turn.clone() {
                    if !*fyi || *from != self.fyi_from {
                        self.fyi_from = None;
                    }
                    event.work = Some(running);
                    return;
                }
                self.fyi_from = from.clone().filter(|_| *fyi);
                self.last_call = None;
                event.work = Some(self.start_turn(ts, title));
            }
            What::TurnFinished { ending, .. } => {
                self.close_wait(ts);
                event.work = self.turn.clone();
                let ended_on = self.ask_at_end(ending.as_deref(), ts);
                self.ask = match (ended_on, self.held.take()) {
                    (Some(new), Some(held))
                        if held.source == "declared" && new.source != "declared" =>
                    {
                        Some(held)
                    }
                    (Some(new), _) => Some(new),
                    (None, held) => held,
                };
                self.last_turn_failed = false;
                self.compacting = None;
                self.finish_turn(ts, WorkStatus::Done);
            }
            What::TurnFailed { error, detail } => {
                self.fyi_from = None;
                self.ask = self.held.take();
                self.close_wait(ts);
                event.work = self.turn.clone();
                self.errors += 1;
                self.last_error = Some(match detail {
                    Some(detail) => format!("{error}: {detail}"),
                    None => error.clone(),
                });
                self.finish_turn(ts, WorkStatus::Failed);
                self.last_turn_failed = true;
            }
            What::ToolStarted {
                id,
                name,
                summary,
                subagent,
            } => {
                if agent.is_none() && self.wait.as_ref().is_some_and(|w| w.tool.is_none()) {
                    self.close_wait(ts);
                }
                let work = self.work_of(agent.as_deref(), ts);
                self.tools += 1;
                if !is_hub_tool(name) {
                    self.fyi_from = None;
                }
                let doing = match summary {
                    Some(summary) => format!("{name}: {summary}"),
                    None => name.clone(),
                };
                if let Some(item) = self.item_mut(&work) {
                    item.tools += 1;
                    item.doing = Some(doing);
                }
                if !PLAN_TOOLS.contains(&name.as_str()) {
                    event.item = self.count_on_plan(agent.as_deref());
                }
                if SPAWNING.contains(&name.as_str()) {
                    self.subagents += 1;
                    self.push_work(WorkItem {
                        id: format!("a:{id}"),
                        parent: Some(work.clone()),
                        source: WorkSource::Subagent,
                        title: summary.clone().unwrap_or_else(|| name.clone()),
                        status: WorkStatus::Active,
                        agent: None,
                        kind: subagent.clone(),
                        started: ts,
                        finished: None,
                        tools: 0,
                        tool_errors: 0,
                        tool_ms: 0,
                        tokens: None,
                        doing: None,
                    });
                }
                self.open.retain(|o| o.id != *id);
                if self.open.len() >= MAX_OPEN {
                    self.open.remove(0);
                }
                self.open.push(OpenTool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: summary.clone(),
                    ts,
                    agent,
                    work: Some(work.clone()),
                });
                event.work = Some(work);
            }
            What::ToolFinished {
                id,
                name,
                outcome,
                duration_ms,
                summary: call_summary,
                error,
                tokens,
            } => {
                let open = self
                    .open
                    .iter()
                    .position(|o| o.id == *id)
                    .map(|at| self.open.remove(at));
                let took = duration_ms.unwrap_or_else(|| {
                    open.as_ref()
                        .map_or(0, |o| u64::try_from(ts - o.ts).unwrap_or(0))
                });
                if self
                    .wait
                    .as_ref()
                    .is_some_and(|w| w.tool.as_deref().is_none_or(|t| t == name))
                {
                    let ran = i64::try_from(took).unwrap_or(0);
                    self.close_wait(if measured { ts - ran } else { ts });
                }
                let work = match open.and_then(|o| o.work) {
                    Some(work) => work,
                    None => self.work_of(agent.as_deref(), ts),
                };
                let failed = *outcome == Outcome::Error;
                match outcome {
                    Outcome::Error => {
                        self.tool_errors += 1;
                        if let Some(error) = error {
                            self.last_error = Some(format!("{name}: {error}"));
                        }
                    }
                    Outcome::Denied => self.denied += 1,
                    Outcome::Ok | Outcome::Interrupted => {}
                }
                let interrupted = *outcome == Outcome::Interrupted && agent.is_none();
                if let Some(item) = self.item_mut(&work) {
                    item.tool_ms += took;
                    item.tool_errors += u32::from(failed);
                    item.doing = None;
                }
                let spawned = format!("a:{id}");
                if let Some(item) = self.item_mut(&spawned) {
                    if tokens.is_some() {
                        item.tokens = *tokens;
                    }
                    let gone = item.agent.is_none() || *outcome == Outcome::Interrupted;
                    if gone && item.status == WorkStatus::Active {
                        item.status = if *outcome == Outcome::Ok {
                            WorkStatus::Done
                        } else {
                            WorkStatus::Failed
                        };
                        item.finished = Some(ts);
                    }
                }
                if agent.is_none() && self.turn.is_some() {
                    self.last_call = Some(ToolNow {
                        name: name.clone(),
                        summary: call_summary.clone(),
                        since: ts,
                    });
                }
                event.work = Some(work);
                if interrupted {
                    self.close_wait(ts);
                    self.finish_turn(ts, WorkStatus::Cancelled);
                    self.restore_held();
                }
            }
            What::Asked {
                kind,
                text,
                command,
                options,
                questions,
                prompt,
                hold,
                cause,
                recommendation,
                context,
                about,
                dialog,
                live,
            } => {
                event.work = self.turn.clone();
                if agent.is_none() {
                    let asked = Some(Ask {
                        kind: *kind,
                        text: text.clone(),
                        command: command.clone(),
                        options: options.clone(),
                        questions: questions.clone(),
                        prompt: prompt.clone(),
                        hold: *hold,
                        cause: cause.clone(),
                        recommendation: recommendation.clone(),
                        context: context.clone(),
                        about: about.clone(),
                        source: if *dialog { ask::DIALOG } else { "declared" }.to_owned(),
                        live: *live,
                        since: ts,
                    });
                    if *dialog {
                        self.dialog = asked;
                    } else {
                        self.ask = asked;
                    }
                }
            }
            What::WaitStarted { reason, tool } => {
                event.work = self.turn.clone();
                if self.wait.is_none() {
                    self.waits += 1;
                    self.wait = Some(Wait {
                        reason: *reason,
                        since: ts,
                        tool: tool.clone(),
                    });
                }
            }
            What::SubagentStarted { id, kind } => {
                for item in self.work.iter_mut().filter(|item| {
                    item.agent.as_deref() == Some(id) && item.status == WorkStatus::Active
                }) {
                    item.status = WorkStatus::Cancelled;
                    item.finished = Some(ts);
                    item.doing = None;
                }
                self.open.retain(|o| o.agent.as_deref() != Some(id));
                let unclaimed = |item: &&mut WorkItem| {
                    item.source == WorkSource::Subagent
                        && item.agent.is_none()
                        && item.status == WorkStatus::Active
                };
                let claimed = self
                    .work
                    .iter_mut()
                    .filter(unclaimed)
                    .find(|item| kind.is_none() || item.kind == *kind)
                    .map(|item| {
                        item.agent = Some(id.clone());
                        item.id.clone()
                    });
                event.work = Some(match claimed {
                    Some(work) => work,
                    None => {
                        let kind = kind.clone();
                        self.adopt_subagent(id, kind.as_ref(), ts)
                    }
                });
            }
            What::SubagentFinished { id, stopped } => {
                if let Some(item) = self
                    .work
                    .iter_mut()
                    .rev()
                    .find(|item| item.agent.as_deref() == Some(id))
                {
                    if item.status == WorkStatus::Active {
                        item.status = if *stopped {
                            WorkStatus::Cancelled
                        } else {
                            WorkStatus::Done
                        };
                        item.finished = Some(ts);
                    }
                    item.doing = None;
                    let work = item.id.clone();
                    self.close_shells_of(&work, ts);
                    event.work = Some(work);
                }
                self.open.retain(|o| o.agent.as_deref() != Some(id));
            }
            What::BackgroundStarted {
                task,
                tool,
                summary,
                timeout_ms,
            } => {
                event.work =
                    self.start_background(agent.as_deref(), task, tool, summary, *timeout_ms, ts);
            }
            What::BackgroundFinished {
                task,
                status,
                queued,
            } => {
                event.work = self.finish_background(task, status, *queued, ts);
            }
            What::PlanSet {
                source,
                items,
                note,
            } => {
                event.work = self.existing_work_of(agent.as_deref());
                self.set_plan(agent, source, items, note.clone(), ts);
            }
            What::PlanItem {
                source,
                id,
                title,
                status,
            } => {
                event.work = self.existing_work_of(agent.as_deref());
                self.set_plan_item(agent, source, id, title.as_deref(), *status, ts);
            }
            What::ContextUsage {
                used,
                window,
                exact,
            } => {
                let pct = if *window == 0 {
                    0.0
                } else {
                    ((*used as f64 / *window as f64) * 1000.0).round() / 10.0
                };
                self.context = Some(Context {
                    used: *used,
                    window: *window,
                    pct,
                    exact: *exact,
                    at: ts,
                });
            }
            What::Usage {
                input,
                output,
                cache_read,
                cache_write,
                cost_usd,
            } => {
                self.usage = Some(Totals {
                    input: *input,
                    output: *output,
                    cache_read: *cache_read,
                    cache_write: *cache_write,
                    cost_usd: *cost_usd,
                    cost_estimated: cost_usd.is_some()
                        && self
                            .harness
                            .as_deref()
                            .and_then(SessionKind::parse)
                            .is_some_and(|kind| kind.traits().cost_from_prices),
                    at: ts,
                });
            }
            What::RateLimit {
                window,
                used_pct,
                resets_at,
            } => {
                let reading = RateWindow {
                    window: window.clone(),
                    used_pct: *used_pct,
                    resets_at: *resets_at,
                    at: ts,
                };
                match self.rate.iter().position(|r| r.window == *window) {
                    Some(at) => self.rate[at] = reading,
                    None if self.rate.len() < 8 => self.rate.push(reading),
                    None => {}
                }
            }
            What::RateLimited { .. } => {
                event.work = self.turn.clone();
                self.limited_at = Some(ts);
            }
            What::Compact { phase, .. } => {
                event.work = self.turn.clone();
                if phase == "pre" {
                    self.compactions += 1;
                    self.compacting = Some(ts);
                } else {
                    self.compacting = None;
                }
            }
            What::Hub { .. } => {}
            What::LabelsChanged { set, .. } => {
                for (key, value) in set {
                    match value {
                        Some(value) => self.labels.insert(key.clone(), value.clone()),
                        None => self.labels.remove(key),
                    };
                }
            }
        }
    }

    pub fn observed(&self) -> bool {
        self.observed
    }

    pub fn labels(&self) -> &crate::labels::Labels {
        &self.labels
    }

    pub fn restore_labels(&mut self, labels: crate::labels::Labels) {
        self.labels = labels;
    }

    fn close_wait(&mut self, at: i64) {
        self.dialog = None;
        if let Some(wait) = self.wait.take() {
            self.blocked_ms += u64::try_from(at.max(wait.since) - wait.since).unwrap_or(0);
        }
    }

    fn start_turn(&mut self, ts: i64, title: &str) -> String {
        if let Some(since) = self.idle_since.take() {
            self.awaiting_ms += u64::try_from(ts - since).unwrap_or(0);
        }
        self.turns += 1;
        let id = format!("t{}", self.turns);
        self.push_work(WorkItem {
            id: id.clone(),
            parent: None,
            source: WorkSource::Turn,
            title: title.to_owned(),
            status: WorkStatus::Active,
            agent: None,
            kind: None,
            started: ts,
            finished: None,
            tools: 0,
            tool_errors: 0,
            tool_ms: 0,
            tokens: None,
            doing: None,
        });
        self.turn = Some(id.clone());
        id
    }

    fn ask_at_end(&self, ending: Option<&str>, ts: i64) -> Option<Ask> {
        let started = self
            .turn
            .as_deref()
            .and_then(|id| self.item(id))
            .map(|turn| turn.started);
        if let Some(declared) = self
            .ask
            .as_ref()
            .filter(|a| started.is_none_or(|s| a.since >= s))
        {
            let context = declared
                .context
                .clone()
                .or_else(|| ending.map(str::to_owned));
            return Some(Ask {
                since: if started.is_some() && !declared.live {
                    ts
                } else {
                    declared.since
                },
                context,
                ..declared.clone()
            });
        }
        ask::question(ending?).map(|inferred| Ask {
            kind: AskKind::Answer,
            text: inferred.text,
            command: None,
            options: Vec::new(),
            questions: inferred.questions,
            prompt: None,
            hold: None,
            cause: None,
            recommendation: None,
            context: inferred.context,
            about: None,
            source: "inferred".to_owned(),
            live: false,
            since: ts,
        })
    }

    fn restore_held(&mut self) {
        if let Some(held) = self.held.take()
            && self.ask.is_none()
        {
            self.ask = Some(held);
        }
    }

    fn finish_turn(&mut self, ts: i64, status: WorkStatus) {
        let Some(id) = self.turn.take() else {
            return;
        };
        if let Some(item) = self.item_mut(&id) {
            item.status = status;
            item.finished = Some(ts);
            item.doing = None;
        }
        self.open.retain(|o| o.agent.is_some());
        self.idle_since = Some(ts);
    }

    fn process_gone(&mut self, ts: i64) {
        self.close_wait(ts);
        self.fyi_from = None;
        self.finish_turn(ts, WorkStatus::Cancelled);
        self.restore_held();
        self.finish_subagents(ts);
        self.open.clear();
        self.compacting = None;
    }

    fn finish_subagents(&mut self, ts: i64) {
        for item in &mut self.work {
            if item.status == WorkStatus::Active {
                item.status = WorkStatus::Cancelled;
                item.finished = Some(ts);
                item.doing = None;
            }
        }
        self.deadlines.clear();
    }

    fn start_background(
        &mut self,
        agent: Option<&str>,
        task: &str,
        tool: &str,
        summary: &Option<String>,
        timeout_ms: Option<u64>,
        ts: i64,
    ) -> Option<String> {
        let id = format!("b:{task}");
        if self.item(&id).is_some() || self.ended_tasks.iter().any(|t| t == task) {
            return self.item(&id).map(|item| item.id.clone());
        }
        let parent = self.existing_work_of(agent).or_else(|| {
            self.work
                .iter()
                .rev()
                .find(|item| item.source == WorkSource::Turn)
                .map(|turn| turn.id.clone())
        })?;
        let until = timeout_ms
            .and_then(|ms| i64::try_from(ms).ok())
            .map_or(BACKGROUND_MAX_MS, |ms| {
                ms.saturating_add(BACKGROUND_GRACE_MS)
            })
            .min(BACKGROUND_MAX_MS);
        if self.deadlines.len() >= MAX_OPEN {
            self.deadlines.remove(0);
        }
        self.deadlines.push(Deadline {
            task: task.to_owned(),
            until: ts.saturating_add(until),
        });
        self.push_work(WorkItem {
            id: id.clone(),
            parent: Some(parent),
            source: WorkSource::Shell,
            title: summary.clone().unwrap_or_else(|| tool.to_owned()),
            status: WorkStatus::Active,
            agent: None,
            kind: Some(tool.to_owned()),
            started: ts,
            finished: None,
            tools: 0,
            tool_errors: 0,
            tool_ms: 0,
            tokens: None,
            doing: None,
        });
        Some(id)
    }

    fn finish_background(
        &mut self,
        task: &str,
        status: &str,
        queued: bool,
        ts: i64,
    ) -> Option<String> {
        if queued && self.delivered_later(ts) {
            return None;
        }
        self.deadlines.retain(|d| d.task != task);
        let id = format!("b:{task}");
        let Some(item) = self.item_mut(&id) else {
            if self.ended_tasks.len() >= MAX_ENDED_TASKS {
                self.ended_tasks.remove(0);
            }
            self.ended_tasks.push(task.to_owned());
            return None;
        };
        if item.status == WorkStatus::Active {
            item.status = match status {
                "completed" => WorkStatus::Done,
                "failed" => WorkStatus::Failed,
                _ => WorkStatus::Cancelled,
            };
            item.finished = Some(ts.max(item.started));
            item.doing = None;
        }
        Some(id)
    }

    fn close_shells_of(&mut self, parent: &str, ts: i64) {
        let mut closed = Vec::new();
        for item in self.work.iter_mut().filter(|item| {
            item.source == WorkSource::Shell
                && item.status == WorkStatus::Active
                && item.parent.as_deref() == Some(parent)
        }) {
            item.status = WorkStatus::Cancelled;
            item.finished = Some(ts.max(item.started));
            item.doing = None;
            if let Some(task) = item.id.strip_prefix("b:") {
                closed.push(task.to_owned());
            }
        }
        self.deadlines.retain(|d| !closed.contains(&d.task));
    }

    fn delivered_later(&self, ts: i64) -> bool {
        self.turn.is_none() && self.idle_since.is_some_and(|idle| idle <= ts)
    }

    pub fn overdue(&self, now: i64) -> Vec<String> {
        self.work
            .iter()
            .filter(|item| item.source == WorkSource::Shell && item.status == WorkStatus::Active)
            .filter_map(|item| {
                let task = item.id.strip_prefix("b:")?;
                let until = self
                    .deadlines
                    .iter()
                    .find(|d| d.task == task)
                    .map_or(item.started.saturating_add(BACKGROUND_MAX_MS), |d| d.until);
                (until <= now).then(|| task.to_owned())
            })
            .collect()
    }

    fn existing_work_of(&self, agent: Option<&str>) -> Option<String> {
        agent
            .and_then(|agent| {
                self.work
                    .iter()
                    .rev()
                    .find(|item| item.agent.as_deref() == Some(agent))
                    .map(|item| item.id.clone())
            })
            .or_else(|| self.turn.clone())
    }

    fn work_of(&mut self, agent: Option<&str>, ts: i64) -> String {
        match (self.existing_work_of(agent), agent) {
            (Some(work), _) => work,
            (None, Some(agent)) if self.turns > 0 => self.adopt_subagent(agent, None, ts),
            (None, _) => self.start_turn(ts, ""),
        }
    }

    fn adopt_subagent(&mut self, agent: &str, kind: Option<&String>, ts: i64) -> String {
        let parent = match self.existing_work_of(None) {
            Some(turn) => turn,
            None => match self
                .work
                .iter()
                .rev()
                .find(|item| item.source == WorkSource::Turn)
            {
                Some(turn) => turn.id.clone(),
                None => self.start_turn(ts, ""),
            },
        };
        self.subagents += 1;
        let work = format!("a:{agent}");
        self.push_work(WorkItem {
            id: work.clone(),
            parent: Some(parent),
            source: WorkSource::Subagent,
            title: kind.cloned().unwrap_or_else(|| "subagent".to_owned()),
            status: WorkStatus::Active,
            agent: Some(agent.to_owned()),
            kind: kind.cloned(),
            started: ts,
            finished: None,
            tools: 0,
            tool_errors: 0,
            tool_ms: 0,
            tokens: None,
            doing: None,
        });
        work
    }

    fn item_mut(&mut self, id: &str) -> Option<&mut WorkItem> {
        self.work.iter_mut().rev().find(|item| item.id == id)
    }

    fn push_work(&mut self, item: WorkItem) {
        self.work.push(item);
        while self.work.len() > MAX_WORK {
            let Some(at) = self
                .work
                .iter()
                .position(|item| item.status != WorkStatus::Active)
            else {
                break;
            };
            self.work.remove(at);
        }
    }

    fn plan_mut(&mut self, owner: Option<String>, source: &str, ts: i64) -> &mut Plan {
        let at = match self.plans.iter().position(|p| p.owner == owner) {
            Some(at) => at,
            None => {
                if self.plans.len() >= 32 {
                    self.plans
                        .remove(usize::from(self.plans[0].owner.is_none()));
                }
                self.plans.push(Plan {
                    owner,
                    source: source.to_owned(),
                    revision: 0,
                    added: 0,
                    dropped: 0,
                    updated: ts,
                    note: None,
                    items: Vec::new(),
                });
                self.plans.len() - 1
            }
        };
        let plan = &mut self.plans[at];
        plan.source = source.to_owned();
        plan.updated = ts;
        plan
    }

    fn count_on_plan(&mut self, agent: Option<&str>) -> Option<String> {
        let plan = self
            .plans
            .iter_mut()
            .find(|p| p.owner.as_deref() == agent)?;
        let entry = plan
            .items
            .iter_mut()
            .find(|i| i.status == ItemStatus::Active)?;
        entry.tools += 1;
        Some(entry.id.clone())
    }

    fn set_plan(
        &mut self,
        owner: Option<String>,
        source: &str,
        steps: &[PlanStep],
        note: Option<String>,
        ts: i64,
    ) {
        let mut next = self.next_item;
        let plan = self.plan_mut(owner, source, ts);
        let mut before = std::mem::take(&mut plan.items);
        let titles_before: Vec<String> = before.iter().map(|i| i.title.clone()).collect();
        let mut added = 0;
        for step in steps.iter().take(MAX_PLAN) {
            let kept = before
                .iter()
                .position(|i| i.title == step.title)
                .map(|at| before.remove(at));
            let mut entry = kept.unwrap_or_else(|| {
                added += 1;
                next += 1;
                PlanEntry {
                    id: format!("p{next}"),
                    title: step.title.clone(),
                    status: ItemStatus::Pending,
                    started: None,
                    finished: None,
                    tools: 0,
                }
            });
            move_to(&mut entry, step.status, ts);
            plan.items.push(entry);
        }
        let titles: Vec<&str> = plan.items.iter().map(|i| i.title.as_str()).collect();
        if titles != titles_before {
            plan.revision += 1;
            plan.added = added;
            plan.dropped = before.len() as u32;
        }
        plan.note = note;
        self.next_item = next;
    }

    fn set_plan_item(
        &mut self,
        owner: Option<String>,
        source: &str,
        id: &str,
        title: Option<&str>,
        status: Option<ItemStatus>,
        ts: i64,
    ) {
        let plan = self.plan_mut(owner, source, ts);
        let id = format!("task:{id}");
        let at = match plan.items.iter().position(|i| i.id == id) {
            Some(at) => at,
            None => {
                if plan.items.len() >= MAX_PLAN {
                    return;
                }
                plan.revision += 1;
                plan.added = 1;
                plan.dropped = 0;
                plan.items.push(PlanEntry {
                    id,
                    title: title.unwrap_or("task").to_owned(),
                    status: ItemStatus::Pending,
                    started: None,
                    finished: None,
                    tools: 0,
                });
                plan.items.len() - 1
            }
        };
        let entry = &mut plan.items[at];
        if let Some(title) = title {
            entry.title = title.to_owned();
        }
        if let Some(status) = status {
            move_to(entry, status, ts);
        }
    }

    pub fn left_running(&self, tool: &str) -> Vec<(String, Option<String>)> {
        self.open
            .iter()
            .filter(|o| o.agent.is_none() && o.name == tool)
            .filter(|o| !self.ended_tasks.contains(&o.id))
            .map(|o| (o.id.clone(), o.summary.clone()))
            .collect()
    }

    pub fn shells_running(&self, tool: &str) -> Vec<String> {
        self.work
            .iter()
            .filter(|item| item.source == WorkSource::Shell && item.status == WorkStatus::Active)
            .filter(|item| item.kind.as_deref() == Some(tool))
            .filter_map(|item| item.id.strip_prefix("b:").map(str::to_owned))
            .collect()
    }

    pub fn knows_command(&self, id: &str) -> bool {
        self.open.iter().any(|o| o.id == id)
            || self
                .item(&format!("b:{id}"))
                .is_some_and(|item| item.status == WorkStatus::Active)
    }

    fn background(&self) -> u32 {
        self.work
            .iter()
            .filter(|item| item.source != WorkSource::Turn && item.status == WorkStatus::Active)
            .count() as u32
    }

    fn shells(&self) -> u32 {
        self.work
            .iter()
            .filter(|item| item.source == WorkSource::Shell && item.status == WorkStatus::Active)
            .count() as u32
    }

    pub fn status(&self) -> (&'static str, i64) {
        let background = self.background();
        let rested = self.idle_since.unwrap_or(self.last_ts);
        if self.ended {
            ("ended", self.last_ts)
        } else if let Some(wait) = &self.wait {
            ("blocked", wait.since)
        } else if let Some(at) = self.compacting {
            ("compacting", at)
        } else if let Some(turn) = self.turn.as_deref().and_then(|id| self.item(id)) {
            ("working", turn.started)
        } else if let Some(ask) = &self.ask {
            ("asking", ask.since)
        } else if self.last_turn_failed {
            ("failed", rested)
        } else if background > 0 {
            ("background", rested)
        } else if self.turns > 0 {
            ("done", rested)
        } else {
            ("idle", self.started.unwrap_or(self.last_ts))
        }
    }

    pub fn snapshot(&self) -> Snapshot {
        let (status, since) = self.status();
        let background = self.background();
        let turn = self
            .turn
            .as_deref()
            .and_then(|id| self.item(id))
            .or_else(|| {
                self.work
                    .iter()
                    .rev()
                    .find(|item| item.source == WorkSource::Turn)
            });
        let children = |turn: &WorkItem| {
            self.work
                .iter()
                .filter(|item| item.source == WorkSource::Subagent)
                .filter(|item| self.turn_of(item) == Some(turn.id.as_str()))
                .collect::<Vec<_>>()
        };
        let subagents = turn.map(children).unwrap_or_default();
        let tool = self
            .open
            .iter()
            .rev()
            .find(|o| o.agent.is_none())
            .or(self.open.last());
        Snapshot {
            host: self.host.clone(),
            session: self.session.clone(),
            seq: self.seq,
            harness: self.harness.clone(),
            conversation: self.conversation.clone(),
            model: self.model.clone(),
            label: self.label.clone(),
            dir: self.dir.clone(),
            links: self.links.clone(),
            continued_by: self.continued_by.clone(),
            status: status.to_owned(),
            since,
            blocked_on: self.wait.as_ref().map(|w| w.reason),
            blocked_tool: self.wait.as_ref().and_then(|w| w.tool.clone()),
            ask: match status {
                "asking" => self.ask.clone(),
                "blocked" if self.dialog.is_some() => self.dialog.clone(),
                "working" => self
                    .ask
                    .clone()
                    .filter(|ask| ask.live)
                    .or_else(|| self.held.clone()),
                _ => self.held.clone(),
            },
            unanswered: self.ask.clone().filter(|_| self.ended),
            started: self.started,
            last_ts: self.last_ts,
            turns: self.turns,
            turn_title: turn.map(|t| t.title.clone()).filter(|t| !t.is_empty()),
            turn_started: turn.map(|t| t.started),
            turn_tools: turn.map_or(0, |t| t.tools)
                + subagents.iter().map(|item| item.tools).sum::<u32>(),
            tool: tool.map(|o| ToolNow {
                name: o.name.clone(),
                summary: o.summary.clone(),
                since: o.ts,
            }),
            open_tools: self.open.len() as u32,
            tools: self.tools,
            tool_errors: self.tool_errors,
            denied: self.denied,
            plan: self
                .plans
                .iter()
                .find(|p| p.owner.is_none())
                .filter(|p| !p.items.is_empty())
                .map(Plan::progress),
            subagents_active: subagents
                .iter()
                .filter(|item| item.status == WorkStatus::Active)
                .count() as u32,
            subagents_total: subagents.len() as u32,
            background,
            shells: self.shells(),
            last_call: self
                .turn
                .is_some()
                .then(|| self.last_call.clone())
                .flatten()
                .filter(|_| tool.is_none_or(|o| o.agent.is_some())),
            context: self.context.clone(),
            usage: self.usage.clone(),
            rate: self.rate.clone(),
            limited_at: self.limited_at,
            errors: self.errors,
            last_error: self.last_error.clone(),
            blocked_ms: self.blocked_ms,
            waits: self.waits,
            awaiting_ms: self.awaiting_ms,
            compactions: self.compactions,
            compacting: self.compacting,
            prompted: self.prompted,
            labels: self.labels.clone(),
        }
    }

    pub fn detail(&self) -> Detail {
        Detail {
            snapshot: self.snapshot(),
            work: self.work.clone(),
            plans: self.plans.clone(),
        }
    }

    pub fn active_plan_item(&self) -> Option<&PlanEntry> {
        self.plans
            .iter()
            .find(|p| p.owner.is_none())
            .and_then(Plan::active)
    }

    fn item(&self, id: &str) -> Option<&WorkItem> {
        self.work.iter().rev().find(|item| item.id == id)
    }

    fn turn_of<'a>(&'a self, item: &'a WorkItem) -> Option<&'a str> {
        let mut at = item;
        for _ in 0..16 {
            if at.source == WorkSource::Turn {
                return Some(&at.id);
            }
            at = self.item(at.parent.as_deref()?)?;
        }
        None
    }
}

fn move_to(entry: &mut PlanEntry, status: ItemStatus, ts: i64) {
    if entry.status == status {
        return;
    }
    match status {
        ItemStatus::Active => {
            entry.started.get_or_insert(ts);
            entry.finished = None;
        }
        ItemStatus::Done | ItemStatus::Cancelled => entry.finished = Some(ts),
        ItemStatus::Pending => entry.finished = None,
    }
    entry.status = status;
}

#[cfg(test)]
mod props;
