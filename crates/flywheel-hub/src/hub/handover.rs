//! Handing a lead's work to its successor: the sessions it controls and
//! the watches it armed pass to the new session, and the new session's
//! first prompt carries a brief of what it takes over, so it starts
//! knowing its children instead of rediscovering them.

use super::Hub;
use crate::state::SessionState;

/// At most this many children are listed in a brief.
const BRIEF_CHILDREN: usize = 20;
/// A child's line says at most this many characters of what it is on.
const BRIEF_TITLE_CHARS: usize = 120;

impl Hub {
    /// Running sessions that agent session `from` controls (see
    /// [`super::endings::effective_owner`]).
    fn controlled_by(&self, from: &str) -> Vec<crate::state::SessionRecord> {
        let store = self.store();
        let sessions = store.sessions();
        sessions
            .iter()
            .filter(|s| s.id != from && s.state == SessionState::Running)
            .filter(|s| super::endings::effective_owner(s, sessions).as_deref() == Some(from))
            .cloned()
            .collect()
    }

    /// The brief for a session taking over `from`'s work: each running
    /// session `from` controls (name, id, state, what it is on), what
    /// `from` still asks the operator, its rulings and saved state, and how
    /// reports reach the new session. `None` when there is nothing to hand over.
    pub(crate) fn handover_brief(&self, from: &str) -> Option<String> {
        let name = self.store().session(from).ok()?.name.clone();
        let children = self.controlled_by(from);
        let ask = self
            .telemetry()
            .snapshot(from)
            .and_then(|snap| snap.ask)
            .filter(|ask| ask.prompt.is_none());
        let rulings = self.ruling_lines(
            from,
            &format!("The operator's rulings {name} recorded (now yours; they still hold):"),
        );
        let state = self.state_lines(from, &format!("{name}'s saved state (now yours)"));
        if children.is_empty() && ask.is_none() && rulings.is_empty() && state.is_empty() {
            return None;
        }
        let mut lines = vec![format!("--- Handed over by the hub from {name} ---")];
        if !children.is_empty() {
            lines.push(
                "These sessions now answer to you; each one's report (its closing message) \
                 reaches you through your children watch, so end your turn to wait:"
                    .to_owned(),
            );
            lines.extend(self.child_lines(&children));
            lines.push(format!(
                "Their messages to {name} reach you, and the hub refuses {name}'s calls on the \
                 work: no need to tell them you lead now."
            ));
        }
        if let Some(ask) = ask {
            lines.push(format!(
                "{name} was waiting on the operator for: {} (their answer comes to you).",
                ask.text
            ));
        }
        lines.extend(rulings);
        lines.extend(state);
        Some(lines.join("\n"))
    }

    /// One line per child (name, id, state, what it is on), at most
    /// [`BRIEF_CHILDREN`] and a count of the rest.
    fn child_lines(&self, children: &[crate::state::SessionRecord]) -> Vec<String> {
        let mut lines = Vec::new();
        for child in children.iter().take(BRIEF_CHILDREN) {
            let state = self
                .agent_status(&child.id)
                .map_or_else(|| "unknown".to_owned(), |s| s.state.as_str().to_owned());
            let on = self
                .telemetry()
                .snapshot(&child.id)
                .and_then(|snap| snap.turn_title)
                .filter(|t| !t.trim().is_empty())
                .map(|t| {
                    let short: String = t.chars().take(BRIEF_TITLE_CHARS).collect();
                    format!(": {short}")
                })
                .unwrap_or_default();
            lines.push(format!("- {} (id {}), {state}{on}", child.name, child.id));
        }
        if children.len() > BRIEF_CHILDREN {
            lines.push(format!(
                "- and {} more (list_sessions mine: true)",
                children.len() - BRIEF_CHILDREN
            ));
        }
        lines
    }

    /// The agent session a report restores state to: a Claude Code
    /// `SessionStart` whose source is `compact` (its context was just
    /// compacted). `None` for any other report.
    pub(crate) fn restores_on(&self, report: &crate::report::Report) -> Option<String> {
        let compacted = report.source == crate::agent::SessionKind::Claude.as_str()
            && report.event == "SessionStart"
            && report
                .payload
                .as_ref()
                .and_then(|p| p.get("source"))
                .and_then(serde_json::Value::as_str)
                == Some("compact");
        compacted.then(|| report.session.clone())
    }

