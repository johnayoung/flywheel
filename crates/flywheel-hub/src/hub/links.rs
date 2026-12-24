use super::{Hub, HubError, HubEvent};
use crate::agent::{self, SessionKind};
use crate::queue::Delivery;
use crate::state::{
    PendingHandoff, SessionRecord, SessionState, StateError, new_id, validate_name,
};
use crate::telemetry::{Draft, What, now_ms};
use chrono::Utc;
use std::sync::Arc;

use super::SessionView;

const LIST_MAX: usize = 200;

fn successor_name(parent: &str, taken: &[&str]) -> String {
    let base = match parent.rsplit_once(' ') {
        Some((stem, n)) if !stem.is_empty() && n.parse::<u32>().is_ok() => stem,
        _ => parent,
    };
    let base: String = base.chars().take(90).collect();
    let base = base.trim_end();
    (2u32..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !taken.contains(&name.as_str()))
        .unwrap_or_else(|| base.to_owned())
}

fn described(handoff: &PendingHandoff) -> String {
    match &handoff.name {
        Some(name) => format!("{} ({name:?})", handoff.id),
        None => handoff.id.clone(),
    }
}

impl Hub {
    pub fn propose_handoff(
        &self,
        id: &str,
        prompt: &str,
        name: Option<&str>,
        reason: Option<&str>,
        wanted: &super::Wanted<'_>,
    ) -> Result<(PendingHandoff, Vec<PendingHandoff>), HubError> {
        let from = self.store().session(id)?.clone();
        if !from.runs_agent() {
            return Err(StateError::Invalid(format!(
                "{} is not an agent session: only an agent hands its work off",
                from.name
            ))
            .into());
        }
        let prompt = agent::validate_prompt(Some(prompt))
            .map_err(StateError::Invalid)?
            .ok_or_else(|| StateError::Invalid("give the new session's whole prompt".into()))?;
        let name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(validate_name)
            .transpose()?;
        let reason = reason
            .map(crate::telemetry::summary::text)
            .filter(|r| !r.is_empty());
        let choice = self.choose_agent(&from, from.kind, wanted)?;
        self.agent_program(choice.kind)?;
        let handoff = PendingHandoff {
            id: new_id(),
            name,
            reason,
            kind: (choice.kind != from.kind).then_some(choice.kind),
            model: super::starts::trimmed(wanted.model),
            prompt,
            created_at: Utc::now(),
        };
        let replaced = self.store().put_handoff(&from.id, handoff.clone())?;
        self.emit(HubEvent::Sessions);
        Ok((handoff, replaced))
    }

    pub fn dismiss_handoff(&self, id: &str, handoff: &str) -> Result<(), HubError> {
        self.store().remove_handoff(id, handoff)?;
        self.emit(HubEvent::Sessions);
        Ok(())
    }

