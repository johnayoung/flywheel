use super::deciding::{Decision, Facts, Presence, decide, exit_text, mid_turn_key};
use super::input_line::{menu_took_the_input, unsent_on_screen};
use super::runtime::{SessionHold, lock};
use super::{
    ItemEdit, ItemState, ItemView, MAX_PENDING, NewItem, QueueBrief, QueueItem, QueueView,
    SessionQueue, parse_when, validate_text,
};
use crate::detect::ScreenState;
use crate::hub::{Hub, HubError, HubEvent};
use crate::state::{SessionRecord, SessionState, StateError, new_id};
use crate::status::AgentStatus;
use crate::vt::TextSource;
use chrono::Utc;

const RELAUNCH_HINT: &str = ": relaunch it and the queue carries on";

impl Hub {
    pub fn note_typing(&self, id: &str, bytes: &[u8]) {
        if bytes.is_empty() || bytes == b"\x1b[I" || bytes == b"\x1b[O" {
            return;
        }
        let blocked = self
            .turn_state(id)
            .is_some_and(|(status, _)| status == AgentStatus::Blocked);
        let ctrl_j_newline = self
            .store()
            .session(id)
            .is_ok_and(|r| r.kind.traits().ctrl_j_newline && r.runs_agent());
        self.queue_runtime()
            .note(id, bytes, !blocked, ctrl_j_newline);
    }

    pub(crate) fn unsent_input(&self, record: &SessionRecord) -> usize {
        let shown = record
            .runs_agent()
            .then(|| self.live_session(&record.id))
            .flatten()
            .filter(|s| s.exit_info().is_none())
            .and_then(|s| unsent_on_screen(record.kind, &s.undimmed_rows()));
        match shown {
            Some(0) => {
                self.queue_runtime().clear_draft(&record.id);
                0
            }
            Some(shown) => shown,
            None => self.queue_runtime().draft_chars(&record.id),
        }
    }

    pub(crate) fn dialog_on_screen(&self, record: &SessionRecord) -> Option<String> {
        let rows = self.shown_rows(record)?;
        let verdict = self.detection().manifest(record.kind).evaluate(&rows);
        (verdict.state == Some(ScreenState::Blocked)).then(|| {
            format!(
                "its screen shows a dialog ({}): answer it first",
                verdict.detail.as_deref().unwrap_or("it waits on you")
            )
        })
    }

    fn shown_rows(&self, record: &SessionRecord) -> Option<Vec<String>> {
        record
            .runs_agent()
            .then(|| self.live_session(&record.id))
            .flatten()
            .filter(|s| s.exit_info().is_none())
            .map(|s| s.screen_text(TextSource::Visible).lines)
    }

    pub(crate) fn screen_refuses(&self, record: &SessionRecord) -> Option<String> {
        self.dialog_on_screen(record).or_else(|| {
            if !record.kind.traits().types_only_at_prompt {
                return None;
            }
            let rows = self.shown_rows(record)?;
            unsent_on_screen(record.kind, &rows).is_none().then(|| {
                "its screen shows no prompt line to type into: open it and see what it asks"
                    .to_owned()
            })
        })
    }

    pub(crate) fn enter_refused(&self, record: &SessionRecord, typed: &str) -> Option<String> {
        if !record.kind.traits().types_only_at_prompt {
            return None;
        }
        self.dialog_on_screen(record).or_else(|| {
            let rows = self.shown_rows(record)?;
            menu_took_the_input(record.kind, &rows, typed)
                .then(|| "its screen shows a menu, not its prompt line".to_owned())
        })
    }

    pub(crate) fn paste_prompt(
        &self,
        id: &str,
        text: &str,
    ) -> Result<crate::transcript::PasteOutcome, HubError> {
        let _turn = self.queue_runtime().paste_turn();
        let record = self.session(id)?.record;
        let unsent = self.unsent_input(&record);
        if unsent > 0 {
            return Err(StateError::Conflict(format!(
                "{} has {unsent} character{} typed into its input never sent: send or clear them (Ctrl-U), then send this again",
                record.label(),
                if unsent == 1 { "" } else { "s" }
            ))
            .into());
        }
        if let Some(why) = self.screen_refuses(&record) {
            return Err(StateError::Conflict(format!("{}: {why}", record.label())).into());
        }
        self.paste_turn_held(id, text, true, true)
    }

