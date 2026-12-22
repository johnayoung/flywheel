use super::Hub;
use crate::state::SessionState;

const BRIEF_TITLE_CHARS: usize = 120;
pub const HANDOVER_MAX_CHARS: usize = 3000;
const ASK_CHARS: usize = 300;
const WATCHES_CHARS: usize = 700;
const PLAN_CHARS: usize = 400;
const STATE_MIN_TEXT: usize = 80;
const GOAL_CHARS: usize = 1500;

pub(crate) fn goal_of(prompt: &str) -> String {
    if prompt.chars().count() <= GOAL_CHARS {
        return prompt.to_owned();
    }
    let cut: String = prompt.chars().take(GOAL_CHARS).collect();
    format!("{} (shortened)", cut.trim_end())
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(3)).collect();
    cut.push_str("...");
    cut
}

fn section_chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count() + 1).sum()
}

fn split(room: usize, first: usize, second: usize) -> (usize, usize) {
    if first + second <= room {
        return (first, second);
    }
    let half = room / 2;
    if first <= half {
        (first, room - first)
    } else if second <= half {
        (room - second, second)
    } else {
        (half, room - half)
    }
}

fn state_section(heading: String, text: &str, room: usize) -> Vec<String> {
    let pointer = "(Shortened to fit: save_state with history: 1 reads it in full.)";
    if heading.chars().count() + text.chars().count() + 2 <= room {
        return vec![heading, text.to_owned()];
    }
    let fixed = heading.chars().count() + pointer.chars().count() + 3;
    let left = room.saturating_sub(fixed);
    if left < STATE_MIN_TEXT {
        let short = format!(
            "A saved state ({} chars) is now yours: save_state with no arguments reads it.",
            text.chars().count()
        );
        return if short.chars().count() < room {
            vec![short]
        } else {
            Vec::new()
        };
    }
    vec![heading, clip(text, left), pointer.to_owned()]
}

fn watch_line(watch: &crate::watch::Watch) -> String {
    let prompt: String = watch
        .prompt
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(BRIEF_TITLE_CHARS)
        .collect();
    format!("- {} {}: \"{prompt}\"", watch.short(), trigger(watch))
}

fn trigger(watch: &crate::watch::Watch) -> String {
    match &watch.time {
        Some(time) if watch.check.is_some() => format!(
            "check `{}` {}",
            watch.check.as_ref().map_or("", |c| c.command.as_str()),
            time.words()
        ),
        Some(time) => time.words(),
        None if watch.pace() > 0 => format!("on `{}`, pace {}s", watch.filter, watch.pace()),
        None => format!("on `{}`", watch.filter),
    }
}

impl Hub {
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

    fn leads_line(count: usize, tail: &str) -> String {
        format!(
            "{count} session{} answer{} to you (list_sessions mine: true); {tail}",
            if count == 1 { "" } else { "s" },
            if count == 1 { "s" } else { "" },
        )
    }