    pub fn continue_session(
        self: &Arc<Self>,
        id: &str,
        prompt: Option<&str>,
        handoff: Option<&str>,
        name: Option<&str>,
        wanted: &super::Wanted<'_>,
        another: bool,
    ) -> Result<SessionView, HubError> {
        let _gate = self
            .start_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let from = self.store().session(id)?.clone();
        if !from.runs_agent() {
            return Err(StateError::Invalid(format!(
                "{} is not an agent session: only an agent's work is continued",
                from.name
            ))
            .into());
        }
        let prompt = prompt.filter(|p| !p.trim().is_empty());
        let chosen = match handoff.map(str::trim).filter(|h| !h.is_empty()) {
            Some(wanted) => Some(
                from.handoffs
                    .iter()
                    .find(|h| h.id == wanted)
                    .cloned()
                    .ok_or_else(|| {
                        StateError::NotFound(format!(
                            "{} has no pending handoff {wanted}",
                            from.name
                        ))
                    })?,
            ),
            None if prompt.is_some() => None,
            None => match from.handoffs.as_slice() {
                [] => None,
                [one] => Some(one.clone()),
                many => {
                    return Err(StateError::Invalid(format!(
                        "{} has {} pending handoffs, pick one: {}",
                        from.name,
                        many.len(),
                        many.iter().map(described).collect::<Vec<_>>().join("; ")
                    ))
                    .into());
                }
            },
        };
        let offered = chosen.as_ref().map(|h| h.kind.unwrap_or(from.kind));
        let named = wanted.agent.map(str::trim).filter(|a| !a.is_empty());
        let agent = named.or_else(|| chosen.as_ref()?.kind.map(|k| k.as_str()));
        let same = named.is_none_or(|n| SessionKind::parse(n) == offered);
        let model = wanted
            .model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .or_else(|| chosen.as_ref()?.model.as_deref().filter(|_| same));
        let choice = self.choose_agent(
            &from,
            from.kind,
            &super::Wanted {
                agent,
                model,
                account: wanted.account,
            },
        )?;
        let launch = if choice.kind == from.kind {
            choice.launch
        } else {
            self.tunables()
                .agent_defaults
                .fill(choice.kind, &choice.launch)
        };
        let legacy = || {
            self.telemetry()
                .snapshot(&from.id)
                .and_then(|snap| snap.ask)
                .and_then(|ask| ask.prompt)
        };
        let prompt = match (prompt, &chosen) {
            (Some(prompt), _) => prompt.to_owned(),
            (None, Some(chosen)) => chosen.prompt.clone(),
            (None, None) => legacy().ok_or_else(|| {
                StateError::Invalid(format!(
                    "{} proposed no handoff: give the new session's prompt",
                    from.name
                ))
            })?,
        };
        let prompt = self.handoff_prompt(&from.id, &prompt);
        let prompt = agent::validate_prompt(Some(&prompt))
            .map_err(StateError::Invalid)?
            .ok_or_else(|| StateError::Invalid("the prompt is empty".into()))?;
        let wanted_name = name
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .or_else(|| chosen.as_ref().and_then(|h| h.name.as_deref()))
            .map(validate_name)
            .transpose()?;
        if !from.cwd.is_dir() {
            return Err(StateError::Invalid(format!(
                "{}'s directory {} no longer exists",
                from.name,
                from.cwd.display()
            ))
            .into());
        }
        if !another {
            let store = self.store();
            if let Some(next) = store
                .session(&from.id)?
                .ending
                .as_ref()
                .and_then(|e| e.replace.as_ref())
            {
                return Err(StateError::Conflict(format!(
                    "{} is already being handed off to {}: wait for it, or start another anyway",
                    from.name, next.name
                ))
                .into());
            }
            let running: Vec<&str> = store
                .sessions()
                .iter()
                .filter(|s| {
                    s.continues.as_deref() == Some(from.id.as_str())
                        && s.state == SessionState::Running
                })
                .map(|s| s.name.as_str())
                .collect();
            if !running.is_empty() {
                return Err(StateError::Conflict(format!(
                    "{} already continues {}'s work and still runs: end it or dismiss this \
                     handoff, or start another anyway",
                    running.join(", "),
                    from.name
                ))
                .into());
            }
        }
        let command = vec![
            self.agent_program(choice.kind)?
                .to_string_lossy()
                .into_owned(),
        ];
        let name = match wanted_name {
            Some(wanted) => self.unique_session_name(&wanted),
            None => {
                let store = self.store();
                let taken: Vec<&str> = store.sessions().iter().map(|s| s.name.as_str()).collect();
                successor_name(&from.name, &taken)
            }
        };
        let record = SessionRecord {
            id: new_id(),
            workspace_id: from.workspace_id.clone(),
            name,
            kind: choice.kind,
            cwd: from.cwd.clone(),
            command,
            agent_session_id: choice.kind.new_conversation(),
            created_at: Utc::now(),
            state: SessionState::Running,
            fallback_command: None,
            worktree: from.worktree.clone(),
            companion_of: None,
            launch: (!launch.is_empty()).then_some(launch),
            reviewer: None,
            review_of: None,
            reviewing: from.reviewing.clone(),
            account: choice.account,
            continues: Some(from.id.clone()),
            opened_by: None,
            handoffs: Vec::new(),
            rulings: Vec::new(),
            work_state: None,
            continuity: Default::default(),
            first_prompt: Some(super::handover::goal_of(&prompt)),
            answer: None,
            start_sessions: None,
            start_requests: Vec::new(),
            starts_made: 0,
            remote_children: Vec::new(),
            owner: None,
            ending: None,
            ended: None,
            end_requests: Vec::new(),
            stale: None,
            never_relaunch: false,
            no_build_budget: from.no_build_budget,
            labels: Default::default(),
        };
        if let Some(chosen) = &chosen {
            self.store().remove_handoff(&from.id, &chosen.id)?;
        }
        let view = match self.launch(record, None, None, false, Some(&prompt)) {
            Ok(view) => view,
            Err(failed) => {
                if let Some(chosen) = chosen {
                    let _ = self.store().add_handoff(&from.id, chosen);
                    self.emit(HubEvent::Sessions);
                }
                return Err(failed);
            }
        };
        self.telemetry().record(
            &from.id,
            vec![Draft::new(
                now_ms(),
                What::Continued {
                    successor: view.record.id.clone(),
                },
            )],
        );
        self.hand_over(&from.id, &view.record.id);
        Ok(view)
    }

