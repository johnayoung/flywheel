use super::{rows_of, wait_until};
use crate::agent::gemini::question::{Dialog, squash};
use crate::hub::{Hub, HubError};
use crate::needs::{Answer, AskAnswer};
use crate::pty::{PtySession, WriteOutcome, paste_bytes};
use crate::state::{SessionRecord, StateError};
use crate::telemetry::event::{AskQuestion, QuestionType};
use std::sync::{Arc, Weak};
use std::time::Duration;

const SHOWN_WAIT: Duration = Duration::from_secs(5);
const MAX_WRITE_IN: usize = 1000;
const NEXT: &[u8] = b"\x1b[C";
const ESC: &[u8] = b"\x1b";
const ENTER: &[u8] = b"\r";

struct Typist<'a> {
    pty: Weak<PtySession>,
    bracketed: bool,
    questions: &'a [AskQuestion],
}

impl Hub {
    pub(in crate::hub) fn type_dialog_answer(
        &self,
        record: &SessionRecord,
        questions: &[AskQuestion],
        request: &AskAnswer,
    ) -> Result<(), HubError> {
        for answer in &request.answers {
            let own = own_text(answer);
            if own.is_some_and(|text| text.chars().count() > MAX_WRITE_IN) {
                return Err(StateError::Invalid(format!(
                    "a written answer in this dialog takes at most {MAX_WRITE_IN} characters"
                ))
                .into());
            }
        }
        let pty = self
            .live_session(&record.id)
            .filter(|p| p.exit_info().is_none())
            .ok_or_else(|| StateError::Conflict(format!("{} is not running", record.name)))?;
        let _turn = self.queue_runtime().paste_turn();
        let typist = Typist {
            bracketed: pty.bracketed_paste(),
            pty: Arc::downgrade(&pty),
            questions,
        };
        drop(pty);
        for (at, answer) in request.answers.iter().enumerate() {
            typist.answer(at, answer).ok_or_else(|| {
                let done = match at {
                    0 => String::new(),
                    n => format!(" (answered: {n} of {})", questions.len()),
                };
                StateError::Conflict(format!(
                    "{}'s screen does not show question {} as asked, so the hub stopped typing\
                     {done}: answer it in the session",
                    record.name,
                    at + 1
                ))
            })?;
        }
        Ok(())
    }
}

fn own_text(answer: &Answer) -> Option<&str> {
    answer
        .text
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
}

fn digit(option: usize) -> Vec<u8> {
    (option + 1).to_string().into_bytes()
}

impl Typist<'_> {
    fn dialog(&self) -> Option<Option<Dialog>> {
        Some(Dialog::on(&rows_of(&self.pty)?))
    }

    fn shown(&self, at: usize, ready: impl Fn(&Dialog) -> bool) -> Option<Dialog> {
        let mut found = None;
        wait_until(SHOWN_WAIT, || {
            let Some(dialog) = self.dialog() else {
                return true;
            };
            found = dialog.filter(|d| d.shows(self.questions, at) && ready(d));
            found.is_some()
        });
        found
    }

    fn press(&self, at: usize, ready: impl Fn(&Dialog) -> bool, keys: Vec<u8>) -> Option<()> {
        self.shown(at, ready)?;
        let pty = self.pty.upgrade()?;
        (pty.write(keys) == WriteOutcome::Queued).then_some(())
    }

    fn left(&self, at: usize) -> Option<()> {
        let mut gone = 0;
        wait_until(SHOWN_WAIT, || {
            let still = match self.dialog() {
                Some(Some(dialog)) => dialog.shows(self.questions, at),
                Some(None) => false,
                None => {
                    gone = 2;
                    return true;
                }
            };
            gone = if still { 0 } else { gone + 1 };
            gone >= 2
        })
        .then_some(())
    }

    fn answer(&self, at: usize, answer: &Answer) -> Option<()> {
        let menu = |d: &Dialog| d.written.is_none();
        let last = at + 1 == self.questions.len();
        let asked = self.questions.get(at)?;
        if answer.skipped {
            let skip = if last { ESC } else { NEXT };
            self.press(at, Dialog::untouched, skip.to_vec())?;
            return self.left(at);
        }
        let multi = asked.kind == QuestionType::Multi;
        if multi {
            let wanted = answer.indices.clone().unwrap_or_default();
            let shown = self.shown(at, menu)?;
            for (option, now) in shown.options.iter().enumerate() {
                let want = wanted.contains(&option);
                if now.ticked? == want {
                    continue;
                }
                let is = |d: &Dialog, state: bool| {
                    menu(d) && d.options.get(option).and_then(|o| o.ticked) == Some(state)
                };
                self.press(at, |d| is(d, !want), digit(option))?;
                self.shown(at, |d| is(d, want))?;
            }
        }
        if let Some(text) = own_text(answer) {
            self.write_in(at, text)?;
        } else if multi {
            self.press(
                at,
                |d| menu(d) && d.cursor.is_some() && !d.on_write_in(),
                ENTER.to_vec(),
            )?;
        } else {
            self.press(at, menu, digit(answer.index?))?;
        }
        self.left(at)
    }

    fn write_in(&self, at: usize, text: &str) -> Option<()> {
        let options = self.questions.get(at)?.options.len();
        self.press(at, |d| d.written.is_none(), digit(options))?;
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let empty = |d: &Dialog| d.written.as_deref() == Some("");
        self.press(at, empty, paste_bytes(&line, self.bracketed))?;
        let want = squash(&line);
        let whole = |d: &Dialog| d.written.as_deref() == Some(want.as_str());
        if self.shown(at, whole).is_none() {
            self.press(at, |d| d.written.is_some(), ESC.to_vec())?;
            return None;
        }
        self.press(at, whole, ENTER.to_vec())
    }
}
