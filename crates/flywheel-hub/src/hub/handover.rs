use super::Hub;
use crate::state::{Continuity, SessionRecord, SessionState};
use crate::telemetry::ask::DIALOG;

const BRIEF_TITLE_CHARS: usize = 120;
pub const HANDOVER_MAX_CHARS: usize = 3000;
const ASK_CHARS: usize = 240;
const WATCHES_CHARS: usize = 160;
const TRIGGER_CHARS: usize = 60;
const PLAN_CHARS: usize = 300;
const RULINGS_CHARS: usize = 800;
const OPERATOR_MESSAGES: usize = 8;

pub(crate) fn goal_of(prompt: &str) -> String {
    clip(&crate::activity::redact(prompt), 1500)
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(3)).collect();
    cut.push_str("...");
    cut
}

fn persistent(prompt: &str) -> Option<String> {
    let rest = prompt.strip_prefix("/persistent")?;
    rest.starts_with(char::is_whitespace)
        .then(|| prompt.to_owned())
}

fn directive(prompt: &str) -> &str {
    prompt
        .trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '!' | ',' | ':'))
        .next()
        .unwrap_or_default()
}

fn pause(prompt: &str) -> Option<String> {
    let word = directive(prompt);
    ["stop", "pause", "cancel"]
        .iter()
        .any(|cmd| word.eq_ignore_ascii_case(cmd))
        .then(|| crate::holds::excerpt(prompt, 300))
}

pub(super) fn initial_goal(prompt: Option<&str>) -> Continuity {
    let persistent = prompt.and_then(persistent);
    Continuity {
        persistent_at: persistent.as_ref().map(|_| 0),
        persistent,
        operator_pause: prompt.and_then(pause),
        ..Default::default()
    }
}

pub(super) fn auto_prompt(record: &SessionRecord, intro: &str) -> String {
    let original = record.first_prompt.as_deref().map(crate::activity::redact);
    objective_prompt(&record.continuity, intro, original.as_deref())
}

fn objective_prompt(context: &Continuity, intro: &str, original: Option<&str>) -> String {
    let mut lines = vec![clip(intro, 160)];
    let mut entries = Vec::new();
    if let Some(stop) = &context.operator_pause {
        lines.push("Do not resume work without explicit operator authorization.".into());
        entries.push(("Operator instruction: ", stop.as_str()));
    } else if let Some(d) = context.disposition {
        lines.push(format!("Prior objective disposition: {d:?}. Respect completion, pauses and blockers unless superseded."));
    }
    if original.is_some() || context.persistent.is_some() || !context.operator_messages.is_empty() {
        lines.push("Goals are historical. The latest objective supersedes earlier goals. Operator limits, stops and rulings override goals and agent assessments. Never infer permission.".into());
    }
    if context.persistent.is_some() && context.operator_pause.is_none() {
        lines.push("Reassess the broader objective even after a completed milestone or empty backlog. Respect stopping points, pending decisions and wakeups. Before resting explain why and call save_state with text and disposition.".into());
    }
    let messages = &context.operator_messages;
    let position = context
        .persistent_at
        .unwrap_or(messages.len())
        .min(messages.len());
    if let Some(first) =
        original.filter(|s| position != 0 || Some(*s) != context.persistent.as_deref())
    {
        entries.push(("Original goal: ", first));
    }
    let start = entries.len();
    for message in messages {
        entries.push(("Operator: ", message.as_str()));
    }
    if let Some(goal) = &context.persistent {
        entries.insert(start + position, ("Persistent objective: ", goal));
    }
    let warning = "Incomplete operator context. Verify omitted instructions with the operator before proceeding.";
    let labels: usize = entries.iter().map(|(label, _)| label.len() + 1).sum();
    let mut remaining = crate::telemetry::mcp::HANDOFF_PROMPT_MAX
        .saturating_sub(section_chars(&lines) - 1 + labels);
    let mut lengths: Vec<_> = entries
        .iter()
        .map(|(_, text)| text.chars().count())
        .collect();
    if context.operator_messages_omitted
        || (context.persistent.is_some() && context.persistent_at.is_none() && !messages.is_empty())
        || lengths.iter().sum::<usize>() > remaining
        || entries.iter().any(|(_, text)| {
            text.contains('…') || text.ends_with("...") || text.contains("[redacted]")
        })
    {
        lines.push(warning.into());
        remaining = remaining.saturating_sub(warning.len() + 1);
    } else if context.persistent.is_some() && context.operator_pause.is_none() {
        let proceed = "Continue authorized work when appropriate.";
        if lengths.iter().sum::<usize>() + proceed.len() < remaining {
            lines.push(proceed.into());
            remaining -= proceed.len() + 1;
        }
    }
    let cap = shared_cap(&mut lengths, remaining);
    for (label, text) in entries {
        lines.push(format!("{label}{}", crate::holds::excerpt(text, cap)));
    }
    lines.join("\n")
}

