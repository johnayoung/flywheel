//! The answer to the operator's last prompt, pinned (backlog #17): a turn
//! the operator started (their prompt, not a relay, a watch, or another
//! agent's message) leaves its closing message on the session's record
//! (`answer`), so the reply to what they asked stays in view instead of
//! scrolling away under later turns. The session view shows it in a strip
//! the operator can fold or dismiss; `fw hub ls --json` and the session API
//! carry it.

use super::Hub;
use crate::holds::{self, Sender};
use crate::state::LastAnswer;
use std::sync::PoisonError;

/// The pinned prompt is kept to this many characters.
const PROMPT_CHARS: usize = 200;

impl Hub {
    /// Session `session` took prompt `prompt`: its turn is the operator's
    /// (its closing message becomes the pinned answer) or not.
    pub(crate) fn note_answer_prompt(&self, session: &str, prompt: &str) {
        let operator = {
            let store = self.store();
            let sessions = store.sessions();
            matches!(
                holds::sender_of_prompt(prompt, |n| sessions.iter().any(|s| s.name == n)),
                Sender::Operator
            )
        };
        let mut turns = self
            .operator_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if operator {
            let short: String = prompt.trim().chars().take(PROMPT_CHARS).collect();
            turns.insert(session.to_owned(), short);
        } else {
            turns.remove(session);
        }
    }

    /// Session `session`'s turn ended with `ending` (its closing message,
    /// scrubbed and capped): pinned when the operator started that turn.
    pub(crate) fn note_answer_end(&self, session: &str, ending: Option<&str>) {
        let prompt = self
            .operator_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
        let (Some(prompt), Some(text)) = (prompt, ending.filter(|t| !t.trim().is_empty())) else {
            return;
        };
        let answer = LastAnswer {
            prompt,
            text: text.to_owned(),
            at: chrono::Utc::now(),
        };
        if self
            .store()
            .update_session(session, |r| r.answer = Some(answer))
            .is_ok()
        {
            self.emit(super::HubEvent::Sessions);
        }
    }

    /// The turn ended without an answer (it failed): nothing to pin.
    pub(crate) fn note_answer_failed(&self, session: &str) {
        self.operator_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
    }
}
