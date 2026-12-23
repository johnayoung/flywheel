use crate::telemetry::event::AskQuestion;

const HEADER: &str = "Question ";
const WRITE_IN: &str = "Write-in...";
const YOUR_ANSWER: &str = "Your answer:";
const MENU_FOOTER: &str = "↑/↓ ";
const WRITE_IN_FOOTER: &str = "enter Submit";
const PICKED: &str = "✓ ";
const CUT: char = '\u{2026}';

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub label: String,
    pub ticked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    pub at: usize,
    pub of: usize,
    pub question: String,
    pub options: Vec<Shown>,
    pub cursor: Option<usize>,
    pub written: Option<String>,
}

pub fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

fn same(shown: &str, known: &str) -> bool {
    let known = squash(known);
    match known.strip_suffix(CUT) {
        Some(head) => shown.starts_with(head),
        None => shown == known,
    }
}

fn header(row: &str) -> Option<(usize, usize, &str)> {
    let (count, text) = row.strip_prefix(HEADER)?.split_once(": ")?;
    let (at, of) = count.split_once('/')?;
    let (at, of) = (at.parse().ok()?, of.parse().ok()?);
    (1..=of).contains(&at).then_some((at, of, text))
}

fn option(row: &str, number: usize) -> Option<(bool, &str)> {
    let (chosen, rest) = match row.strip_prefix("> ") {
        Some(rest) => (true, rest),
        None => (false, row.strip_prefix("  ")?),
    };
    let label = rest.strip_prefix(&format!("{number}. "))?;
    Some((chosen, label))
}

fn ticked(label: &str) -> (Option<bool>, &str) {
    if let Some(rest) = label.strip_prefix("[ ] ") {
        return (Some(false), rest);
    }
    match ["[x] ", PICKED].iter().find_map(|m| label.strip_prefix(m)) {
        Some(rest) => (Some(true), rest),
        None => (None, label),
    }
}

impl Dialog {
    pub fn on(rows: &[String]) -> Option<Self> {
        let top = rows.iter().rposition(|row| header(row).is_some())?;
        let (at, of, text) = header(&rows[top])?;
        let titled = rows[..top]
            .iter()
            .rev()
            .map(|row| row.trim())
            .filter(|row| !row.is_empty());
        let mut titled = titled.skip_while(|row| row.chars().all(|c| c == '─'));
        if titled.next() != Some("Question") {
            return None;
        }
        let mut dialog = Self {
            at,
            of,
            question: squash(text),
            options: Vec::new(),
            cursor: None,
            written: None,
        };
        let mut closed = false;
        for row in &rows[top + 1..] {
            let trimmed = row.trim();
            let footer = match dialog.written {
                Some(_) => WRITE_IN_FOOTER,
                None => MENU_FOOTER,
            };
            if !dialog.options.is_empty() && trimmed.starts_with(footer) {
                closed = true;
                break;
            }
            if let Some(written) = &mut dialog.written {
                written.push_str(&squash(row));
            } else if let Some((chosen, label)) = option(row, dialog.options.len() + 1) {
                if chosen {
                    dialog.cursor = Some(dialog.options.len());
                }
                let (ticked, label) = ticked(label);
                dialog.options.push(Shown {
                    label: squash(label),
                    ticked,
                });
            } else if !dialog.options.is_empty() && trimmed == YOUR_ANSWER {
                dialog.written = Some(String::new());
            } else {
                let text = dialog
                    .options
                    .last_mut()
                    .map_or(&mut dialog.question, |last| &mut last.label);
                text.push_str(&squash(row));
            }
        }
        let write_in = dialog.options.pop()?;
        (closed && write_in.label == WRITE_IN && write_in.ticked.is_none()).then_some(dialog)
    }

    pub fn shows(&self, questions: &[AskQuestion], at: usize) -> bool {
        let Some(asked) = questions.get(at) else {
            return false;
        };
        self.at == at + 1
            && self.of == questions.len()
            && same(&self.question, &asked.text)
            && self.options.len() == asked.options.len()
            && self
                .options
                .iter()
                .zip(&asked.options)
                .all(|(shown, known)| same(&shown.label, &known.label))
    }

    pub fn untouched(&self) -> bool {
        self.written.is_none() && self.options.iter().all(|o| o.ticked != Some(true))
    }

    pub fn on_write_in(&self) -> bool {
        self.cursor == Some(self.options.len())
    }
}

#[cfg(test)]
mod tests;