    pub fn queue_editing(&self, id: &str, item: &str, editing: bool) -> Result<(), HubError> {
        self.queue_record(id)?;
        let item_id = {
            let store = self.store();
            let queue = store.queue(id).cloned().unwrap_or_default();
            Self::queue_item_id(&queue, item)?
        };
        self.queue_runtime().set_editing(&item_id, editing);
        Ok(())
    }

    pub fn hold_sessions(&self, ids: Vec<String>, what: &str) -> SessionHold<'_> {
        let runtime = self.queue_runtime();
        let mut holds = lock(&runtime.holds);
        holds.next += 1;
        let key = holds.next;
        holds.held.insert(key, (ids, what.to_owned()));
        SessionHold { runtime, key }
    }

    pub fn hold_dir(&self, dir: &std::path::Path, what: &str) -> SessionHold<'_> {
        let ids = self
            .store()
            .sessions()
            .iter()
            .filter(|s| s.kind.is_agent() && s.cwd.starts_with(dir))
            .map(|s| s.id.clone())
            .collect();
        self.hold_sessions(ids, what)
    }

    pub(crate) fn queue_brief(&self, id: &str) -> Option<QueueBrief> {
        let store = self.store();
        let queue = store.queue(id)?;
        Some(QueueBrief {
            pending: queue.pending_count(),
            paused: queue.paused,
            stalled: queue.stalled.clone(),
            next_when: queue.head().map(|i| i.when),
            last_delivered_at: queue.last_delivered_at,
        })
    }

    fn queue_record(&self, id: &str) -> Result<SessionRecord, HubError> {
        let record = self.store().session(id)?.clone();
        if !record.kind.is_agent() {
            return Err(StateError::Invalid(format!(
                "{} is a {} session: prompts queue for Claude Code, Codex and Gemini sessions (fw hub send types into any)",
                record.label(),
                record.kind.as_str()
            ))
            .into());
        }
        Ok(record)
    }

    fn grading_owns(&self, id: &str) -> bool {
        self.store().fanouts().iter().any(|f| {
            f.candidates
                .iter()
                .any(|c| c.session_id == id && c.pending.is_some())
        })
    }

    fn presence(&self, record: &SessionRecord) -> Presence {
        match &record.state {
            SessionState::Running => match self.live_session(&record.id) {
                Some(pty) => match pty.exit_info() {
                    Some(exit) => {
                        Presence::Gone(format!("its agent exited ({})", exit_text(&exit)))
                    }
                    None if record.runs_agent() => Presence::Ready,
                    None => Presence::Gone(format!(
                        "{} came back as a plain shell after a restart{RELAUNCH_HINT}",
                        record.kind.as_str()
                    )),
                },
                None => Presence::Starting("its terminal is not up yet"),
            },
            SessionState::Exited { exit, .. } => Presence::Gone(format!(
                "its agent exited ({}){RELAUNCH_HINT}",
                exit_text(exit)
            )),
            SessionState::Stopped {
                clean: true,
                restore_error: None,
                ..
            } => Presence::Starting("waiting for the hub to restore it"),
            SessionState::Stopped {
                restore_error: Some(why),
                ..
            } => Presence::Gone(format!("it could not be restored: {why}")),
            SessionState::Stopped { .. } => {
                Presence::Gone(format!("it is stopped (not restored){RELAUNCH_HINT}"))
            }
        }
    }

    pub(crate) fn queue_facts(&self, record: &SessionRecord, queue: &SessionQueue) -> Facts {
        let mut facts = self.rest_facts(record, queue);
        if facts.presence == Presence::Ready
            && let Some(why) = self.relaunch_hold(record)
        {
            facts.presence = Presence::Starting(why);
        }
        if facts.presence == Presence::Ready && self.connecting_tools(&record.id) {
            facts.presence = Presence::Starting("connecting the hub's tools first");
        }
        if facts.presence == Presence::Ready {
            facts.screen = self.screen_refuses(record);
        }
        facts
    }

    pub(crate) fn rest_facts(&self, record: &SessionRecord, queue: &SessionQueue) -> Facts {
        let status = record
            .runs_agent()
            .then(|| self.agent_status(&record.id))
            .flatten();
        self.rest_facts_with_status(record, queue, status)
    }

    pub(crate) fn rest_facts_with_status(
        &self,
        record: &SessionRecord,
        queue: &SessionQueue,
        status: Option<crate::status::StatusView>,
    ) -> Facts {
        let runtime = self.queue_runtime();
        let owner = runtime.holder(&record.id).or_else(|| {
            self.grading_owns(&record.id)
                .then(|| "a fan-out grading".to_owned())
        });
        let working = status
            .as_ref()
            .is_some_and(|s| s.status == AgentStatus::Working);
        let may_steer = queue.head().is_some_and(|h| h.from.is_some() || h.priority);
        let snap = (status.is_some() && (queue.last_delivered_at.is_some() || working))
            .then(|| self.telemetry().snapshot(&record.id))
            .flatten();
        let prompted = snap
            .as_ref()
            .and_then(|s| s.prompted)
            .and_then(chrono::DateTime::from_timestamp_millis);
        let steering = snap
            .as_ref()
            .filter(|_| working && may_steer)
            .and_then(|s| self.steering(record, s.model.as_deref()));
        Facts {
            now: Utc::now(),
            presence: self.presence(record),
            status,
            typed_ago: runtime.typed_ago(&record.id),
            draft: self.unsent_input(record),
            editing: queue.head().is_some_and(|h| runtime.is_editing(&h.id)),
            screen: None,
            quiet: self.tunables().queue_typing_quiet,
            ack: self.options.queue_ack_timeout,
            owner,
            steering,
            prompted,
        }
    }

    pub fn queue_view(&self, id: &str) -> Result<QueueView, HubError> {
        let record = self.queue_record(id)?;
        let queue = self.store().queue(id).cloned().unwrap_or_default();
        let waiting = if queue.head().is_none() {
            None
        } else {
            match decide(&queue, &self.queue_facts(&record, &queue)) {
                Decision::Wait(why) => Some(why),
                Decision::Stall(why) => Some(format!("about to stall: {why}")),
                Decision::NoteBlocked { .. } => {
                    Some("blocked on a prompt: never sent until it is answered".into())
                }
                Decision::Deliver(_) => Some("ready: it goes within a moment".into()),
            }
        };
        let mut position = 0;
        let items = queue
            .items
            .iter()
            .map(|item| ItemView {
                position: (!item.is_delivered()).then(|| {
                    position += 1;
                    position
                }),
                item: item.clone(),
            })
            .collect();
        Ok(QueueView {
            session_id: record.id.clone(),
            session: record.name.clone(),
            paused: queue.paused,
            stalled: queue.stalled.clone(),
            last_delivered_at: queue.last_delivered_at,
            pending: queue.pending_count(),
            items,
            waiting,
            typing_quiet_secs: self.tunables().queue_typing_quiet.as_secs(),
            watches: self.watches(Some(&record.id)),
        })
    }

    pub fn queue_views(&self) -> Vec<QueueView> {
        let ids: Vec<String> = self.store().queues().keys().cloned().collect();
        ids.iter()
            .filter_map(|id| self.queue_view(id).ok())
            .collect()
    }

    pub(crate) fn queue_changed(&self) {
        self.queue_runtime().wakeup.nudge();
        self.emit(HubEvent::Sessions);
    }

    pub fn queue_add(&self, id: &str, item: &NewItem) -> Result<(QueueItem, QueueView), HubError> {
        let Some(topic) = item.topic.as_deref() else {
            return self.queue_add_from(id, item, None, false);
        };
        let topic = super::validate_topic(topic)?;
        let record = self.queue_record(id)?;
        Self::refuse_if_ending(&record)?;
        let text = validate_text(&item.text)?;
        let _turn = self.queue_runtime().paste_turn();
        let compose = |read: Option<chrono::DateTime<Utc>>| match read {
            Some(at) => format!("{}\n\n{text}", super::superseded_line(&topic, at)),
            None => text.clone(),
        };
        let done =
            self.store()
                .update_queue(id, |q| match q.supersede(None, &topic, false, compose) {
                    super::Supersede::Replaced { item, .. } => Some(item),
                    _ => None,
                })?;
        if let Some(replaced) = done {
            self.note_superseded(id, None, &topic, &replaced, true, false);
            self.queue_changed();
            let view = self.queue_view(id)?;
            let item = view
                .items
                .iter()
                .find(|v| v.item.id == replaced)
                .map(|v| v.item.clone())
                .ok_or_else(|| StateError::NotFound(format!("queue item {replaced}")))?;
            return Ok((item, view));
        }
        let read = self
            .store()
            .queue(id)
            .and_then(|q| q.topic_read_at(None, &topic));
        let added = self.queue_add_from(
            id,
            &NewItem {
                text: compose(read),
                when: item.when.clone(),
                topic: Some(topic.clone()),
            },
            None,
            false,
        )?;
        if read.is_some() {
            self.note_superseded(id, None, &topic, &added.0.id, false, true);
        }
        Ok(added)
    }

    pub(crate) fn note_superseded(
        &self,
        id: &str,
        from: Option<&str>,
        topic: &str,
        item: &str,
        replaced: bool,
        read: bool,
    ) {
        self.log_hub_event(
            "message.superseded",
            Some(id),
            serde_json::json!({
                "from": from.unwrap_or("operator"),
                "topic": topic,
                "item": item,
                "replaced": replaced,
                "read": read,
            }),
        );
    }

    pub(crate) fn queue_add_from(
        &self,
        id: &str,
        item: &NewItem,
        from: Option<&str>,
        priority: bool,
    ) -> Result<(QueueItem, QueueView), HubError> {
        let record = self.queue_record(id)?;
        Self::refuse_if_ending(&record)?;
        let text = validate_text(&item.text)?;
        let when = parse_when(item.when.as_deref())?;
        let new = QueueItem {
            id: new_id(),
            text,
            when,
            added_at: Utc::now(),
            blocked_at: None,
            from: from.map(str::to_owned),
            priority,
            watch: None,
            topic: item.topic.clone(),
            state: ItemState::Pending,
        };
        let added = new.clone();
        let label = record.label();
        self.store().update_queue(id, move |queue| {
            if queue.pending_count() >= MAX_PENDING {
                return Err(StateError::Conflict(format!(
                    "{label} has {MAX_PENDING} prompts queued already: remove some first"
                )));
            }
            queue.insert_pending(new);
            Ok(())
        })??;
        eprintln!(
            "fw hub: queue {id}: added {} ({}, {} bytes)",
            &added.id[..8],
            added.when.as_str(),
            added.text.len()
        );
        let (stalled, head) = self.store().queue(id).map_or((false, None), |q| {
            (q.stalled.is_some(), q.head().map(|i| i.id.clone()))
        });
        if !stalled && let Presence::Gone(why) = self.presence(&record) {
            self.stall_queue(id, &why, head.as_deref());
        }
        self.queue_changed();
        Ok((added, self.queue_view(id)?))
    }

    fn queue_item_id(queue: &SessionQueue, reference: &str) -> Result<String, StateError> {
        let reference = reference.trim().trim_start_matches('#');
        if !reference.is_empty()
            && reference.len() <= 3
            && reference.chars().all(|c| c.is_ascii_digit())
        {
            let n: usize = reference.parse().unwrap_or(0);
            return queue
                .waiting()
                .nth(n.wrapping_sub(1))
                .map(|i| i.id.clone())
                .ok_or_else(|| {
                    StateError::NotFound(format!(
                        "queue position {n} ({} pending)",
                        queue.pending_count()
                    ))
                });
        }
        if reference.len() < 4 {
            return Err(StateError::Invalid(
                "name an item by its id (4+ characters) or its position".into(),
            ));
        }
        let found: Vec<&QueueItem> = queue
            .items
            .iter()
            .filter(|i| i.id.starts_with(reference))
            .collect();
        match found.as_slice() {
            [one] => Ok(one.id.clone()),
            [] => Err(StateError::NotFound(format!("queue item {reference}"))),
            _ => Err(StateError::Invalid(format!(
                "queue item {reference} is ambiguous: give more of its id"
            ))),
        }
    }

    pub fn queue_edit(
        &self,
        id: &str,
        reference: &str,
        edit: &ItemEdit,
    ) -> Result<QueueView, HubError> {
        self.queue_record(id)?;
        let text = edit.text.as_deref().map(validate_text).transpose()?;
        let when = edit
            .when
            .as_deref()
            .map(|w| parse_when(Some(w)))
            .transpose()?;
        self.store().update_queue(id, |queue| {
            let item_id = Self::queue_item_id(queue, reference)?;
            let item = queue.item_mut(&item_id).expect("resolved");
            if !matches!(item.state, ItemState::Pending) {
                return Err(StateError::Conflict(
                    "that prompt was sent already: it cannot change".into(),
                ));
            }
            if let Some(text) = text {
                item.text = text;
            }
            if let Some(when) = when
                && when != item.when
            {
                item.when = when;
                item.blocked_at = None;
            }
            Ok(())
        })??;
        self.queue_changed();
        self.queue_view(id)
    }

    pub fn queue_remove(&self, id: &str, reference: &str) -> Result<QueueView, HubError> {
        self.queue_record(id)?;
        self.store().update_queue(id, |queue| {
            let item_id = Self::queue_item_id(queue, reference)?;
            if queue
                .items
                .iter()
                .any(|i| i.id == item_id && matches!(i.state, ItemState::Sending { .. }))
            {
                return Err(StateError::Conflict(
                    "that prompt is being delivered right now".into(),
                ));
            }
            queue.items.retain(|i| i.id != item_id);
            if queue
                .stalled
                .as_ref()
                .is_some_and(|s| s.item.as_deref() == Some(item_id.as_str()))
                && queue.head().is_none()
            {
                queue.stalled = None;
            }
            Ok(())
        })??;
        self.queue_changed();
        self.queue_view(id)
    }

    pub fn queue_clear(&self, id: &str, all: bool) -> Result<QueueView, HubError> {
        self.queue_record(id)?;
        self.store().update_queue(id, |queue| {
            queue.items.retain(|i| match i.state {
                ItemState::Sending { .. } => true,
                ItemState::Delivered { .. } => !all,
                ItemState::Pending => false,
            });
            queue.stalled = None;
        })?;
        self.queue_changed();
        self.queue_view(id)
    }

    pub fn queue_move(
        &self,
        id: &str,
        reference: &str,
        position: usize,
    ) -> Result<QueueView, HubError> {
        self.queue_record(id)?;
        self.store().update_queue(id, |queue| {
            let item_id = Self::queue_item_id(queue, reference)?;
            let Some(from) = queue.items.iter().position(|i| i.id == item_id) else {
                return Err(StateError::NotFound(format!("queue item {reference}")));
            };
            if !matches!(queue.items[from].state, ItemState::Pending) {
                return Err(StateError::Conflict(
                    "only prompts still waiting can move".into(),
                ));
            }
            let old_head = queue.head().map(|i| i.id.clone());
            let item = queue.items.remove(from);
            let first = queue
                .items
                .iter()
                .position(|i| matches!(i.state, ItemState::Pending))
                .unwrap_or(queue.items.len());
            let pending = queue.items.len() - first;
            let at = first + position.saturating_sub(1).min(pending);
            queue.items.insert(at, item);
            queue.settle_order();
            if let Some(old) = old_head
                && queue.head().is_some_and(|h| h.id != old)
                && let Some(item) = queue.item_mut(&old)
            {
                item.blocked_at = None;
            }
            Ok(())
        })??;
        self.queue_changed();
        self.queue_view(id)
    }

    pub fn queue_set_paused(&self, id: &str, paused: bool) -> Result<QueueView, HubError> {
        self.queue_record(id)?;
        self.store().update_queue(id, |queue| {
            queue.paused = paused;
            if !paused && queue.stalled.is_some() {
                queue.retry();
            }
        })?;
        eprintln!(
            "fw hub: queue {id}: {}",
            if paused { "paused" } else { "resumed" }
        );
        self.queue_changed();
        self.queue_view(id)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "delivery", rename_all = "snake_case")]
