#[cfg(doc)]
use super::ACK_TIMEOUT;
use super::{EVENT_TEXT_CHARS, ItemState, QueueItem, SETTLE, SessionQueue, When};
use crate::pty::ExitInfo;
use crate::status::{AgentStatus, State, StatusView};
use chrono::{DateTime, Utc};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Presence {
    Ready,
    Starting(&'static str),
    Gone(String),
}

#[derive(Debug, Clone)]
pub(crate) struct Facts {
    pub now: DateTime<Utc>,
    pub presence: Presence,
    pub status: Option<StatusView>,
    pub typed_ago: Option<Duration>,
    pub draft: usize,
    pub editing: bool,
    pub screen: Option<String>,
    pub quiet: Duration,
    pub ack: Duration,
    pub owner: Option<String>,
    pub steering: Option<Steering>,
    pub prompted: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Submit {
    Enter,
    SendNow,
}

impl Submit {
    pub(crate) fn bytes(self) -> &'static [u8] {
        match self {
            Self::Enter => b"\r",
            Self::SendNow => b"\x18\x13",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Steering {
    pub lead: Option<String>,
    pub plain: Option<Submit>,
    pub urgent: Option<Submit>,
}

pub(crate) fn mid_turn_key(item: &QueueItem, facts: &Facts) -> Option<Submit> {
    let steering = facts.steering.as_ref()?;
    if item.when != When::Done || item.watch.is_some() {
        return None;
    }
    let from = item.from.as_deref()?;
    if item.priority {
        steering.urgent
    } else if steering.lead.as_deref() == Some(from) {
        steering.plain
    } else {
        None
    }
}

pub(super) fn taken_up(queue: &SessionQueue, facts: &Facts, status: &StatusView) -> bool {
    let Some(last) = queue.last_delivered_at else {
        return true;
    };
    facts.prompted.is_some_and(|at| at >= last) || (!queue.mid_turn && status.since > last)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Deliver(String),
    Wait(String),
    Stall(String),
    NoteBlocked { item: String, at: DateTime<Utc> },
}

fn secs(d: Duration) -> u64 {
    d.as_secs() + u64::from(d.subsec_millis() >= 500)
}

pub(crate) fn decide(queue: &SessionQueue, facts: &Facts) -> Decision {
    let wait = |why: &str| Decision::Wait(why.to_owned());
    if let Some(stall) = &queue.stalled {
        return Decision::Wait(format!("stalled: {}", stall.reason));
    }
    if queue.paused {
        return wait("paused");
    }
    let Some(head) = queue.head() else {
        return wait("nothing queued");
    };
    if matches!(head.state, ItemState::Sending { .. }) {
        return wait("being delivered");
    }
    match &facts.presence {
        Presence::Gone(why) => return Decision::Stall(why.clone()),
        Presence::Starting(why) => return wait(why),
        Presence::Ready => {}
    }
    let Some(status) = &facts.status else {
        return wait("waiting for the agent to report a status");
    };
    match status.status {
        AgentStatus::Blocked => {
            if head.when == When::BlockedCleared && head.blocked_at.is_none() {
                return Decision::NoteBlocked {
                    item: head.id.clone(),
                    at: status.since,
                };
            }
            return wait("blocked on a prompt: never sent until it is answered");
        }
        AgentStatus::Working => {
            if mid_turn_key(head, facts).is_none() {
                return wait("working: waiting for its turn to finish");
            }
            if status.state == State::Compacting {
                return wait("compacting its context: waiting until it is done");
            }
            if !taken_up(queue, facts, status) {
                return wait(
                    "working: waiting for it to take up the last message sent into its turn",
                );
            }
            return guarded(head, facts);
        }
        AgentStatus::Unknown => return wait("waiting for the agent to report a status"),
        AgentStatus::Done | AgentStatus::Idle => {}
    }
    if let Some(last) = queue.last_delivered_at
        && !taken_up(queue, facts, status)
    {
        let ago = (facts.now - last).to_std().unwrap_or_default();
        if ago >= facts.ack {
            return Decision::Stall(format!(
                "the agent did not start a turn in the {}s after the last delivered prompt",
                facts.ack.as_secs()
            ));
        }
        return wait("waiting for the agent to take up the last delivered prompt");
    }
    if head.when == When::Idle && status.status != AgentStatus::Idle {
        return wait("finished: waiting until someone has looked at its answer (idle)");
    }
    if head.when == When::BlockedCleared {
        match head.blocked_at {
            None => return wait("waiting for the agent to block on a prompt (blocked-cleared)"),
            Some(at) if status.since <= at => {
                return wait("waiting for the turn after the block to finish (blocked-cleared)");
            }
            Some(_) => {}
        }
    }
    let rested = (facts.now - status.since).to_std().unwrap_or_default();
    if rested < SETTLE {
        return wait("just finished: settling");
    }
    guarded(head, facts)
}

fn guarded(head: &QueueItem, facts: &Facts) -> Decision {
    let wait = |why: &str| Decision::Wait(why.to_owned());
    if let Some(owner) = &facts.owner {
        return Decision::Wait(format!("{owner} is using the session"));
    }
    if let Some(ago) = facts.typed_ago
        && ago < facts.quiet
    {
        return Decision::Wait(format!(
            "someone typed {}s ago: waiting for {}s without typing",
            secs(ago),
            facts.quiet.as_secs()
        ));
    }
    if facts.draft > 0 {
        return Decision::Wait(format!(
            "{} character{} typed into its input never sent: send or clear them (Ctrl-U), then it goes",
            facts.draft,
            if facts.draft == 1 { "" } else { "s" }
        ));
    }
    if facts.editing {
        return wait("the next prompt is open in an editor");
    }
    if let Some(why) = &facts.screen {
        return Decision::Wait(why.clone());
    }
    Decision::Deliver(head.id.clone())
}

pub(crate) fn unacked(queue: &SessionQueue, facts: &Facts) -> Option<Option<String>> {
    if queue.stalled.is_some()
        || queue.paused
        || queue
            .items
            .iter()
            .any(|i| matches!(i.state, ItemState::Sending { .. }))
        || facts.presence != Presence::Ready
    {
        return None;
    }
    let last = queue.last_delivered_at?;
    let status = facts.status.as_ref()?;
    if !matches!(status.status, AgentStatus::Done | AgentStatus::Idle)
        || taken_up(queue, facts, status)
    {
        return None;
    }
    if (facts.now - last).to_std().unwrap_or_default() < facts.ack {
        return None;
    }
    let item = queue
        .items
        .iter()
        .filter_map(|i| match i.state {
            ItemState::Delivered { delivered_at, .. } if delivered_at == last => Some(i.id.clone()),
            _ => None,
        })
        .next_back();
    Some(item)
}

pub(crate) fn exit_text(exit: &ExitInfo) -> String {
    match (&exit.signal, exit.code) {
        (Some(signal), _) => format!("killed by {signal}"),
        (None, Some(code)) => format!("exit code {code}"),
        (None, None) => "exit code unknown".to_owned(),
    }
}

fn one_line(text: &str, max: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((cut, _)) => format!("{}...", &flat[..cut]),
        None => flat,
    }
}

pub(crate) fn event_text(text: &str) -> String {
    one_line(text, EVENT_TEXT_CHARS)
}

pub(crate) fn event_item(
    item: &QueueItem,
    delivered_at: Option<DateTime<Utc>>,
) -> serde_json::Value {
    serde_json::json!({
        "id": item.id,
        "text": event_text(&item.text),
        "bytes": item.text.len(),
        "when": item.when,
        "added_at": item.added_at,
        "delivered_at": delivered_at,
    })
}

pub(crate) fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
