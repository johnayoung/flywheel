use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub host: String,
    pub session: String,
    pub seq: u64,
    pub ts: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    #[serde(flatten)]
    pub what: What,
    #[serde(skip)]
    pub moved: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Draft {
    pub ts: i64,
    pub(crate) operator_prompt: Option<String>,
    pub agent: Option<String>,
    pub what: What,
}

impl Draft {
    pub fn new(ts: i64, what: What) -> Self {
        Self {
            ts,
            operator_prompt: None,
            agent: None,
            what,
        }
    }

    pub fn by(mut self, agent: Option<String>) -> Self {
        self.agent = agent;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Interrupted,
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitReason {
    Permission,
    Question,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldKind {
    NeedsInput,
    AwaitingApproval,
    Permission,
    Gate,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskKind {
    Answer,
    Decide,
    Run,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskChoice {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionType {
    #[default]
    Choice,
    Multi,
    Confirm,
    Text,
    Output,
}

impl QuestionType {
    pub const ALL: [Self; 5] = [
        Self::Choice,
        Self::Multi,
        Self::Confirm,
        Self::Text,
        Self::Output,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Choice => "choice",
            Self::Multi => "multi",
            Self::Confirm => "confirm",
            Self::Text => "text",
            Self::Output => "output",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.as_str() == word)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextFormat {
    #[default]
    Plain,
    Long,
    Email,
    Url,
    Phone,
    Number,
    Date,
    Path,
}

impl TextFormat {
    pub const ALL: [Self; 8] = [
        Self::Plain,
        Self::Long,
        Self::Email,
        Self::Url,
        Self::Phone,
        Self::Number,
        Self::Date,
        Self::Path,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Long => "long",
            Self::Email => "email",
            Self::Url => "url",
            Self::Phone => "phone",
            Self::Number => "number",
            Self::Date => "date",
            Self::Path => "path",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == word)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskQuestion {
    pub theme: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: QuestionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<TextFormat>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<AskChoice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommended_set: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionLinks {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub captured: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<String>,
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

pub const OUTSIDE_ROLLUP: &str = "outside";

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default)]
    pub status: ItemStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "body")]
pub enum What {
    #[serde(rename = "session.started")]
    SessionStarted {
        harness: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        conversation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        links: Option<SessionLinks>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    #[serde(rename = "session.continued")]
    Continued { successor: String },
    #[serde(rename = "session.end_requested")]
    EndRequested {
        by: String,
        mode: String,
        #[serde(default)]
        dropped: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
    #[serde(rename = "session.end_cancelled")]
    EndCancelled {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
    },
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
    #[serde(rename = "session.replaced")]
    Replaced { successor: String },
    #[serde(rename = "session.owner_changed")]
    OwnerChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        to: String,
        by: String,
    },
    #[serde(rename = "session.relaunched")]
    Relaunched {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "queue.cancelled")]
    QueueCancelled { by: String, items: u32 },
    #[serde(rename = "session.finished")]
    SessionFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    #[serde(rename = "turn.started")]
    TurnStarted {
        title: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relayed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fyi: bool,
    },
    #[serde(rename = "turn.finished")]
    TurnFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ending: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quiet_for: Option<String>,
    },
    #[serde(rename = "turn.failed")]
    TurnFailed {
        error: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "tool.started")]
    ToolStarted {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent: Option<String>,
    },
    #[serde(rename = "tool.finished")]
    ToolFinished {
        id: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        outcome: Outcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
    },
    #[serde(rename = "ask")]
    Asked {
        kind: AskKind,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<AskQuestion>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold: Option<HoldKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recommendation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        about: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        dialog: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        live: bool,
    },
    #[serde(rename = "wait.started")]
    WaitStarted {
        reason: WaitReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
    },
    #[serde(rename = "subagent.started")]
    SubagentStarted {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kind: Option<String>,
    },
    #[serde(rename = "subagent.finished")]
    SubagentFinished {
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stopped: bool,
    },
    #[serde(rename = "background.started")]
    BackgroundStarted {
        task: String,
        tool: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    #[serde(rename = "background.finished")]
    BackgroundFinished {
        task: String,
        status: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queued: bool,
    },
    #[serde(rename = "plan.set")]
    PlanSet {
        source: String,
        items: Vec<PlanStep>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    #[serde(rename = "plan.item")]
    PlanItem {
        source: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ItemStatus>,
    },
    #[serde(rename = "context.usage")]
    ContextUsage {
        used: u64,
        window: u64,
        #[serde(default = "yes")]
        exact: bool,
    },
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
    #[serde(rename = "rate.limit")]
    RateLimit {
        window: String,
        used_pct: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resets_at: Option<i64>,
    },
    #[serde(rename = "rate.limited")]
    RateLimited {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    #[serde(rename = "compact")]
    Compact {
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trigger: Option<String>,
    },
    #[serde(rename = "hub")]
    Hub {
        event: String,
        #[serde(default)]
        data: serde_json::Value,
    },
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
            Self::BackgroundStarted { .. } => "background.started",
            Self::BackgroundFinished { .. } => "background.finished",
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

    pub fn is_hub_record(&self) -> bool {
        matches!(self, Self::LabelsChanged { .. } | Self::Hub { .. })
    }

    pub fn is_hub_action(&self) -> bool {
        self.is_hub_record()
            || matches!(
                self,
                Self::EndRequested { .. }
                    | Self::EndCancelled { .. }
                    | Self::Ended { .. }
                    | Self::OwnerChanged { .. }
                    | Self::Relaunched { .. }
                    | Self::QueueCancelled { .. }
            )
    }

    pub fn stored_kind(&self) -> &str {
        match self {
            Self::Hub { event, .. } => event,
            other => other.kind(),
        }
    }

    pub fn stored_body(&self) -> serde_json::Value {
        match self {
            Self::Hub { data, .. } => data.clone(),
            other => other.body(),
        }
    }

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

    pub fn body(&self) -> serde_json::Value {
        serde_json::to_value(self)
            .ok()
            .and_then(|mut v| v.get_mut("body").map(serde_json::Value::take))
            .unwrap_or(serde_json::Value::Null)
    }

    pub fn from_parts(kind: &str, body: serde_json::Value) -> Option<Self> {
        serde_json::from_value(serde_json::json!({ "kind": kind, "body": body })).ok()
    }
}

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
    "background.started",
    "background.finished",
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