pub enum Delivery {
    Pasted {
        paste: crate::transcript::PasteOutcome,
        mid_turn: bool,
    },
    Queued {
        item: String,
        why: String,
        pending: usize,
    },
}

impl Hub {
    pub fn send_or_queue(&self, id: &str, text: &str) -> Result<Delivery, HubError> {
        self.send_or_queue_from(id, text, None, false)
    }

    pub(crate) fn send_or_queue_topic(
        &self,
        id: &str,
        head: &str,
        body: &str,
        from: Option<&str>,
        priority: bool,
        topic: Option<&str>,
    ) -> Result<(Delivery, super::Supersede), HubError> {
        let compose = |read: Option<chrono::DateTime<Utc>>, topic: &str| match read {
            Some(at) => format!("{head}\n\n{}\n\n{body}", super::superseded_line(topic, at)),
            None => format!("{head}\n\n{body}"),
        };
        let Some(topic) = topic else {
            let delivery =
                self.send_or_queue_from(id, &format!("{head}\n\n{body}"), from, priority)?;
            return Ok((delivery, super::Supersede::None));
        };
        let topic = super::validate_topic(topic)?;
        let record = self.queue_record(id)?;
        Self::refuse_if_ending(&record)?;
        validate_text(&compose(Some(Utc::now()), &topic))?;
        let runtime = self.queue_runtime();
        let turn = runtime.paste_turn();
        let found = self.store().update_queue(id, |q| {
            q.supersede(from, &topic, priority, |read| compose(read, &topic))
        })?;
        match found {
            super::Supersede::Replaced { item, place, was } => {
                drop(turn);
                self.note_superseded(id, from, &topic, &item, true, false);
                self.queue_changed();
                let pending = self
                    .store()
                    .queue(id)
                    .map_or(0, SessionQueue::pending_count);
                Ok((
                    Delivery::Queued {
                        item: item.clone(),
                        why: format!("replaced your unread message on topic {topic}"),
                        pending,
                    },
                    super::Supersede::Replaced {
                        item,
                        place,
                        was: was
                            .iter()
                            .map(|t| {
                                let t = t.strip_prefix(head).unwrap_or(t);
                                t.trim().to_owned()
                            })
                            .collect(),
                    },
                ))
            }
            found => {
                let read = match &found {
                    super::Supersede::AfterRead { at } => Some(*at),
                    _ => None,
                };
                let delivery = self.send_or_queue_held(
                    &record,
                    &compose(read, &topic),
                    from,
                    priority,
                    Some(&topic),
                    turn,
                )?;
                if read.is_some() {
                    let item = match &delivery {
                        Delivery::Queued { item, .. } => item.clone(),
                        Delivery::Pasted { .. } => String::new(),
                    };
                    self.note_superseded(id, from, &topic, &item, false, true);
                }
                Ok((delivery, found))
            }
        }
    }

