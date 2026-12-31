use crate::state::StateError;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Duration;

mod api;
mod deciding;
mod delivery;
pub(crate) mod input_line;
mod runtime;

pub use api::Delivery;
pub(crate) use deciding::{Presence, Steering, Submit, event_item, event_text};
pub use runtime::{EDIT_LEASE, QueueRuntime, SessionHold, TypingExport};

pub const MAX_PENDING: usize = 50;
pub const MAX_DELIVERED_KEPT: usize = 20;
pub const MAX_TOPIC_CHARS: usize = 64;
pub const MAX_TOPICS_SEEN: usize = 256;
pub const MAX_TEXT_BYTES: usize = 64 * 1024;
pub const DEFAULT_TYPING_QUIET: Duration = Duration::from_secs(8);
pub const MIN_TYPING_QUIET: Duration = Duration::from_secs(1);
pub const MAX_TYPING_QUIET: Duration = Duration::from_secs(600);
pub const SETTLE: Duration = Duration::from_millis(1500);
pub const ACK_TIMEOUT: Duration = Duration::from_secs(120);
const TICK: Duration = Duration::from_millis(250);
const EVENT_TEXT_CHARS: usize = 2000;
const RECONCILE_SKEW: chrono::Duration = chrono::Duration::seconds(5);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum When {
    #[default]
    Done,
    Idle,
    BlockedCleared,
}