    /// What the hub puts back into agent session `id`'s context after a
    /// compaction (a `SessionStart` hook's additional context): the hub's
    /// tools to load again, the sessions it leads, its watches, what it
    /// still asks the operator, the operator's rulings it recorded, and its saved
    /// state. Compaction keeps the task and drops how
    /// to work; this is the state the hub owns, so it is said exactly.
    pub(crate) fn compaction_brief(&self, id: &str) -> Option<String> {
        self.store().session(id).ok()?;
        let prefix = format!("mcp__{}", crate::telemetry::mcp::SERVER_NAME);
        let mut lines = vec![
            "--- Restored by the flywheel hub after compaction ---".to_owned(),
            format!(
                "Your hub tools ({}__*) may need their schemas loaded again: load the ones you \
                 use with ToolSearch (\"select:{}__message_session,{}__watch\", ...) before \
                 calling them.",
                prefix, prefix, prefix
            ),
        ];
        let children = self.controlled_by(id);
        if !children.is_empty() {
            lines.push(
                "Sessions you lead (their reports reach you through your children watch):"
                    .to_owned(),
            );
            lines.extend(self.child_lines(&children));
        }
        let watches = self.watches(Some(id));
        if !watches.is_empty() {
            lines.push(
                "Your watches (a stale prompt: watch with its id and a new prompt):".to_owned(),
            );
            for watch in &watches {
                let on = match &watch.time {
                    Some(time) => time.words(),
                    None => format!("on `{}`, pace {}s", watch.filter, watch.pace()),
                };
                let prompt: String = watch
                    .prompt
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(BRIEF_TITLE_CHARS)
                    .collect();
                lines.push(format!("- {} {on}: \"{prompt}\"", watch.short()));
            }
        }
        if let Some(ask) = self
            .telemetry()
            .snapshot(id)
            .and_then(|snap| snap.ask)
            .filter(|ask| ask.prompt.is_none())
        {
            lines.push(format!(
                "You are waiting on the operator for: {} (their answer comes as your next \
                 prompt).",
                ask.text
            ));
        }
        lines.extend(self.ruling_lines(
            id,
            "The operator's rulings you recorded (verbatim; they still hold, whatever the \
             summary above says):",
        ));
        lines.extend(self.state_lines(
            id,
            "Your saved state (save_state; newer than the summary above where they differ)",
        ));
        Some(lines.join("\n"))
    }

    /// Pass agent session `from`'s children and watches to `to` (a
    /// session continuing its work while `from` stays on the hub): each
    /// session `from` controls is given to `to`, and its watches move
    /// (a watch on its children then watches `to`'s), and so do its
    /// rulings. Best effort.
    pub(crate) fn hand_over(&self, from: &str, to: &str) {
        self.inherit_rulings(from, to);
        self.inherit_state(from, to);
        for child in self.controlled_by(from) {
            if child.id == to {
                continue;
            }
            let owner = to.to_owned();
            if let Err(e) = self
                .store()
                .update_session(&child.id, |r| r.owner = Some(owner))
            {
                eprintln!("fw hub: hand {} over to {to}: {e}", child.name);
            }
        }
        self.refresh_parents();
        match self
            .store()
            .move_watches(from, to, crate::watch::MAX_PER_OWNER)
        {
            Ok(moved) => {
                for watch in &moved {
                    self.log_hub_event(
                        "watch.moved",
                        Some(to),
                        serde_json::json!({ "watch": watch.id, "from": from, "to": to }),
                    );
                }
            }
            Err(e) => eprintln!("fw hub: watches of {from}: not passed on: {e}"),
        }
        // Children it had but no watch on them: the successor hears them.
        if !self.controlled_by(to).is_empty() {
            self.ensure_children_watch(to);
        }
        // What waited in its queue was meant for the work: it goes on too.
        let waiting = self
            .store()
            .update_queue(from, |q| {
                let (pass, keep): (Vec<_>, Vec<_>) =
                    std::mem::take(&mut q.items).into_iter().partition(|i| {
                        matches!(i.state, crate::queue::ItemState::Pending)
                            && i.from.as_deref() != Some(to)
                    });
                q.items = keep;
                pass
            })
            .unwrap_or_default();
        self.pass_queue(from, to, waiting);
        self.emit(super::HubEvent::Sessions);
    }

    /// Queue `items` (taken from `from`'s queue) for `to`, in order, as
    /// waiting; past [`crate::queue::MAX_PENDING`] the rest are dropped,
    /// and their senders told. Each passed one is a `queue.passed` event.
    pub(crate) fn pass_queue(&self, from: &str, to: &str, items: Vec<crate::queue::QueueItem>) {
        if items.is_empty() {
            return;
        }
        let to_name = self.session_name(to);
        let from_name = self.session_name(from);
        let (passed, over) = self
            .store()
            .update_queue(to, |q| {
                let room = crate::queue::MAX_PENDING.saturating_sub(q.pending_count());
                let mut passed = Vec::new();
                let mut over = Vec::new();
                for (n, mut item) in items.into_iter().enumerate() {
                    if n >= room {
                        over.push(item);
                        continue;
                    }
                    item.state = crate::queue::ItemState::Pending;
                    item.blocked_at = None;
                    passed.push(item.clone());
                    q.insert_pending(item);
                }
                (passed, over)
            })
            .unwrap_or_else(|e| {
                eprintln!("fw hub: queue of {from}: not passed to {to}: {e}");
                (Vec::new(), Vec::new())
            });
        for item in &passed {
            if let Some(sender) = item.from.as_deref() {
                self.tell(
                    sender,
                    &format!(
                        "From the flywheel hub: your message {} for {from_name} now waits for \
                         {to_name} (id {to}), which took over its work.",
                        item.id
                    ),
                );
            }
        }
        for item in &over {
            if let Some(sender) = item.from.as_deref() {
                self.tell(
                    sender,
                    &format!(
                        "From the flywheel hub: your message {} for {from_name} was dropped: \
                         {to_name} took over its work and its queue is full.",
                        item.id
                    ),
                );
            }
        }
        self.log_hub_event(
            "queue.passed",
            Some(to),
            serde_json::json!({ "from": from, "to": to, "passed": passed.len(), "dropped": over.len() }),
        );
        self.queue_changed();
    }
}