    pub fn agent_message(
        &self,
        from: &str,
        to: &str,
        text: &str,
        priority: bool,
        topic: Option<&str>,
    ) -> Result<String, HubError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(StateError::Invalid("the message is empty".into()).into());
        }
        let (sender, target) = {
            let store = self.store();
            let sender = store.session(from)?.clone();
            let found = crate::script::find_by(
                store.sessions(),
                |s| (s.id.as_str(), s.name.as_str()),
                to,
                "session",
            )
            .map_err(StateError::Invalid)?
            .cloned()
            .ok_or_else(|| {
                StateError::Invalid(format!(
                    "no session matches {:?} (list_sessions names them)",
                    to.trim()
                ))
            })?;
            (sender, found)
        };
        let named = target.name.clone();
        let (target, passed_on) = self.message_target(target, &sender.id);
        let text = match &passed_on {
            Some(note) => format!("{note}\n\n{text}"),
            None => text.to_owned(),
        };
        let text = text.as_str();
        let redirected = if passed_on.is_some() {
            format!(
                " ({named}'s work passed to {}: the hub sent it there.)",
                target.name
            )
        } else {
            String::new()
        };
        if target.id == sender.id {
            return Err(StateError::Invalid("that is this session".into()).into());
        }
        if !target.runs_agent() || target.state != SessionState::Running {
            return Err(StateError::Invalid(format!(
                "{} is not a running agent session",
                target.name
            ))
            .into());
        }
        let from_line = crate::agent_handoff::header(
            &crate::agent_handoff::Provenance {
                session_id: sender.id.clone(),
                session: sender.name.clone(),
                kind: sender.kind,
                branch: sender.worktree.as_ref().map(|w| w.branch.clone()),
                machine: None,
            },
            sender.cwd.file_name().and_then(|n| n.to_str()),
            "a message from that agent session",
        );
        let topic = topic.map(str::trim).filter(|t| !t.is_empty());
        let steers = priority || {
            let store = self.store();
            super::endings::effective_parent(&target, store.sessions()).as_deref()
                == Some(sender.id.as_str())
        };
        let (delivery, superseded) = self.send_or_queue_topic(
            &target.id,
            &from_line,
            text,
            Some(&sender.id),
            priority,
            topic,
        )?;
        let after_read = match (&superseded, topic) {
            (crate::queue::Supersede::Replaced { item, place, was }, Some(topic)) => {
                return Ok(format!(
                    "Replaced your unread message {} on topic {topic} for {} (still #{place} in \
                     its queue): it reads only the new text, when its turn is done. It never \
                     reads what that replaced (below); anything from it still needed, resend \
                     on the topic with it included.\n--- replaced, unread ---\n{}",
                    &item[..item.len().min(8)],
                    target.name,
                    replaced_text(was)
                ));
            }
            (crate::queue::Supersede::AfterRead { .. }, Some(topic)) => format!(
                " It had read your earlier message on topic {topic}: this one says it supersedes it."
            ),
            _ => String::new(),
        };
        let after_read = format!("{after_read}{redirected}");
        let when = if steers {
            "as soon as it can, mid-turn if it is still working"
        } else {
            "when its turn is done"
        };
        Ok(match delivery {
            Delivery::Pasted { mid_turn: true, .. } => format!(
                "Delivered to {} mid-turn: it reads it at its next step, without stopping its \
                 work.{after_read}",
                target.name
            ),
            Delivery::Pasted { .. } => {
                format!("Delivered to {}: it reads it now.{after_read}", target.name)
            }
            Delivery::Queued { item, .. } if priority => {
                let place = self
                    .store()
                    .queue(&target.id)
                    .and_then(|q| q.waiting().position(|i| i.id == item))
                    .map_or(1, |at| at + 1);
                format!(
                    "Queued for {} as priority (id {item}, #{place} in its queue): it reads it \
                         {when}.{after_read}",
                    target.name
                )
            }
            Delivery::Queued { why, .. } => format!(
                "Queued for {} ({why}): it reads it {when}.{after_read}",
                target.name
            ),
        })
    }

    pub fn agent_sessions(&self, except: &str, mine: bool) -> String {
        type Listed = (SessionRecord, Option<String>);
        let (records, names): (Vec<Listed>, Vec<(String, String)>) = {
            let store = self.store();
            let sessions = store.sessions();
            let records = sessions
                .iter()
                .filter(|s| s.id != except && s.runs_agent())
                .map(|s| (s, super::endings::effective_parent(s, sessions)))
                .filter(|(s, parent)| {
                    if mine {
                        parent.as_deref() == Some(except)
                    } else {
                        s.state == SessionState::Running
                    }
                })
                .take(LIST_MAX)
                .map(|(s, parent)| (s.clone(), parent))
                .collect();
            let names = store
                .sessions()
                .iter()
                .map(|s| (s.id.clone(), s.name.clone()))
                .collect();
            (records, names)
        };
        if records.is_empty() {
            return if mine {
                "You lead no session that is still on this hub.".to_owned()
            } else {
                "No other agent session runs on this hub.".to_owned()
            };
        }
        let mut lines = Vec::with_capacity(records.len());
        for (record, parent) in &records {
            let snap = self.telemetry().snapshot(&record.id);
            let status = if record.state == SessionState::Running {
                snap.as_ref().map_or("unknown", |s| s.status.as_str())
            } else {
                "exited"
            };
            let doing = snap
                .as_ref()
                .and_then(|s| {
                    s.plan
                        .as_ref()
                        .and_then(|p| p.current.clone())
                        .or_else(|| s.turn_title.clone())
                })
                .unwrap_or_default();
            let mut line = format!(
                "{} (id {}) [{}] in {}: {status}",
                record.name,
                record.id,
                record.kind.as_str(),
                record.cwd.display()
            );
            if let Some(worktree) = &record.worktree {
                line.push_str(&format!(", branch {}", worktree.branch));
            }
            let named = |id: &str| {
                if id == except {
                    Some("you".to_owned())
                } else {
                    names
                        .iter()
                        .find(|(n, _)| n == id)
                        .map(|(_, name)| name.clone())
                }
            };
            if let Some(words) = lineage_words(
                record.opened_by.as_deref().and_then(named),
                parent.as_deref().and_then(named),
            ) {
                line.push_str(&format!(", {words}"));
            }
            if !doing.is_empty() {
                line.push_str(&format!(" -- {doing}"));
            }
            lines.push(line);
        }
        lines.join("\n")
    }
}