    fn refuse_if_ending(record: &SessionRecord) -> Result<(), HubError> {
        match &record.ending {
            Some(ending) => Err(StateError::Conflict(format!(
                "{} is ending (request {}): it takes no more messages",
                record.name, ending.id
            ))
            .into()),
            None => Ok(()),
        }
    }

    pub(crate) fn send_or_queue_from(
        &self,
        id: &str,
        text: &str,
        from: Option<&str>,
        priority: bool,
    ) -> Result<Delivery, HubError> {
        let record = self.queue_record(id)?;
        Self::refuse_if_ending(&record)?;
        let runtime = self.queue_runtime();
        let turn = runtime.paste_turn();
        self.send_or_queue_held(&record, text, from, priority, None, turn)
    }

    pub(crate) fn send_or_queue_answer(
        &self,
        id: &str,
        text: &str,
        since: i64,
        priority: bool,
    ) -> Result<Delivery, HubError> {
        let record = self.queue_record(id)?;
        Self::refuse_if_ending(&record)?;
        let answer = validate_text(text)?;
        let runtime = self.queue_runtime();
        let turn = runtime.paste_turn();
        let repeat = self.store().queue(id).and_then(|queue| {
            let item = queue.waiting_answer(&answer, since)?;
            Some((item.id.clone(), queue.pending_count()))
        });
        if let Some((item, pending)) = repeat {
            let why = format!(
                "the same answer already waits in its queue ({}); not added again",
                &item[..item.len().min(8)]
            );
            return Ok(Delivery::Queued { item, why, pending });
        }
        self.send_or_queue_held(&record, &answer, None, priority, None, turn)
    }

