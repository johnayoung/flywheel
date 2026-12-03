//! The telemetry event: one observation of what an agent session did.
//!
//! Events are observations, never derived state: the work tree, the plan's
//! progress, and the time spent blocked are folded from them by
//! [`super::reduce`], the same way on the hub that saw them and on a
//! collector they were forwarded to.

use serde::{Deserialize, Serialize};

/// One observation, as stored and as forwarded. `(host, session, seq)`
/// names it: forwarding is at-least-once and a repeat is ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// The hub that observed it (its `hub-id`).
    pub host: String,
    /// The hub session it belongs to.
    pub session: String,
    /// Its place in the session's log, from 1, assigned where observed.
    pub seq: u64,
    /// When it happened (unix milliseconds).
    pub ts: i64,
    /// The subagent it happened in (`None`: the session's main agent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The turn or subagent work item it belongs to (see
    /// [`super::reduce::WorkItem`]), assigned by the reducer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// The declared plan item that was active when it happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(flatten)]
    pub what: What,
    /// The session's fleet status when this event changed it (the
    /// reducer's, so a collector derives the same): what the event log's
    /// state filter matches. Never sent: each hub folds its own.
    #[serde(skip)]
    pub moved: Option<String>,
}

/// An observation before the session's log numbers it.
#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub ts: i64,
    pub agent: Option<String>,
    pub what: What,
}

impl Draft {
    pub fn new(ts: i64, what: What) -> Self {
        Self {
            ts,
            agent: None,
            what,
        }
    }

    pub fn by(mut self, agent: Option<String>) -> Self {
        self.agent = agent;
        self
    }
}

/// How a tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    /// The user interrupted it.
    Interrupted,
    /// A permission rule or the user refused it.
    Denied,
}

/// What a session waits on a person for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    /// A permission prompt.
    Permission,
    /// A question the agent asked.
    Question,
}

/// What kind of hold a session waits on the operator for (see
/// [`crate::holds`]): the axis Needs you groups by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    /// A reply in words, or a command's output.
    NeedsInput,
    /// A yes or no on something the agent wants to do.
    AwaitingApproval,
    /// A harness permission prompt.
    Permission,
    /// A flywheel manual gate.
    Gate,
    /// Spec questions waiting on the operator (answered in the Specs
    /// view).
    Spec,
}

impl HoldKind {
    pub const ALL: [Self; 5] = [
        Self::NeedsInput,
        Self::AwaitingApproval,
        Self::Permission,
        Self::Gate,
        Self::Spec,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NeedsInput => "needs_input",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Permission => "permission",
            Self::Gate => "gate",
            Self::Spec => "spec",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == word)
    }
}

/// What an agent asks the operator for when it ends its turn on them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    /// A reply in words.
    Answer,
    /// A choice between named options.
    Decide,
    /// A command only the operator can run (`sudo`, another machine),
    /// and its output back.
    Run,
    /// Continue the work in a new session, from the prompt it wrote.
    /// Only in logs from before handoffs were kept on the session record
    /// (see [`crate::hub`]'s `propose_handoff`); never recorded now.
    Handoff,
}

impl AskKind {
    pub fn parse(word: &str) -> Self {
        match word.to_ascii_lowercase().as_str() {
            "decide" | "decision" | "choose" => Self::Decide,
            "run" | "command" => Self::Run,
            "handoff" => Self::Handoff,
            _ => Self::Answer,
        }
    }
}

/// How a session is tied to others on its hub (their hub session ids).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionLinks {
    /// The session whose work this one continues (a handoff).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    /// The agent session that opened this one (for a captured run: the
    /// hub session it ran under).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
    /// A run the hub did not start, reported by the user-level capture
    /// hooks (`fw hub capture install`): `claude -p`, an SDK run, a
    /// terminal session. It has no terminal on the hub.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub captured: bool,
    /// The batch its launcher named (`FLYWHEEL_BATCH`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
    /// What its launcher allows the batch to spend, in USD
    /// (`FLYWHEEL_BATCH_BUDGET`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_usd: Option<f64>,
}

