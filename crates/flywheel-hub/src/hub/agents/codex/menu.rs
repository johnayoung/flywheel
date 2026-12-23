use crate::hub::{Hub, HubError};
use crate::pty::WriteOutcome;
use crate::state::{SessionRecord, StateError};
use crate::vt::TextSource;

const TITLE: &str = "Approaching rate limits";
const LOOK: usize = 14;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::hub) struct Menu {
    pub question: String,
    pub options: Vec<String>,
}

impl Menu {
    fn on(rows: &[String]) -> Option<Self> {
        let rows: Vec<&str> = rows
            .iter()
            .map(|r| r.trim_end())
            .filter(|r| !r.trim().is_empty())
            .collect();
        let foot = rows.last()?.trim().to_lowercase();
        if !(foot.starts_with("enter select") || foot.starts_with("press enter to confirm")) {
            return None;
        }
        let block = &rows[rows.len().saturating_sub(LOOK)..rows.len() - 1];
        let title = block.iter().rposition(|r| r.trim() == TITLE)?;
        let body = &block[title + 1..];
        let first = body.iter().position(|r| option(r).is_some())?;
        let asked: Vec<&str> = body[..first].iter().map(|r| r.trim()).collect();
        let options: Vec<(usize, &str)> = body[first..].iter().filter_map(|r| option(r)).collect();
        let in_order = options.iter().enumerate().all(|(i, (n, _))| *n == i + 1);
        let chosen = body[first..].iter().any(|r| r.starts_with('›'));
        (options.len() >= 2 && in_order && chosen).then(|| Self {
            question: format!("{TITLE}. {}", asked.join(" ")),
            options: options.iter().map(|(_, o)| (*o).to_owned()).collect(),
        })
    }

    fn picked(&self, answer: &str) -> Option<usize> {
        let answer = answer.trim();
        self.options
            .iter()
            .position(|o| o.eq_ignore_ascii_case(answer))
            .map(|at| at + 1)
            .or_else(|| {
                answer
                    .parse()
                    .ok()
                    .filter(|n| (1..=self.options.len()).contains(n))
            })
    }
}

fn option(row: &str) -> Option<(usize, &str)> {
    let row = row.trim_start_matches('›').trim_start();
    let (n, label) = row.split_once(". ")?;
    let n = n.parse().ok()?;
    let label = label.trim();
    let label = label.split_once("  ").map_or(label, |(label, _)| label);
    Some((n, label))
}

impl Hub {
    pub(in crate::hub) fn codex_menu(&self, record: &SessionRecord) -> Option<Menu> {
        let pty = self
            .live_session(&record.id)
            .filter(|p| p.exit_info().is_none())?;
        Menu::on(&pty.screen_text(TextSource::Visible).lines)
    }

    pub(in crate::hub) fn answer_codex_menu(
        &self,
        record: &SessionRecord,
        question: &str,
        options: &[String],
        answer: &str,
    ) -> Result<String, HubError> {
        let _turn = self.queue_runtime().paste_turn();
        let menu = self
            .codex_menu(record)
            .filter(|m| m.question == question && m.options == options)
            .ok_or_else(|| {
                StateError::Conflict(format!(
                    "{} no longer shows that menu: nothing was pressed",
                    record.name
                ))
            })?;
        let at = menu.picked(answer).ok_or_else(|| {
            StateError::Invalid(format!(
                "{answer:?} is not one of its choices: {}",
                menu.options.join(" | ")
            ))
        })?;
        let wrote = self
            .live_session(&record.id)
            .map(|pty| pty.write(at.to_string().into_bytes()));
        match wrote {
            Some(WriteOutcome::Queued) => Ok(format!("chose {}", menu.options[at - 1])),
            other => {
                Err(StateError::Conflict(format!("could not type the answer ({other:?})")).into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(name: &str) -> Vec<String> {
        let path = format!("{}/detect/fixtures/{name}.txt", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn the_rate_limit_menu_is_read_with_its_choices() {
        let menu = Menu::on(&rows("codex-rate-limit-switch")).unwrap();
        assert_eq!(
            menu.question,
            "Approaching rate limits. Switch to gpt-6-luna for lower credit usage?"
        );
        assert_eq!(
            menu.options,
            [
                "Switch to gpt-6-luna",
                "Keep current model",
                "Keep current model (never show again)"
            ]
        );
        assert_eq!(menu.picked("keep current model"), Some(2));
        assert_eq!(menu.picked("3"), Some(3));
        assert_eq!(menu.picked("4"), None);
        assert_eq!(menu.picked("yes"), None);
    }

    #[test]
    fn no_other_codex_screen_is_that_menu() {
        for name in [
            "codex-hooks-review",
            "codex-trust-current",
            "codex-approval-exec",
            "codex-idle",
            "codex-question",
        ] {
            assert_eq!(Menu::on(&rows(name)), None, "{name}");
        }
        let mut answered = rows("codex-rate-limit-switch");
        answered.extend(rows("codex-idle"));
        assert_eq!(Menu::on(&answered), None);
    }
}