    fn send_or_queue_held(
        &self,
        record: &SessionRecord,
        text: &str,
        from: Option<&str>,
        priority: bool,
        topic: Option<&str>,
        _turn: std::sync::MutexGuard<'_, ()>,
    ) -> Result<Delivery, HubError> {
        let id = record.id.as_str();
        let text = validate_text(text)?;
        let current = self.store().queue(id).cloned().unwrap_or_default();
        let mut alone = SessionQueue {
            last_delivered_at: current.last_delivered_at,
            mid_turn: current.mid_turn,
            ..SessionQueue::default()
        };
        alone.items.push(QueueItem {
            id: new_id(),
            text: text.clone(),
            when: super::When::Done,
            added_at: Utc::now(),
            blocked_at: None,
            from: from.map(str::to_owned),
            priority,
            watch: None,
            topic: topic.map(str::to_owned),
            state: ItemState::Pending,
        });
        let facts = self.queue_facts(record, &alone);
        if let Presence::Gone(why) = &facts.presence {
            let why = why.strip_suffix(RELAUNCH_HINT).unwrap_or(why);
            return Err(StateError::Conflict(format!(
                "{}: {why}: not queued (relaunch it, then send again)",
                record.label()
            ))
            .into());
        }
        let why = if current.pending_count() > 0 {
            Some(format!(
                "{} prompt{} queued before it",
                current.pending_count(),
                if current.pending_count() == 1 {
                    " is"
                } else {
                    "s are"
                }
            ))
        } else if current.paused {
            Some("its queue is paused".to_owned())
        } else {
            match decide(&alone, &facts) {
                Decision::Deliver(_) => None,
                Decision::Wait(why) | Decision::Stall(why) => Some(why),
                Decision::NoteBlocked { .. } => Some("blocked on a prompt".to_owned()),
            }
        };
        match why {
            None => {
                let at = Utc::now();
                let mid_turn = facts
                    .status
                    .as_ref()
                    .is_some_and(|s| s.status == AgentStatus::Working);
                let submit = if mid_turn {
                    mid_turn_key(&alone.items[0], &facts).unwrap_or(super::Submit::Enter)
                } else {
                    super::Submit::Enter
                };
                let paste = self.paste_submit(id, &text, Some(submit), false)?;
                let mut item = alone.items.remove(0);
                item.state = ItemState::Delivered {
                    delivered_at: at,
                    reconciled: false,
                };
                if let Err(e) = self.store().update_queue_keeping(id, |queue| {
                    queue.items.push(item);
                    queue.settle_order();
                    queue.trim_history();
                    if queue.last_delivered_at.is_none_or(|t| t <= at) {
                        queue.last_delivered_at = Some(at);
                        queue.mid_turn = mid_turn;
                    }
                    if let Some(topic) = topic {
                        queue.note_topic(from, topic, None, at);
                    }
                }) {
                    eprintln!("fw hub: queue {id}: sent, but not recorded: {e}");
                }
                self.queue_changed();
                Ok(Delivery::Pasted { paste, mid_turn })
            }
            Some(why) => {
                if let Some(sender) = from.filter(|_| topic.is_none() && !priority) {
                    let joined = self
                        .store()
                        .update_queue(id, |queue| queue.join_unread(sender, &text))?;
                    if let Some(joined) = joined {
                        let pending = self
                            .store()
                            .queue(id)
                            .map_or(0, SessionQueue::pending_count);
                        self.queue_changed();
                        let (item, why) = match joined {
                            super::Joined::Appended { item } => {
                                let why = format!(
                                    "joined to your unread message {}",
                                    &item[..item.len().min(8)]
                                );
                                (item, why)
                            }
                            super::Joined::Repeat { item } => {
                                let why = format!(
                                    "the same text already waits in your unread message {}; not \
                                     added again",
                                    &item[..item.len().min(8)]
                                );
                                (item, why)
                            }
                        };
                        return Ok(Delivery::Queued { item, why, pending });
                    }
                }
                let (item, view) = self.queue_add_from(
                    id,
                    &NewItem {
                        text,
                        when: Some("done".into()),
                        topic: topic.map(str::to_owned),
                    },
                    from,
                    priority,
                )?;
                Ok(Delivery::Queued {
                    item: item.id,
                    why,
                    pending: view.pending,
                })
            }
        }
    }
}