impl When {
    pub const ALL: [Self; 3] = [Self::Done, Self::Idle, Self::BlockedCleared];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Idle => "idle",
            Self::BlockedCleared => "blocked-cleared",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL
            .into_iter()
            .find(|w| w.as_str() == raw)
            .ok_or_else(|| format!("unknown trigger {raw:?}: done, idle, or blocked-cleared"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ItemState {
    Pending,
    Sending {
        sending_at: DateTime<Utc>,
    },
    Delivered {
        delivered_at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        reconciled: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub when: When,
    pub added_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub priority: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(flatten)]
    pub state: ItemState,
}

impl QueueItem {
    pub fn is_delivered(&self) -> bool {
        matches!(self.state, ItemState::Delivered { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stall {
    pub at: DateTime<Utc>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionQueue {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<Stall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mid_turn: bool,
    #[serde(default)]
    pub items: Vec<QueueItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resent: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub topics_seen: BTreeMap<String, TopicSeen>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicSeen {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
    pub delivered_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supersede {
    None,
    Replaced {
        item: String,
        place: usize,
        was: Vec<String>,
    },
    AfterRead {
        at: DateTime<Utc>,
    },
}

pub fn topic_key(sender: Option<&str>, topic: &str) -> String {
    format!("{}\u{1f}{topic}", sender.unwrap_or("operator"))
}

fn is_on_topic(item: &QueueItem, sender: Option<&str>, topic: &str) -> bool {
    item.from.as_deref() == sender && item.watch.is_none() && item.topic.as_deref() == Some(topic)
}

pub fn validate_topic(raw: &str) -> Result<String, StateError> {
    let topic = raw.trim();
    let ok = !topic.is_empty()
        && topic.chars().count() <= MAX_TOPIC_CHARS
        && topic
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'));
    if ok {
        Ok(topic.to_owned())
    } else {
        Err(StateError::Invalid(format!(
            "topic {topic:?}: 1-{MAX_TOPIC_CHARS} characters of letters, digits, and . _ : / -"
        )))
    }
}

pub fn superseded_line(topic: &str, at: DateTime<Utc>) -> String {
    format!(
        "superseded: {topic} (replaces the message on this topic delivered at {}; act on this one)",
        at.format("%H:%M UTC")
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Joined {
    Appended { item: String },
    Repeat { item: String },
}

pub const JOINED_LINE: &str = "-- and then, from the same session:";

impl SessionQueue {
    pub fn join_unread(&mut self, sender: &str, text: &str) -> Option<Joined> {
        let (head, body) = text.split_once("\n\n").unwrap_or(("", text));
        let item = self.items.iter_mut().rev().find(|i| {
            matches!(i.state, ItemState::Pending)
                && i.from.as_deref() == Some(sender)
                && i.topic.is_none()
                && !i.priority
                && i.watch.is_none()
                && i.when == When::Done
        })?;
        let separator = format!("\n\n{JOINED_LINE}\n\n");
        let repeat = item.text.split(separator.as_str()).any(|part| {
            let part = part.trim();
            part == body.trim()
                || part
                    .split_once("\n\n")
                    .is_some_and(|(_, rest)| rest.trim() == body.trim())
        });
        if repeat {
            return Some(Joined::Repeat {
                item: item.id.clone(),
            });
        }
        let addition = if !head.is_empty() && item.text.starts_with(head) {
            body
        } else {
            text
        };
        let joined = format!("{}\n\n{JOINED_LINE}\n\n{addition}", item.text.trim_end());
        if joined.len() > MAX_TEXT_BYTES {
            return None;
        }
        item.text = joined;
        Some(Joined::Appended {
            item: item.id.clone(),
        })
    }

    pub fn retry(&mut self) {
        self.stalled = None;
        self.last_delivered_at = None;
        self.mid_turn = false;
    }

    pub fn is_vacant(&self) -> bool {
        self.items.is_empty()
            && !self.paused
            && self.stalled.is_none()
            && self.last_delivered_at.is_none()
            && self.topics_seen.is_empty()
    }

    pub(crate) fn note_topic(
        &mut self,
        sender: Option<&str>,
        topic: &str,
        item: Option<&str>,
        at: DateTime<Utc>,
    ) {
        self.topics_seen.insert(
            topic_key(sender, topic),
            TopicSeen {
                item: item.map(str::to_owned),
                delivered_at: at,
            },
        );
        while self.topics_seen.len() > MAX_TOPICS_SEEN {
            let oldest = self
                .topics_seen
                .iter()
                .min_by_key(|(_, seen)| seen.delivered_at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => self.topics_seen.remove(&key),
                None => break,
            };
        }
    }

    pub(crate) fn topic_read_at(&self, sender: Option<&str>, topic: &str) -> Option<DateTime<Utc>> {
        let mine = |i: &QueueItem| is_on_topic(i, sender, topic);
        let sending = self.items.iter().find_map(|i| match i.state {
            ItemState::Sending { sending_at } if mine(i) => Some(sending_at),
            _ => None,
        });
        let delivered = self.items.iter().rev().find_map(|i| match i.state {
            ItemState::Delivered { delivered_at, .. } if mine(i) => Some(delivered_at),
            _ => None,
        });
        let seen = self
            .topics_seen
            .get(&topic_key(sender, topic))
            .map(|s| s.delivered_at);
        sending.or(delivered).or(seen)
    }

    pub(crate) fn supersede(
        &mut self,
        sender: Option<&str>,
        topic: &str,
        priority: bool,
        compose: impl FnOnce(Option<DateTime<Utc>>) -> String,
    ) -> Supersede {
        let read_at = self.topic_read_at(sender, topic);
        let pending: Vec<String> = self
            .items
            .iter()
            .filter(|i| is_on_topic(i, sender, topic) && matches!(i.state, ItemState::Pending))
            .map(|i| i.id.clone())
            .collect();
        let Some((keep, rest)) = pending.split_first() else {
            return match read_at {
                Some(at) => Supersede::AfterRead { at },
                None => Supersede::None,
            };
        };
        let was: Vec<String> = pending
            .iter()
            .filter_map(|id| self.items.iter().find(|i| &i.id == id))
            .map(|i| i.text.clone())
            .collect();
        self.items.retain(|i| !rest.contains(&i.id));
        let text = compose(read_at);
        let raise = self.item_mut(keep).is_some_and(|item| {
            item.text = text;
            item.added_at = Utc::now();
            let raise = priority && !item.priority;
            item.priority |= priority;
            raise
        });
        if raise && let Some(at) = self.items.iter().position(|i| &i.id == keep) {
            let item = self.items.remove(at);
            self.insert_pending(item);
        }
        let place = self
            .waiting()
            .position(|i| &i.id == keep)
            .map_or(1, |at| at + 1);
        Supersede::Replaced {
            item: keep.clone(),
            place,
            was,
        }
    }

    pub fn waiting(&self) -> impl Iterator<Item = &QueueItem> {
        self.items.iter().filter(|i| !i.is_delivered())
    }

    pub(crate) fn waiting_answer(&self, text: &str, since: i64) -> Option<&QueueItem> {
        self.waiting()
            .filter(|i| {
                i.from.is_none() && i.watch.is_none() && i.added_at.timestamp_millis() >= since
            })
            .max_by_key(|i| i.added_at)
            .filter(|newest| newest.text == text)
    }

    pub fn pending_count(&self) -> usize {
        self.waiting().count()
    }

    pub fn head(&self) -> Option<&QueueItem> {
        self.waiting().next()
    }

    fn head_mut(&mut self) -> Option<&mut QueueItem> {
        self.items.iter_mut().find(|i| !i.is_delivered())
    }

    fn item_mut(&mut self, id: &str) -> Option<&mut QueueItem> {
        self.items.iter_mut().find(|i| i.id == id)
    }

    fn trim_history(&mut self) {
        let delivered = self.items.iter().filter(|i| i.is_delivered()).count();
        let mut drop = delivered.saturating_sub(MAX_DELIVERED_KEPT);
        self.items.retain(|i| {
            if drop > 0 && i.is_delivered() {
                drop -= 1;
                false
            } else {
                true
            }
        });
    }

    pub(crate) fn insert_pending(&mut self, item: QueueItem) {
        let old_head = self.head().map(|i| i.id.clone());
        let at = if item.priority {
            self.items
                .iter()
                .position(|i| matches!(i.state, ItemState::Pending) && !i.priority)
                .unwrap_or(self.items.len())
        } else {
            self.items.len()
        };
        self.items.insert(at, item);
        self.settle_order();
        if let Some(old) = old_head
            && self.head().is_some_and(|h| h.id != old)
            && let Some(item) = self.item_mut(&old)
        {
            item.blocked_at = None;
        }
    }

    fn settle_order(&mut self) {
        let (mut delivered, waiting): (Vec<QueueItem>, Vec<QueueItem>) =
            std::mem::take(&mut self.items)
                .into_iter()
                .partition(QueueItem::is_delivered);
        delivered.sort_by_key(|i| match i.state {
            ItemState::Delivered { delivered_at, .. } => delivered_at,
            _ => i.added_at,
        });
        delivered.extend(waiting);
        self.items = delivered;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueBrief {
    pub pending: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled: Option<Stall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_when: Option<When>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemView {
    #[serde(flatten)]
    pub item: QueueItem,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueueView {
    pub session_id: String,
    pub session: String,
    pub paused: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled: Option<Stall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_delivered_at: Option<DateTime<Utc>>,
    pub pending: usize,
    pub items: Vec<ItemView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<String>,
    pub typing_quiet_secs: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub watches: Vec<crate::watch::Watch>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewItem {
    pub text: String,
    #[serde(default)]
    pub when: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ItemEdit {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub when: Option<String>,
}

pub fn parse_quiet(raw: &str) -> Result<Duration, String> {
    let text = raw.trim().to_ascii_lowercase();
    let secs = if let Ok(n) = text.parse::<u64>() {
        n
    } else {
        let mut total: u64 = 0;
        let mut digits = String::new();
        for c in text.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
                continue;
            }
            let unit = match c {
                's' => 1,
                'm' => 60,
                _ => return Err(format!("bad duration {raw:?}: like 8s, 30s, or 2m")),
            };
            let n: u64 = digits
                .parse()
                .map_err(|_| format!("bad duration {raw:?}: a number comes before each unit"))?;
            digits.clear();
            total = total.saturating_add(n.saturating_mul(unit));
        }
        if !digits.is_empty() {
            return Err(format!("bad duration {raw:?}: the last number has no unit"));
        }
        total
    };
    let quiet = Duration::from_secs(secs);
    if quiet < MIN_TYPING_QUIET || quiet > MAX_TYPING_QUIET {
        return Err(format!(
            "{} is outside {}s..={}s",
            crate::share::format_ttl(quiet),
            MIN_TYPING_QUIET.as_secs(),
            MAX_TYPING_QUIET.as_secs()
        ));
    }
    Ok(quiet)
}

pub fn validate_text(raw: &str) -> Result<String, StateError> {
    let text = raw.trim_end_matches([' ', '\t', '\n', '\r']);
    if text.trim().is_empty() {
        return Err(StateError::Invalid(
            "nothing to queue: the prompt is empty".into(),
        ));
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(StateError::Invalid(format!(
            "the prompt is {} bytes; at most {MAX_TEXT_BYTES} are queued",
            text.len()
        )));
    }
    Ok(text.to_owned())
}

fn parse_when(raw: Option<&str>) -> Result<When, StateError> {
    raw.filter(|w| !w.trim().is_empty())
        .map_or(Ok(When::Done), When::parse)
        .map_err(StateError::Invalid)
}

#[cfg(test)]
mod tests;