fn shared_cap(lengths: &mut [usize], mut budget: usize) -> usize {
    lengths.sort_unstable();
    for (i, len) in lengths.iter().enumerate() {
        let share = budget / (lengths.len() - i);
        if *len > share {
            return share;
        }
        budget -= len;
    }
    usize::MAX
}

fn section_chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count() + 1).sum()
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

fn brief_trigger(watch: &crate::watch::Watch) -> String {
    match &watch.time {
        Some(time) if watch.check.is_some() => format!("check {}", time.words()),
        Some(time) => time.words(),
        None => format!("on `{}`", clip(&watch.filter.to_string(), TRIGGER_CHARS)),
    }
}

fn watches_line(watches: &[crate::watch::Watch]) -> String {
    let mut shown: Vec<String> = Vec::new();
    let mut used = 0;
    for watch in watches {
        let item = format!("{} {}", watch.short(), brief_trigger(watch));
        used += item.chars().count() + 2;
        if used > WATCHES_CHARS {
            shown.push(format!(
                "{} more (session_status on yourself lists them)",
                watches.len() - shown.len()
            ));
            break;
        }
        shown.push(item);
    }
    format!(
        "Watches (each wakes you with its prompt): {}",
        shown.join("; ")
    )
}

fn remember_message(context: &mut Continuity, prompt: &str) {
    let messages = &mut context.operator_messages;
    if messages.len() >= OPERATOR_MESSAGES {
        let removed = OPERATOR_MESSAGES / 2;
        messages.remove(removed);
        if let Some(position) = &mut context.persistent_at
            && *position > removed
        {
            *position -= 1;
        }
        context.operator_messages_omitted = true;
    }
    messages.push(prompt.to_owned());
}

