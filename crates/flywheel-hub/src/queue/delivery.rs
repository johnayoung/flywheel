//! Delivery: reconcile what a dead hub left `sending`, the tick, stalls
//! and the paste itself.

use super::deciding::{Decision, Submit, decide, event_item, mid_turn_key, normalized, taken_up};
use super::runtime::Delivering;
use super::{ItemState, RECONCILE_SKEW, SessionQueue, Stall, TICK};
use crate::agentlog::{self, Event, Role};
use crate::hub::Hub;
use crate::state::SessionRecord;
use crate::status::AgentStatus;
use chrono::{DateTime, Utc};
use std::sync::Arc;
use std::sync::atomic::Ordering;

impl Hub {
    /// The queue's start: settle items a dead hub left `sending`, then
    /// look at the queues every [`TICK`] while any has an item to send,
    /// until the hub stops. With none (or while paused) it sleeps until a
    /// queue changes or the gate does. Once per hub; a live handoff's new
    /// hub starts it at commit.
    pub(crate) fn start_queues(self: &Arc<Self>) {
        if self.queue_runtime().started.swap(true, Ordering::SeqCst) {
            return;
        }
        self.reconcile_queues();
        self.start_watches();
        self.start_loops();
        self.start_leases();
        self.start_budget();
        self.start_sweep();
        let weak = Arc::downgrade(self);
        let wakeup = Arc::clone(&self.queue_runtime().wakeup);
        let spawned = std::thread::Builder::new()
            .name("hub-queue".into())
            .spawn(move || {
                // Waits never hold the hub: dropping it closes the wakeup.
                let mut wait = Some(TICK);
                while wakeup.wait(wait) {
                    let Some(hub) = weak.upgrade() else {
                        break;
                    };
                    if hub.queue_runtime().is_stopped() {
                        break;
                    }
                    // Ends in progress are driven here too: they wait on
                    // the same turn boundaries the queue does.
                    let sending = !hub.queue_runtime().is_paused() && {
                        // First: a session due a relaunch after an upgrade
                        // goes before its queue delivers again.
                        let relaunching = hub.relaunch_tick();
                        let acking = hub.ack_tick();
                        let queued = hub.queue_tick();
                        let ending = hub.endings_tick();
                        relaunching || acking || queued || ending
                    };
                    wait = sending.then_some(TICK);
                }
            });
        if let Err(e) = spawned {
            eprintln!("fw hub: prompt queues are off: cannot start their thread: {e}");
        }
    }

    /// Items left `sending` by a hub that stopped mid-delivery: delivered
    /// when the agent's transcript has the text as a user message from
    /// then on (never typed again), else back to pending (sent again).
    fn reconcile_queues(&self) {
        let sending: Vec<(String, String, String, DateTime<Utc>)> = self
            .store()
            .queues()
            .iter()
            .flat_map(|(sid, q)| {
                q.items.iter().filter_map(move |i| match i.state {
                    ItemState::Sending { sending_at } => {
                        Some((sid.clone(), i.id.clone(), i.text.clone(), sending_at))
                    }
                    _ => None,
                })
            })
            .collect();
        for (sid, item_id, text, sending_at) in sending {
            let record = self.store().session(&sid).ok().cloned();
            let found = record
                .as_ref()
                .is_some_and(|r| self.transcript_has(r, &text, sending_at));
            let result = self.store().update_queue(&sid, |queue| {
                let mut topic = None;
                if let Some(item) = queue.item_mut(&item_id) {
                    item.state = if found {
                        ItemState::Delivered {
                            delivered_at: sending_at,
                            reconciled: true,
                        }
                    } else {
                        ItemState::Pending
                    };
                    topic = item.topic.clone().map(|t| (item.from.clone(), t));
                }
                if found && let Some((from, topic)) = topic {
                    queue.note_topic(from.as_deref(), &topic, Some(&item_id), sending_at);
                }
                if found && queue.last_delivered_at.is_none_or(|t| t < sending_at) {
                    queue.last_delivered_at = Some(sending_at);
                    queue.mid_turn = false;
                }
                queue.settle_order();
            });
            eprintln!(
                "fw hub: queue {sid}: item {} was being sent when the hub stopped: {}{}",
                &item_id[..item_id.len().min(8)],
                if found {
                    "its transcript has it, so it is marked delivered (not sent again)"
                } else {
                    "its transcript does not have it, so it will be sent again"
                },
                match result {
                    Ok(()) => String::new(),
                    Err(e) => format!(" (not saved: {e})"),
                }
            );
        }
    }