impl SessionLinks {
    pub fn is_empty(&self) -> bool {
        self.continues.is_none()
            && self.opened_by.is_none()
            && !self.captured
            && self.batch.is_none()
            && self.budget_usd.is_none()
    }

    /// The rollup a captured run is counted in: its launcher's batch,
    /// else the hub session it ran under, else everything run outside
    /// the hub. `None` for the hub's own sessions.
    pub fn rollup_key(&self) -> Option<String> {
        if !self.captured {
            return None;
        }
        Some(match (&self.batch, &self.opened_by) {
            (Some(batch), _) => format!("batch:{batch}"),
            (None, Some(parent)) => format!("under:{parent}"),
            (None, None) => OUTSIDE_ROLLUP.to_owned(),
        })
    }
}

/// The rollup of captured runs with no batch and no parent session.
pub const OUTSIDE_ROLLUP: &str = "outside";

/// A plan item's status, in the agent's words normalized.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    #[default]
    Pending,
    Active,
    Done,
    Cancelled,
}

impl ItemStatus {
    /// From an agent's own word (`in_progress`, `completed`, ...).
    pub fn parse(word: &str) -> Self {
        match word.to_ascii_lowercase().as_str() {
            "in_progress" | "in-progress" | "active" | "doing" | "started" | "working" => {
                Self::Active
            }
            "completed" | "complete" | "done" | "finished" => Self::Done,
            "cancelled" | "canceled" | "deleted" | "skipped" | "dropped" => Self::Cancelled,
            _ => Self::Pending,
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Active)
    }
}

/// One item of a plan as the agent declared it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default)]
    pub status: ItemStatus,
}