impl Hub {
    pub(super) fn note_objective(&self, record: &SessionRecord, prompt: &str) {
        let goal = persistent(prompt);
        let stop = pause(prompt);
        let command = prompt.strip_prefix('/').unwrap_or(prompt);
        let command = command.strip_suffix(['.', '!']).unwrap_or(command);
        let resume =
            command.eq_ignore_ascii_case("resume") || command.eq_ignore_ascii_case("resume work");
        if let Err(e) = self.store().update_session(&record.id, |r| {
            let context = &mut r.continuity;
            if context.persistent.is_some() && context.persistent_at.is_none() {
                context.persistent_at = Some(context.operator_messages.len());
                context.operator_messages_omitted |= !context.operator_messages.is_empty();
                context.last_was_directive = true;
            }
            if stop.is_none() && !resume {
                let messages = &context.operator_messages;
                let adjacent = !context.last_was_directive
                    && messages
                        .last()
                        .or(r.first_prompt.as_ref())
                        .is_some_and(|last| last == prompt);
                if goal.is_none() && r.first_prompt.is_some() && !adjacent {
                    remember_message(context, prompt);
                }
                r.first_prompt.get_or_insert_with(|| prompt.to_owned());
            }
            context.last_was_directive = resume || goal.is_some() || stop.is_some();
            if context.last_was_directive {
                context.disposition = None;
            }
            if resume || stop.is_some() {
                context.operator_pause = stop;
            }
            if goal.is_some() {
                context.persistent_at = Some(context.operator_messages.len());
                context.persistent = goal;
            }
        }) {
            eprintln!(
                "fw hub: could not update handoff objective for {}: {e}",
                record.id
            );
        }
    }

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
        prompt: &str,
        filters_move: bool,
    ) -> Option<String> {
        let (name, state) = self
            .store()
            .session(from)
            .map(|r| (r.name.clone(), r.work_state.clone()))
            .ok()?;
        let children = self.controlled_by(from).len();
        let ask = self
            .telemetry()
            .snapshot(from)
            .and_then(|snap| snap.ask)
            .filter(|ask| ask.prompt.is_none() && ask.source != DIALOG);
        let watches: Vec<_> = self
            .watches(Some(from))
            .into_iter()
            .filter(|w| w.filter.children.is_none() && (filters_move || w.time.is_some()))
            .collect();
        let plan = self.open_steps(from).join("; ");
        let passed: Vec<_> = self.rulings(from).into_iter().filter(|r| !r.once).collect();
        let mut lines = vec![format!("--- Handed over by the hub from {name} ---")];
        if let Some(ask) = ask {
            lines.push(format!(
                "Waiting on the operator, whose answer comes to you: {}",
                clip(&ask.text, ASK_CHARS)
            ));
        }
        if children > 0 {
            lines.push(Self::leads_line(
                children,
                "their reports arrive by themselves.",
            ));
        }
        if !watches.is_empty() {
            lines.push(watches_line(&watches));
        }
        if !plan.is_empty() {
            lines.push(clip(
                &format!("Open steps (report_progress them): {plan}"),
                PLAN_CHARS,
            ));
        }
        let mut citing = format!("{prompt}\n{plan}");
        if let Some(state) = state {
            lines.push(format!(
                "Saved state ({}):",
                crate::workstate::ago(state.at, chrono::Utc::now())
            ));
            citing.push('\n');
            citing.push_str(&state.text);
            lines.push(state.text);
        }
        if !passed.is_empty() {
            let heading = "The operator's rulings:".to_owned();
            let budget = HANDOVER_MAX_CHARS
                .saturating_sub(section_chars(&lines))
                .min(RULINGS_CHARS)
                .saturating_sub(heading.chars().count() + 1);
            let shown = crate::rulings::compact_lines(&passed, &citing, budget);
            if !shown.is_empty() {
                lines.push(heading);
                lines.extend(shown);
            }
        }
        (lines.len() > 1).then(|| clip(&lines.join("\n"), HANDOVER_MAX_CHARS))
    }

    pub(crate) fn handoff_prompt(&self, from: &str, prompt: &str) -> String {
        match self.handover_brief(from, prompt, true) {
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
        self.compacted(report).then(|| report.session.clone())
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
            .filter(|ask| ask.prompt.is_none() && ask.source != DIALOG)
        {
            lines.push(format!(
                "You are waiting on the operator for: {} (their answer comes as your next \
                 prompt).",
                ask.text
            ));
        }
        lines.extend(self.ruling_lines(
            id,
            "The operator's rulings you recorded (they still hold, whatever the summary above \
             says):",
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
        match self.pass_watches(from, to) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_messages_and_long_goals_require_confirmation() {
        let mut context = initial_goal(Some("/persistent Ship parser"));
        remember_message(&mut context, "Do not deploy until I approve");
        for i in 0..20 {
            remember_message(&mut context, &format!("Follow-up {i}"));
        }
        assert_eq!(context.operator_messages.len(), OPERATOR_MESSAGES);
        for goal in ["Build parser", &"é".repeat(2000)] {
            let prompt = objective_prompt(&context, "Intro", Some(goal));
            assert!(prompt.chars().count() <= crate::telemetry::mcp::HANDOFF_PROMPT_MAX);
            assert!(prompt.contains("Do not deploy until I approve"));
            assert!(prompt.contains("Follow-up 19"));
            assert!(prompt.contains("Incomplete operator context"));
            assert!(!prompt.contains("Continue authorized work"));
        }
    }

    #[test]
    fn clipping_preserves_order_and_withholds_permission() {
        let mut context = Continuity::default();
        for i in 0..6 {
            remember_message(&mut context, &format!("Update {i}"));
        }
        context.persistent = Some("/persistent You may deploy now".into());
        context.persistent_at = Some(6);
        for message in ["Do not deploy", "Check tests", "Check docs"] {
            remember_message(&mut context, message);
        }
        let prompt = objective_prompt(&context, "Intro", Some("Build parser"));
        assert!(prompt.contains("Update 5\nPersistent objective: /persistent You may deploy now\nOperator: Do not deploy"), "{prompt}");
        assert!(prompt.contains("Incomplete operator context"));
        assert!(!prompt.contains("Continue authorized work"));
    }

    #[test]
    fn long_paste_keeps_qualifiers_and_redacts_before_clipping() {
        let paste = format!(
            "<pasted_content id='1'>/persistent Ship {} ghp_1234567890abcdefghijk</pasted_content> only after approval",
            "parser ".repeat(500)
        );
        let context = initial_goal(crate::holds::objective_text(&paste).as_deref());
        let prompt = objective_prompt(&context, "Intro", None);
        assert!(prompt.chars().count() <= crate::telemetry::mcp::HANDOFF_PROMPT_MAX);
        assert!(prompt.contains("/persistent Ship"));
        assert!(prompt.ends_with("[redacted] only after approval"));
        assert!(prompt.contains("Incomplete operator context"));
        assert!(!prompt.contains("Continue authorized work"));
    }
}