    pub(crate) fn handover_brief(
        &self,
        from: &str,
        filters_move: bool,
        with_goal: bool,
    ) -> Option<String> {
        let name = self.store().session(from).ok()?.name.clone();
        let children = self.controlled_by(from).len();
        let ask = self
            .telemetry()
            .snapshot(from)
            .and_then(|snap| snap.ask)
            .filter(|ask| ask.prompt.is_none());
        let watches: Vec<_> = self
            .watches(Some(from))
            .into_iter()
            .filter(|w| w.filter.children.is_none() && (filters_move || w.time.is_some()))
            .collect();
        let plan = self.open_steps(from);
        let passed: Vec<_> = self.rulings(from).into_iter().filter(|r| !r.once).collect();
        let (state, first_prompt) = self
            .store()
            .session(from)
            .map(|r| (r.work_state.clone(), r.first_prompt.clone()))
            .unwrap_or_default();
        let goal = first_prompt
            .filter(|_| with_goal && plan.is_empty() && passed.is_empty() && state.is_none());
        if children == 0
            && ask.is_none()
            && watches.is_empty()
            && plan.is_empty()
            && passed.is_empty()
            && state.is_none()
            && goal.is_none()
        {
            return None;
        }
        let mut lines = vec![format!("--- Handed over by the hub from {name} ---")];
        if children > 0 {
            lines.push(Self::leads_line(
                children,
                &format!(
                    "their reports reach you through your children watch (end your turn to \
                     wait) and their messages to {name} reach you: no need to tell them you \
                     lead now."
                ),
            ));
        }
        if let Some(ask) = ask {
            lines.push(format!(
                "{name} was waiting on the operator for: {} (their answer comes to you).",
                clip(&ask.text, ASK_CHARS)
            ));
        }
        if !watches.is_empty() {
            lines.push(format!(
                "{name}'s watches, now yours (each wakes you with its prompt; unwatch a stale one):"
            ));
            let mut used = 0;
            for (n, watch) in watches.iter().enumerate() {
                let line = watch_line(watch);
                used += line.chars().count() + 1;
                if used > WATCHES_CHARS {
                    lines.push(format!(
                        "- {} more (session_status on yourself lists them)",
                        watches.len() - n
                    ));
                    break;
                }
                lines.push(line);
            }
        }
        if !plan.is_empty() {
            lines.push(clip(
                &format!(
                    "{name}'s plan, steps not done (now yours; report_progress it): {}",
                    plan.join("; ")
                ),
                PLAN_CHARS,
            ));
        }
        if let Some(goal) = goal {
            lines.push(format!(
                "{name} saved no state, plan or rulings; its first prompt, for the goal:"
            ));
            lines.push(goal);
        }
        let room = HANDOVER_MAX_CHARS.saturating_sub(section_chars(&lines));
        let rulings_heading =
            format!("The operator's rulings {name} recorded (now yours; they still hold):");
        let rulings_full = if passed.is_empty() {
            0
        } else {
            section_chars(&crate::rulings::lines_within(&passed, usize::MAX))
                + rulings_heading.chars().count()
                + 1
        };
        let state_heading = state.as_ref().map(|state| {
            format!(
                "{name}'s saved state (now yours), saved {} by {}:",
                crate::workstate::ago(state.at, chrono::Utc::now()),
                state.by
            )
        });
        let state_full = match (&state, &state_heading) {
            (Some(state), Some(heading)) => {
                heading.chars().count() + state.text.chars().count() + 2
            }
            _ => 0,
        };
        let (rulings_room, state_room) = split(room, rulings_full, state_full);
        if !passed.is_empty() {
            let budget = rulings_room.saturating_sub(rulings_heading.chars().count() + 1);
            let shown = crate::rulings::lines_within(&passed, budget);
            if !shown.is_empty() {
                lines.push(rulings_heading);
                lines.extend(shown);
            }
        }
        if let (Some(state), Some(heading)) = (state, state_heading) {
            lines.extend(state_section(heading, &state.text, state_room));
        }
        let brief = lines.join("\n");
        Some(clip(&brief, HANDOVER_MAX_CHARS))
    }

    pub(crate) fn handoff_prompt(&self, from: &str, prompt: &str) -> String {
        match self.handover_brief(from, true, false) {
            Some(brief) => format!("{}\n\n{brief}", prompt.trim_end()),
            None => prompt.to_owned(),
        }
    }

    fn open_steps(&self, from: &str) -> Vec<String> {
        use crate::telemetry::event::ItemStatus;
        self.telemetry()
            .detail(None, from)
            .and_then(|d| d.plans.into_iter().find(|p| p.owner.is_none()))
            .map(|plan| {
                plan.items
                    .into_iter()
                    .filter(|i| i.status.is_open())
                    .map(|i| {
                        if i.status == ItemStatus::Active {
                            format!("{} (in progress)", i.title)
                        } else {
                            i.title
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn restores_on(&self, report: &crate::report::Report) -> Option<String> {
        let compacted = match crate::agent::SessionKind::parse(&report.source)? {
            crate::agent::SessionKind::Claude | crate::agent::SessionKind::Codex => {
                crate::agent::claude::compacted(&report.event, report.payload.as_ref())
            }
            crate::agent::SessionKind::Shell => false,
        };
        compacted.then(|| report.session.clone())
    }

    pub(crate) fn compaction_brief(&self, id: &str) -> Option<String> {
        let defers_tools = self.store().session(id).ok()?.kind.traits().defers_tools;
        let prefix = format!("mcp__{}", crate::telemetry::mcp::SERVER_NAME);
        let mut lines = vec!["--- Restored by the flywheel hub after compaction ---".to_owned()];
        if defers_tools {
            lines.push(format!(
                "Your hub tools ({}__*) may need their schemas loaded again: load the ones you \
                 use with ToolSearch (\"select:{}__message_session,{}__watch\", ...) before \
                 calling them.",
                prefix, prefix, prefix
            ));
        }
        let children = self.controlled_by(id).len();
        if children > 0 {
            lines.push(Self::leads_line(
                children,
                "their reports reach you through your children watch.",
            ));
        }
        let watches = self.watches(Some(id));
        if !watches.is_empty() {
            lines.push(
                "Your watches (a stale prompt: watch with its id and a new prompt):".to_owned(),
            );
            lines.extend(watches.iter().map(watch_line));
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
        if !self.controlled_by(to).is_empty() {
            self.ensure_children_watch(to);
        }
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