pub(crate) fn lineage_words(starter: Option<String>, parent: Option<String>) -> Option<String> {
    match (starter, parent) {
        (Some(s), Some(p)) if s != p => Some(format!("started by {s}, now led by {p}")),
        (Some(s), _) => Some(format!("started by {s}")),
        (None, Some(p)) => Some(format!("led by {p}")),
        (None, None) => None,
    }
}

fn replaced_text(was: &[String]) -> String {
    let all = was.join("\n---\n");
    match all.char_indices().nth(REPLACED_SHOWN) {
        Some((cut, _)) => format!(
            "{}\n[... {} more chars]",
            &all[..cut],
            all[cut..].chars().count()
        ),
        None => all,
    }
}

const REPLACED_SHOWN: usize = 2000;

#[cfg(test)]
mod successor_name_tests {
    use super::successor_name;

    #[test]
    fn numbers_on_from_the_predecessor() {
        assert_eq!(successor_name("docs", &["docs"]), "docs 2");
        assert_eq!(successor_name("docs 2", &["docs", "docs 2"]), "docs 3");
        assert_eq!(
            successor_name("claude 1", &["claude 1", "claude 2"]),
            "claude 3"
        );
        assert_eq!(
            successor_name("docs", &["docs", "docs 2", "docs 3"]),
            "docs 4"
        );
        assert_eq!(successor_name("fix v2", &["fix v2"]), "fix v2 2");
    }

    #[test]
    fn stays_within_the_name_limit() {
        let long = "x".repeat(100);
        let name = successor_name(&long, &[long.as_str()]);
        assert!(name.chars().count() <= 100, "{name}");
        assert!(name.ends_with(" 2"));
    }
}
