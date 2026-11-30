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
    pub fn agent_save_state(&self, caller: &str, text: Option<&str>) -> Result<String, HubError> {
        let now = chrono::Utc::now();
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
            serde_json::json!({ "chars": chars, "replaced": previous.is_some() }),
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
