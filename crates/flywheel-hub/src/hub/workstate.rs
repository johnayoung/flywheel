//! Saved working state on the hub (see [`crate::workstate`]): saved and
//! read by a session's agent (`save_state`), each save logged as a hub
//! event (`state.saved`), said again in the compaction and handoff
//! briefs, and passed to a successor.

use super::{Hub, HubError};
use crate::state::StateError;
use crate::workstate::{self, WorkState};

impl Hub {
    /// The `save_state` agent tool: with `text`, it replaces the caller's
    /// saved state; without, it reads it back. What to tell the agent.
    pub fn agent_save_state(
        &self,
        caller: &str,
        text: Option<&str>,
        history: Option<usize>,
    ) -> Result<String, HubError> {
        let now = chrono::Utc::now();
        if let Some(count) = history.filter(|_| text.is_none()) {
            let saves = self.state_history(caller, count.clamp(1, workstate::HISTORY_MAX));
            if saves.is_empty() {
                return Ok("No saves on record.".to_owned());
            }
            let mut out = format!("Your last {} saves, newest first:", saves.len());
            for save in saves {
                out.push_str(&format!(
                    "\n\n--- saved {} by {} ---\n{}",
                    workstate::ago(save.at, now),
                    save.by,
                    save.text
                ));
            }
            return Ok(out);
        }
        let Some(text) = text else {
            let record = self.store().session(caller)?.clone();
            return Ok(match record.work_state {
                Some(state) => format!(
                    "Your saved state ({} chars, saved {} by {}):\n{}",
                    state.text.chars().count(),
                    workstate::ago(state.at, now),
                    state.by,
                    state.text
                ),
                None => "You have no saved state.".to_owned(),
            });
        };
        let text = workstate::validate(text).map_err(StateError::Invalid)?;
        let name = self.store().session(caller)?.name.clone();
        let chars = text.chars().count();
        // The event keeps each save, so a replaced state is not lost.
        let (saved_text, saved_by) = (text.clone(), name.clone());
        let previous = self.store().update_session(caller, |record| {
            record
                .work_state
                .replace(WorkState {
                    text,
                    by: name,
                    at: now,
                })
                .map(|s| s.at)
        })?;
        self.log_hub_event(
            "state.saved",
            Some(caller),
            serde_json::json!({
                "chars": chars,
                "replaced": previous.is_some(),
                "text": saved_text,
                "by": saved_by,
            }),
        );
        Ok(format!(
            "Saved ({chars} of {} chars{}). The hub says it again after a compaction and gives \
             it to your successor; save again, in full, when it changes.",
            workstate::MAX_CHARS,
            previous.map_or_else(String::new, |at| format!(
                "; replaces the one saved {}",
                workstate::ago(at, now)
            ))
        ))
    }

    /// Session `id`'s saves, newest first, at most `limit`: its own, then
    /// those of the sessions it inherited its state from. Kept as
    /// `state.saved` hub events, so they age out with telemetry.
    pub fn state_history(&self, id: &str, limit: usize) -> Vec<WorkState> {
        let mut saves = Vec::new();
        let mut session = id.to_owned();
        // A chain of handoffs, bounded.
        for _ in 0..workstate::HISTORY_MAX {
            let Ok(events) = self.telemetry.hub_events(&session, "state.saved", limit) else {
                break;
            };
            saves.extend(events.into_iter().filter_map(|(ts, body)| {
                Some(WorkState {
                    text: body.get("text")?.as_str()?.to_owned(),
                    by: body
                        .get("by")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    at: chrono::DateTime::from_timestamp_millis(ts)?,
                })
            }));
            if saves.len() >= limit {
                break;
            }
            let from = self
                .telemetry()
                .hub_events(&session, "state.inherited", 1)
                .ok()
                .and_then(|e| e.into_iter().next())
                .and_then(|(_, body)| body.get("from")?.as_str().map(str::to_owned));
            match from {
                Some(from) if from != session => session = from,
                _ => break,
            }
        }
        saves.truncate(limit);
        saves
    }

    /// The saved-state block of a brief for session `id`: a heading and
    /// the text; empty when it has none.
    pub(crate) fn state_lines(&self, id: &str, heading: &str) -> Vec<String> {
        let Some(state) = self
            .store()
            .session(id)
            .ok()
            .and_then(|r| r.work_state.clone())
        else {
            return Vec::new();
        };
        vec![
            format!(
                "{heading} (saved {} by {}):",
                workstate::ago(state.at, chrono::Utc::now()),
                state.by
            ),
            state.text,
        ]
    }

    /// Give `to` the saved state of `from` when it has none of its own (a
    /// handoff or replacement); best effort.
    pub(crate) fn inherit_state(&self, from: &str, to: &str) {
        let Some(state) = self
            .store()
            .session(from)
            .ok()
            .and_then(|r| r.work_state.clone())
        else {
            return;
        };
        match self.store().update_session(to, |record| {
            if record.work_state.is_none() {
                record.work_state = Some(state);
                true
            } else {
                false
            }
        }) {
            Ok(true) => self.log_hub_event(
                "state.inherited",
                Some(to),
                serde_json::json!({ "from": from }),
            ),
            Ok(false) => {}
            Err(e) => eprintln!("fw hub: saved state of {from}: not passed on: {e}"),
        }
    }
}