    /// Whether `record`'s agent transcript holds a user message that is
    /// `text` (whitespace runs aside) written from about `since` on.
    fn transcript_has(&self, record: &SessionRecord, text: &str, since: DateTime<Utc>) -> bool {
        let Some((path, format)) = self.command_book().transcript_file(record) else {
            return false;
        };
        let needle = normalized(text);
        let earliest = since - RECONCILE_SKEW;
        let mut tail = agentlog::JsonlTail::new(path);
        let mut found = false;
        let _ = tail.read(None, &mut |read| {
            let agentlog::Read::Line { bytes, start } = read else {
                return;
            };
            if found {
                return;
            }
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
                return;
            };
            let line = agentlog::parse(format, &value, start);
            if let Some(at) = line
                .timestamp
                .as_deref()
                .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                && at.with_timezone(&Utc) < earliest
            {
                return;
            }
            found = line.events.iter().any(|event| match event {
                Event::Text {
                    role: Role::User,
                    parts,
                    ..
                } => {
                    let joined: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
                    // The whole message, not a part of one: a short
                    // prompt ("continue") inside another is not it.
                    normalized(&joined.join("\n")) == needle
                }
                _ => false,
            });
        });
        found
    }

    /// One look at every delivered prompt the agent has not taken up yet;
    /// returns whether any waits (look again in a [`TICK`]). One not
    /// taken up within the ack timeout whose text the agent's transcript
    /// lacks was lost on its way in (a paste the agent never read): it is
    /// sent again, once. Lost again, or in the transcript yet no turn
    /// started, the queue stalls (shown, and the sender's next message
    /// queues behind it rather than vanishing too).
    fn ack_tick(&self) -> bool {
        let waiting: Vec<(SessionQueue, SessionRecord)> = {
            let store = self.store();
            store
                .queues()
                .iter()
                .filter(|(_, q)| q.last_delivered_at.is_some() && q.stalled.is_none())
                .filter_map(|(id, q)| Some((q.clone(), store.session(id).ok()?.clone())))
                .collect()
        };
        let mut any = false;
        for (queue, record) in waiting {
            let facts = self.rest_facts(&record, &queue);
            let resting = facts
                .status
                .as_ref()
                .is_some_and(|s| !taken_up(&queue, &facts, s));
            any |= resting;
            let Some(item) = super::deciding::unacked(&queue, &facts) else {
                continue;
            };
            let lost = item.as_ref().and_then(|id| {
                let it = queue.items.iter().find(|i| &i.id == id)?;
                let ItemState::Delivered { delivered_at, .. } = it.state else {
                    return None;
                };
                let first = queue.resent.as_deref() != Some(id.as_str());
                (first && facts.draft == 0 && !self.transcript_has(&record, &it.text, delivered_at))
                    .then(|| id.clone())
            });
            let secs = facts.ack.as_secs();
            match lost {
                Some(id) => {
                    let saved = self.store().update_queue(&record.id, |q| {
                        if let Some(i) = q.item_mut(&id) {
                            i.state = ItemState::Pending;
                        }
                        q.resent = Some(id.clone());
                        q.last_delivered_at = None;
                        q.mid_turn = false;
                        q.settle_order();
                    });
                    match saved {
                        Ok(()) => eprintln!(
                            "fw hub: queue {}: prompt {} started no turn in {secs}s and its \
                             transcript does not have it (the paste was lost): sending it again",
                            record.id,
                            &id[..id.len().min(8)]
                        ),
                        Err(e) => eprintln!("fw hub: queue {}: not sent again: {e}", record.id),
                    }
                    self.queue_changed();
                }
                None => {
                    let again = item.is_some() && queue.resent == item;
                    self.stall_queue(
                        &record.id,
                        &format!(
                            "the agent did not start a turn in the {secs}s after the last \
                             delivered prompt{}",
                            if again { " (sent twice)" } else { "" }
                        ),
                        item.as_deref(),
                    );
                }
            }
        }
        any
    }

    /// One look at every queue with something to send; returns whether
    /// there was any (look again in a [`TICK`]).
    fn queue_tick(&self) -> bool {
        let candidates: Vec<(SessionQueue, SessionRecord)> = {
            let store = self.store();
            store
                .queues()
                .iter()
                .filter(|(_, q)| q.head().is_some() && !q.paused && q.stalled.is_none())
                .filter_map(|(id, q)| Some((q.clone(), store.session(id).ok()?.clone())))
                .collect()
        };
        let any = !candidates.is_empty();
        for (queue, record) in candidates {
            let facts = self.queue_facts(&record, &queue);
            match decide(&queue, &facts) {
                Decision::Wait(_) => {}
                Decision::NoteBlocked { item, at } => {
                    let _ = self.store().update_queue(&record.id, |q| {
                        if let Some(i) = q.item_mut(&item) {
                            i.blocked_at.get_or_insert(at);
                        }
                    });
                }
                Decision::Stall(reason) => {
                    let item = queue.head().map(|i| i.id.clone());
                    self.stall_queue(&record.id, &reason, item.as_deref());
                }
                Decision::Deliver(item) => self.deliver(&record.id, &item),
            }
        }
        any
    }

    pub(crate) fn stall_queue(&self, id: &str, reason: &str, item: Option<&str>) {
        let stall = Stall {
            at: Utc::now(),
            reason: reason.to_owned(),
            item: item.map(str::to_owned),
        };
        let saved = self.store().update_queue(id, |queue| {
            queue.stalled = Some(stall.clone());
            let item = item
                .and_then(|i| queue.items.iter().find(|q| q.id == i))
                .cloned();
            (queue.pending_count(), item)
        });
        let (pending, item) = match saved {
            Ok(saved) => saved,
            Err(e) => {
                eprintln!("fw hub: queue {id}: stalling: {e}");
                return;
            }
        };
        eprintln!("fw hub: queue {id}: stalled: {reason}");
        self.queue_changed();
        if let Some(session) = self.event_session(id) {
            self.emit_lifecycle(
                "queue.stalled",
                serde_json::json!({
                    "session": session,
                    "reason": reason,
                    "item": item.as_ref().map(|i| event_item(i, None)),
                    "pending": pending,
                }),
            );
        }
    }

    /// Deliver item `item_id` of session `id`: `sending` saved, the paste,
    /// then `delivered` saved (or the item back to pending and the queue
    /// stalled when the paste was refused).
    fn deliver(&self, id: &str, item_id: &str) {
        let runtime = self.queue_runtime();
        if !runtime.begin_delivery() {
            return;
        }
        let _delivering = Delivering(runtime);
        // No other paste writes from here to the Enter, and the decision is
        // taken again under the turn: a paste that noted its typing while
        // this one waited for the turn keeps the item back.
        let _turn = runtime.paste_turn();
        let fresh = {
            let store = self.store();
            store
                .queue(id)
                .cloned()
                .zip(store.session(id).ok().cloned())
        };
        let Some((queue, record)) = fresh else {
            return;
        };
        let facts = self.queue_facts(&record, &queue);
        if decide(&queue, &facts) != Decision::Deliver(item_id.into()) {
            return;
        }
        // Into a running turn with its harness's key, else Enter at rest.
        let mid_turn = facts
            .status
            .as_ref()
            .is_some_and(|s| s.status == AgentStatus::Working);
        let submit = if mid_turn {
            match queue.head().and_then(|h| mid_turn_key(h, &facts)) {
                Some(key) => key,
                None => return,
            }
        } else {
            Submit::Enter
        };
        let now = Utc::now();
        let claimed = self.store().update_queue(id, |queue| {
            if queue.paused || queue.stalled.is_some() {
                return None;
            }
            let head = queue.head_mut()?;
            if head.id != item_id || !matches!(head.state, ItemState::Pending) {
                return None;
            }
            head.state = ItemState::Sending { sending_at: now };
            Some(head.clone())
        });
        let item = match claimed {
            Ok(Some(item)) => item,
            Ok(None) => return,
            Err(e) => {
                eprintln!("fw hub: queue {id}: not delivered: cannot record it: {e}");
                return;
            }
        };
        let pasted = self.paste_submit(id, &item.text, Some(submit), false);
        let delivered_at = Utc::now();
        match pasted {
            Ok(_) => {
                // Kept in memory even when the save fails: the paste
                // happened, and the file's `sending` is settled from the
                // transcript on the next start.
                let saved = self.store().update_queue_keeping(id, |queue| {
                    let mut topic = None;
                    if let Some(i) = queue.item_mut(item_id) {
                        i.state = ItemState::Delivered {
                            delivered_at,
                            reconciled: false,
                        };
                        topic = i.topic.clone().map(|t| (i.from.clone(), t));
                    }
                    if let Some((from, topic)) = topic {
                        queue.note_topic(from.as_deref(), &topic, Some(item_id), delivered_at);
                    }
                    // Mid-turn, its ack (a prompt taken in) may come
                    // before the paste returns: counted from its start.
                    queue.last_delivered_at = Some(if mid_turn { now } else { delivered_at });
                    queue.mid_turn = mid_turn;
                    queue.settle_order();
                    queue.trim_history();
                    queue.pending_count()
                });
                let pending = match saved {
                    Ok(n) => n,
                    Err(e) => {
                        eprintln!("fw hub: queue {id}: delivered, but not recorded: {e}");
                        0
                    }
                };
                // An end's final prompt: its turn is the one after this
                // paste began (the agent may take it up before the paste
                // returns).
                self.final_prompt_sent(id, item_id, now);
                eprintln!(
                    "fw hub: queue {id}: delivered {} ({} bytes, {}{}); {pending} pending",
                    &item_id[..item_id.len().min(8)],
                    item.text.len(),
                    item.when.as_str(),
                    match (mid_turn, submit) {
                        (false, _) => "",
                        (true, Submit::Enter) => ", into its running turn",
                        (true, Submit::SendNow) => ", into its running turn (send now)",
                    }
                );
                self.queue_changed();
                if let Some(session) = self.event_session(id) {
                    self.emit_lifecycle(
                        "queue.delivered",
                        serde_json::json!({
                            "session": session,
                            "item": event_item(&item, Some(delivered_at)),
                            "pending": pending,
                            "mid_turn": mid_turn,
                        }),
                    );
                }
            }
            Err(e) => {
                // Nothing was typed: pending again, in memory even when
                // the save fails (the file's `sending` is settled from the
                // transcript on the next start).
                if let Err(e) = self.store().update_queue_keeping(id, |queue| {
                    if let Some(i) = queue.item_mut(item_id) {
                        i.state = ItemState::Pending;
                    }
                }) {
                    eprintln!("fw hub: queue {id}: not recorded: {e}");
                }
                self.stall_queue(id, &format!("delivery failed: {e}"), Some(item_id));
            }
        }
    }
}
