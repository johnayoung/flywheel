use super::Hub;
use crate::holds::{self, Sender};
use crate::state::LastAnswer;
use std::sync::PoisonError;

const PROMPT_CHARS: usize = 200;

impl Hub {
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

    pub(crate) fn note_answer_failed(&self, session: &str) {
        self.operator_turns
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session);
    }
}