/// What was observed. The names are shared with `flywheel-agents`'
/// normalized events where the two overlap (no crate dependency).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "body")]
pub enum What {
    #[serde(rename = "session.started")]
    SessionStarted {
        /// `claude` or `codex`.
        harness: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// The session's name on its hub, and the directory it runs in
        /// (what a collector shows for a session it does not own).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
        /// The sessions it is tied to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        links: Option<SessionLinks>,
        /// Why the agent reported a start (Claude Code's `SessionStart`
        /// source): `startup` and `resume` are a new process, `clear` and
        /// `compact` the same one going on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    /// A new session took over this one's work (a handoff accepted).
    #[serde(rename = "session.continued")]
    Continued { successor: String },
    /// An end was asked for (`end_session`, `replace_session`): by whom
    /// (a session id, or `operator`), how, and how many queued messages it
    /// set aside. On the asker's log, `target` names the session.
    #[serde(rename = "session.end_requested")]
    EndRequested {
        by: String,
        mode: String,
        #[serde(default)]
        dropped: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// An end in progress was called off (its deadline passed, the
    /// operator cancelled it, a successor did not start).
    #[serde(rename = "session.end_cancelled")]
    EndCancelled {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// The session was ended: by whom, the processes that went with it
    /// (`pid command`), the work left in its directory, its successor.
    #[serde(rename = "session.ended")]
    Ended {
        by: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        killed: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dirty: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        successor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    /// A replacement took over this session's work (it then ended).
    #[serde(rename = "session.replaced")]
    Replaced { successor: String },
    /// Control of the session passed to another (`give_session`).
    #[serde(rename = "session.owner_changed")]
    OwnerChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        to: String,
        by: String,
    },
    /// The hub relaunched it in place, resuming its conversation (`why`:
    /// after an upgrade); `error`: the relaunch failed and it stays exited.
    #[serde(rename = "session.relaunched")]
    Relaunched {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A sender took back queued messages it had sent (`cancel_message`).
    #[serde(rename = "queue.cancelled")]
    QueueCancelled { by: String, items: u32 },
    #[serde(rename = "session.finished")]
    SessionFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// Who ended it (a session's id, or `operator`), when it was ended
        /// on purpose rather than exiting on its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// A prompt was submitted: the agent starts working on it.
    #[serde(rename = "turn.started")]
    TurnStarted {
        title: String,
        /// The prompt was relayed, not the operator's answer: a worker's
        /// message, a watch, a hub notice, a background task's result. It
        /// answers nothing the session asked.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relayed: bool,
        /// The agent session whose message (`message_session`) it is: its id.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        /// That message said no reply is needed (`fyi`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fyi: bool,
    },
    #[serde(rename = "turn.finished")]
    TurnFinished {
        /// The end of the turn's closing message, scrubbed and capped
        /// (see [`super::summary::ending`]): what the agent left the
        /// operator with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ending: Option<String>,
        /// The session whose no-reply message (`fyi`) started the turn,
        /// when the turn did no work of its own: an acknowledgement, which
        /// wakes none of that session's watches.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quiet_for: Option<String>,
    },
    /// The turn ended on an error (an API failure, a rate limit).
    #[serde(rename = "turn.failed")]
    TurnFailed {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "tool.started")]
    ToolStarted {
        /// The agent's id for the call: pairs it with its finish.
        id: String,
        name: String,
        /// What it acts on, scrubbed and capped (see [`super::summary`]).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        /// The subagent type a subagent-spawning call asks for.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<String>,
    },
    #[serde(rename = "tool.finished")]
    ToolFinished {
        id: String,
        name: String,
        /// What the call acted on, as its start said (the reducer copies
        /// it here, so a finished call is whole on its own).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        outcome: Outcome,
        /// The agent's own measure (permission prompts excluded); else
        /// the reducer measures start to finish.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Tokens a subagent-spawning call's subagent used.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
    },
    /// The agent declared what it needs from the operator (the hub's
    /// `ask_operator` tool); it holds once the turn ends, until the next
    /// prompt.
    #[serde(rename = "ask")]
    Asked {
        kind: AskKind,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
        /// The successor's first prompt (`handoff`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        /// The hold's kind, when the agent named one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold: Option<HoldKind>,
        /// What groups it with like asks (the agent's key).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
        /// The answer the agent recommends.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommendation: Option<String>,
        /// What the operator needs to answer it (the agent's words).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        /// The session it concerns.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<String>,
    },
    /// The session started waiting on a person.
    #[serde(rename = "wait.started")]
    WaitStarted {
        reason: WaitReason,
        /// The tool the prompt is about.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
    #[serde(rename = "subagent.started")]
    SubagentStarted {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    /// A subagent run ended: on its own, or `stopped` (its agent stopped it
    /// with `TaskStop`; no `SubagentStop` follows).
    #[serde(rename = "subagent.finished")]
    SubagentFinished {
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stopped: bool,
    },
    /// The agent declared (or rewrote) its whole plan.
    #[serde(rename = "plan.set")]
    PlanSet {
        /// Where it was declared: `todo`, `codex`, `declared` (the hub's
        /// own progress tool).
        source: String,
        items: Vec<PlanStep>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// One plan item was created or changed (id-based task tools).
    #[serde(rename = "plan.item")]
    PlanItem {
        source: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ItemStatus>,
    },
    /// How full the context window is after the last response.
    #[serde(rename = "context.usage")]
    ContextUsage {
        used: u64,
        window: u64,
        /// False when the window size is assumed from the model's name.
        #[serde(default = "yes")]
        exact: bool,
    },
    /// The session's token and cost totals so far.
    #[serde(rename = "usage")]
    Usage {
        input: u64,
        output: u64,
        #[serde(default)]
        cache_read: u64,
        #[serde(default)]
        cache_write: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// The account's rate-limit gauge for one window.
    #[serde(rename = "rate.limit")]
    RateLimit {
        /// `five_hour`, `seven_day`, or the agent's own name for it.
        window: String,
        used_pct: f64,
        /// Unix seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<i64>,
    },
    /// A request was refused for the rate limit.
    #[serde(rename = "rate.limited")]
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// The conversation was compacted (`phase`: `pre` or `post`).
    #[serde(rename = "compact")]
    Compact {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
    },
    /// Something the hub announced (a plugin lifecycle event such as
    /// `review.merged`, `queue.delivered`, `decision.made`): stored under
    /// its own name as the kind, with its payload as the body.
    #[serde(rename = "hub")]
    Hub {
        event: String,
        #[serde(default)]
        data: serde_json::Value,
    },
    /// The session's labels changed (see [`crate::labels`]): each key
    /// set to its new value (`null`: unset), and what it held before.
    #[serde(rename = "labels.changed")]
    LabelsChanged {
        set: crate::labels::Change,
        #[serde(default)]
        before: crate::labels::Change,
    },
}

fn yes() -> bool {
    true
}

impl What {
    /// The event's kind as stored (`tool.started`, ...).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::SessionStarted { .. } => "session.started",
            Self::Continued { .. } => "session.continued",
            Self::EndRequested { .. } => "session.end_requested",
            Self::EndCancelled { .. } => "session.end_cancelled",
            Self::Ended { .. } => "session.ended",
            Self::Replaced { .. } => "session.replaced",
            Self::OwnerChanged { .. } => "session.owner_changed",
            Self::Relaunched { .. } => "session.relaunched",
            Self::QueueCancelled { .. } => "queue.cancelled",
            Self::SessionFinished { .. } => "session.finished",
            Self::TurnStarted { .. } => "turn.started",
            Self::TurnFinished { .. } => "turn.finished",
            Self::TurnFailed { .. } => "turn.failed",
            Self::ToolStarted { .. } => "tool.started",
            Self::ToolFinished { .. } => "tool.finished",
            Self::Asked { .. } => "ask",
            Self::WaitStarted { .. } => "wait.started",
            Self::SubagentStarted { .. } => "subagent.started",
            Self::SubagentFinished { .. } => "subagent.finished",
            Self::PlanSet { .. } => "plan.set",
            Self::PlanItem { .. } => "plan.item",
            Self::ContextUsage { .. } => "context.usage",
            Self::Usage { .. } => "usage",
            Self::RateLimit { .. } => "rate.limit",
            Self::RateLimited { .. } => "rate.limited",
            Self::Compact { .. } => "compact",
            Self::LabelsChanged { .. } => "labels.changed",
            Self::Hub { .. } => "hub",
        }
    }

    /// A record the hub keeps about a session (its labels), not
    /// something its agent did.
    pub fn is_hub_record(&self) -> bool {
        matches!(self, Self::LabelsChanged { .. } | Self::Hub { .. })
    }

    /// The kind the store keeps: a hub event's own name, else
    /// [`What::kind`].
    pub fn stored_kind(&self) -> &str {
        match self {
            Self::Hub { event, .. } => event,
            other => other.kind(),
        }
    }

    /// The body the store keeps beside [`What::stored_kind`].
    pub fn stored_body(&self) -> serde_json::Value {
        match self {
            Self::Hub { data, .. } => data.clone(),
            other => other.body(),
        }
    }

    /// Back from what the store keeps: a kind this build does not know
    /// as its own is a hub event's name.
    pub fn from_stored(kind: &str, body: serde_json::Value) -> Option<Self> {
        if KINDS.contains(&kind) {
            Self::from_parts(kind, body)
        } else {
            Some(Self::Hub {
                event: kind.to_owned(),
                data: body,
            })
        }
    }

    /// The body alone, as stored beside the kind.
    pub fn body(&self) -> serde_json::Value {
        serde_json::to_value(self)
            .ok()
            .and_then(|mut v| v.get_mut("body").map(serde_json::Value::take))
            .unwrap_or(serde_json::Value::Null)
    }

    /// Back from a stored kind and body.
    pub fn from_parts(kind: &str, body: serde_json::Value) -> Option<Self> {
        serde_json::from_value(serde_json::json!({ "kind": kind, "body": body })).ok()
    }
}

/// Every event kind (documented in `docs/hub/api.md`).
pub const KINDS: &[&str] = &[
    "session.started",
    "session.continued",
    "session.end_requested",
    "session.end_cancelled",
    "session.ended",
    "session.replaced",
    "session.owner_changed",
    "session.relaunched",
    "queue.cancelled",
    "session.finished",
    "turn.started",
    "turn.finished",
    "turn.failed",
    "tool.started",
    "tool.finished",
    "ask",
    "wait.started",
    "subagent.started",
    "subagent.finished",
    "plan.set",
    "plan.item",
    "context.usage",
    "usage",
    "rate.limit",
    "rate.limited",
    "compact",
    "labels.changed",
    "hub",
];
