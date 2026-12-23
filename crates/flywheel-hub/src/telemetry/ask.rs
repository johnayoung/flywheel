use super::summary;
use serde::{Deserialize, Serialize};

use super::event::{AskChoice, AskKind, AskQuestion, HoldKind, QuestionType, TextFormat};

pub const DIALOG: &str = "dialog";
pub const MIN_CONTEXT_CHARS: usize = 40;
pub const MAX_QUESTIONS: usize = 8;
const MAX_CHOICES: usize = 6;
const MAX_MULTI: usize = 12;
const BLOCK_CAP: usize = 2000;
const TYPES: &str = "choice (pick one of options), multi (pick any of options), confirm (yes or \
                     no), text (a typed value; format plain, long, email, url, phone, number, \
                     date or path), output (pasted command output)";

pub fn ask_problem(input: &serde_json::Value) -> Option<String> {
    let text = |key: &str| {
        input
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
    };
    let Some(headline) = text("text").or_else(|| text("question")) else {
        return Some("give text: the ask in one plain sentence".into());
    };
    let kind = AskKind::parse(text("kind").unwrap_or("answer"));
    let approval = text("hold").and_then(HoldKind::parse) == Some(HoldKind::AwaitingApproval);
    let asked = input.get("questions").filter(|q| !q.is_null());
    if let Some(problem) = asked.and_then(questions_problem) {
        return Some(problem);
    }
    let by_number = ["by number", "which ones"]
        .iter()
        .any(|w| headline.to_lowercase().contains(w));
    if let Some(count) = enumerated(headline, true, by_number) {
        return Some(format!(
            "text lists {count} questions in prose; keep text one plain sentence and put each \
             question in questions, with the type that fits it: {TYPES}"
        ));
    }
    if kind == AskKind::Answer
        && !approval
        && asked.is_none()
        && let Some(count) = text("context").and_then(|c| enumerated(c, false, by_number))
    {
        return Some(format!(
            "context numbers {count} questions in prose; put each in questions, with the type \
             that fits it: {TYPES}"
        ));
    }
    if kind == AskKind::Decide && asked.is_none() {
        let options = input
            .get("options")
            .and_then(serde_json::Value::as_array)
            .map_or(0, |o| {
                o.iter()
                    .filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
                    .count()
            });
        if options < 2 {
            return Some("a decide ask gives at least 2 options, recommended first".into());
        }
    }
    if kind == AskKind::Decide || approval {
        let what = if approval {
            "an approval"
        } else {
            "a decide ask"
        };
        if text("context").is_none_or(|c| c.chars().count() < MIN_CONTEXT_CHARS) {
            return Some(format!(
                "{what} gives context: the situation, what each answer leads to, and why you \
                 recommend yours, so the operator decides from the card alone"
            ));
        }
        if text("recommendation").is_none() && asked.is_none() {
            return Some(format!(
                "{what} gives recommendation: the answer you would pick"
            ));
        }
    }
    None
}

struct Mark {
    style: usize,
    n: usize,
    at: usize,
}

fn enumerated(prose: &str, letters: bool, by_number: bool) -> Option<usize> {
    let chars: Vec<char> = prose.chars().collect();
    let mut found: Vec<Mark> = Vec::new();
    let mut lettered: Vec<Mark> = Vec::new();
    for (i, &c) in chars.iter().enumerate() {
        if i == 0 || chars[i - 1] == '\n' {
            let at = i + chars[i..]
                .iter()
                .take_while(|c| **c == ' ' || **c == '\t')
                .count();
            let digits = chars[at..]
                .iter()
                .take_while(|d| d.is_ascii_digit())
                .count();
            if digits > 0
                && chars.get(at + digits) == Some(&'.')
                && chars
                    .get(at + digits + 1)
                    .is_some_and(|c| c.is_whitespace())
                && let Ok(n) = chars[at..at + digits].iter().collect::<String>().parse()
            {
                found.push(Mark { style: 0, n, at });
            }
        }
        let open = c == '(';
        let before = i.checked_sub(1).map(|b| chars[b]);
        let bounded = if open {
            before.is_none_or(|b| !b.is_alphanumeric() && b != '_')
        } else {
            before.is_none_or(char::is_whitespace)
        };
        if !bounded {
            continue;
        }
        let at = i + usize::from(open);
        let digits = chars[at..]
            .iter()
            .take_while(|d| d.is_ascii_digit())
            .count();
        if chars.get(at + digits.max(1)) != Some(&')') {
            continue;
        }
        if (1..=2).contains(&digits) {
            let n: String = chars[at..at + digits].iter().collect();
            if let Ok(n) = n.parse() {
                found.push(Mark {
                    style: 1 + usize::from(open),
                    n,
                    at: i,
                });
            }
        } else if digits == 0 && chars[at].is_ascii_lowercase() {
            lettered.push(Mark {
                style: usize::from(open),
                n: usize::from(chars[at] as u8 - b'a') + 1,
                at: i,
            });
        }
    }
    let item = |marks: &[Mark], k: usize| -> String {
        let mark = &marks[k];
        let next = marks[k + 1..]
            .iter()
            .find(|m| m.style == mark.style)
            .map_or(chars.len(), |m| m.at);
        let mut end = next;
        for j in mark.at..next {
            let line_end = chars[j] == '\n'
                && (mark.style == 0 && chars.get(j + 1).is_some_and(|c| !c.is_whitespace())
                    || chars.get(j + 1) == Some(&'\n'));
            if line_end {
                end = j;
                break;
            }
        }
        chars[mark.at..end].iter().collect()
    };
    let cued = |at: usize| {
        let before: String = chars[..at].iter().collect();
        let line = before.trim_end().rsplit('\n').next().unwrap_or("");
        let lead = sentences(line).last().copied().unwrap_or("").to_lowercase();
        lead.contains("reply") || lead.contains("answer")
    };
    let runs = |marks: &[Mark], few: usize| {
        let mut best = 0;
        for style in 0..3 {
            let mut run: Vec<usize> = Vec::new();
            let mut close = |run: &[usize]| {
                let asks = run.iter().all(|&k| item(marks, k).contains('?'));
                let counts = run.len() >= 2
                    && (asks || run.len() >= few || by_number || cued(marks[run[0]].at));
                if counts {
                    best = best.max(run.len());
                }
            };
            for (k, mark) in marks.iter().enumerate().filter(|(_, m)| m.style == style) {
                if mark.n == run.len() + 1 {
                    run.push(k);
                } else if mark.n == 1 {
                    close(&run);
                    run = vec![k];
                }
            }
            close(&run);
        }
        best
    };
    let count = if letters {
        runs(&found, usize::MAX).max(runs(&lettered, 3))
    } else {
        runs(&found, usize::MAX)
    };
    (count >= 2).then_some(count)
}

fn questions_problem(asked: &serde_json::Value) -> Option<String> {
    let Some(list) = asked.as_array().filter(|l| !l.is_empty()) else {
        return Some(format!(
            "questions is a list of 1-{MAX_QUESTIONS} questions; leave it out to ask one thing"
        ));
    };
    if list.len() > MAX_QUESTIONS {
        return Some(format!(
            "at most {MAX_QUESTIONS} questions in one ask; ask the rest after these are answered"
        ));
    }
    for (i, question) in list.iter().enumerate() {
        let n = i + 1;
        if let Some(problem) = question_problem(n, question) {
            return Some(problem);
        }
    }
    None
}

fn question_problem(n: usize, question: &serde_json::Value) -> Option<String> {
    use serde_json::Value;
    if question
        .get("text")
        .and_then(Value::as_str)
        .is_none_or(|t| t.trim().is_empty())
    {
        return Some(format!("question {n} gives text: the question itself"));
    }
    let kind = match question.get("type") {
        None | Some(Value::Null) => QuestionType::Choice,
        Some(Value::String(word)) => match QuestionType::parse(&word.trim().to_ascii_lowercase()) {
            Some(kind) => kind,
            None => return Some(format!("question {n}: type is one of {TYPES}")),
        },
        Some(_) => return Some(format!("question {n}: type is one of {TYPES}")),
    };
    let listed = question.get("options").and_then(Value::as_array);
    if listed.is_some_and(|o| o.iter().any(|c| choice(c).is_none())) {
        return Some(format!(
            "question {n}: every option is a label (a string, or an object with label)"
        ));
    }
    let options = listed.map_or(0, Vec::len);
    let recommended = question.get("recommended").filter(|r| !r.is_null());
    let name = kind.as_str();
    match kind {
        QuestionType::Choice => {
            if options == 0 {
                return Some(format!(
                    "question {n} is a choice (the default type): give 2-{MAX_CHOICES} options \
                     and recommended, or set type to what it asks for: {TYPES}"
                ));
            }
            if !(2..=MAX_CHOICES).contains(&options) {
                return Some(format!(
                    "question {n} gives 2-{MAX_CHOICES} options, each a label (and an optional \
                     detail); to let the operator pick several, use type multi"
                ));
            }
            if recommended
                .and_then(Value::as_u64)
                .is_none_or(|r| r as usize >= options)
            {
                return Some(format!(
                    "question {n} gives recommended: the index (from 0) of the option you would \
                     pick"
                ));
            }
        }
        QuestionType::Multi => {
            if !(2..=MAX_MULTI).contains(&options) {
                return Some(format!(
                    "question {n} is a multi: give 2-{MAX_MULTI} options, each a label (and an \
                     optional detail)"
                ));
            }
            let indexes = recommended.map(|r| {
                r.as_array().is_some_and(|picks| {
                    picks
                        .iter()
                        .all(|p| p.as_u64().is_some_and(|p| (p as usize) < options))
                })
            });
            if indexes == Some(false) {
                return Some(format!(
                    "question {n} is a multi: recommended is a list of the option indexes (from \
                     0) you would pick, possibly empty, or left out"
                ));
            }
        }
        QuestionType::Confirm => {
            if options > 0 {
                return Some(format!(
                    "question {n} is a confirm, answered yes or no: leave options out (to pick \
                     from a list, use type choice)"
                ));
            }
            if recommended.is_some_and(|r| r.as_str().and_then(confirmed).is_none()) {
                return Some(format!(
                    "question {n} is a confirm: recommended is \"yes\" or \"no\", or left out"
                ));
            }
        }
        QuestionType::Text | QuestionType::Output => {
            if options > 0 {
                return Some(format!(
                    "question {n} is a {name} question, answered in the operator's own words: \
                     leave options out (to pick from options, use type choice or multi)"
                ));
            }
            if kind == QuestionType::Text
                && question
                    .get("format")
                    .filter(|f| !f.is_null())
                    .is_some_and(|f| {
                        f.as_str()
                            .and_then(|f| TextFormat::parse(&f.trim().to_ascii_lowercase()))
                            .is_none()
                    })
            {
                return Some(format!(
                    "question {n}: format is one of plain, long, email, url, phone, number, date, \
                     path"
                ));
            }
            for key in ["placeholder", "default", "command"] {
                if question
                    .get(key)
                    .is_some_and(|v| !v.is_null() && !v.is_string())
                {
                    return Some(format!("question {n}: {key} is a string"));
                }
            }
        }
    }
    None
}

fn confirmed(word: &str) -> Option<usize> {
    match word.trim().to_ascii_lowercase().as_str() {
        "yes" => Some(0),
        "no" => Some(1),
        _ => None,
    }
}

pub(super) fn choice(value: &serde_json::Value) -> Option<AskChoice> {
    let (label, detail) = match value {
        serde_json::Value::String(label) => (label.as_str(), None),
        serde_json::Value::Object(map) => (
            map.get("label").and_then(serde_json::Value::as_str)?,
            map.get("detail").and_then(serde_json::Value::as_str),
        ),
        _ => return None,
    };
    let label = summary::text(label);
    if label.is_empty() {
        return None;
    }
    Some(AskChoice {
        label,
        detail: detail
            .map(|d| summary::capped(d, summary::QUESTION_CAP))
            .filter(|d| !d.is_empty()),
    })
}

pub fn questions(input: &serde_json::Value) -> Vec<AskQuestion> {
    use serde_json::Value;
    let Some(list) = input.get("questions").and_then(Value::as_array) else {
        return Vec::new();
    };
    let field = |q: &Value, key: &str, cap: usize| {
        q.get(key)
            .and_then(Value::as_str)
            .map(|t| summary::capped(t, cap))
            .filter(|t| !t.is_empty())
    };
    list.iter()
        .take(MAX_QUESTIONS)
        .filter_map(|q| {
            let kind = match q.get("type").and_then(Value::as_str) {
                Some(word) => QuestionType::parse(&word.trim().to_ascii_lowercase())?,
                None => QuestionType::Choice,
            };
            let most = if kind == QuestionType::Multi {
                MAX_MULTI
            } else {
                MAX_CHOICES
            };
            let options: Vec<AskChoice> = q
                .get("options")
                .and_then(Value::as_array)
                .map(|o| o.iter().filter_map(choice).take(most).collect())
                .unwrap_or_default();
            let recommended = q.get("recommended");
            let mut question = AskQuestion {
                theme: field(q, "theme", summary::SUMMARY_CAP).unwrap_or_default(),
                text: field(q, "text", summary::QUESTION_CAP)?,
                why: field(q, "why", summary::QUESTION_CAP),
                kind,
                ..AskQuestion::default()
            };
            match kind {
                QuestionType::Choice => {
                    if options.len() < 2 {
                        return None;
                    }
                    question.recommended = Some(
                        recommended
                            .and_then(Value::as_u64)
                            .map_or(0, |r| r as usize)
                            .min(options.len() - 1),
                    );
                    question.options = options;
                }
                QuestionType::Multi => {
                    if options.len() < 2 {
                        return None;
                    }
                    let mut picks: Vec<usize> = recommended
                        .and_then(Value::as_array)
                        .map(|picks| {
                            picks
                                .iter()
                                .filter_map(Value::as_u64)
                                .map(|p| p as usize)
                                .filter(|&p| p < options.len())
                                .collect()
                        })
                        .unwrap_or_default();
                    picks.sort_unstable();
                    picks.dedup();
                    question.recommended_set = picks;
                    question.options = options;
                }
                QuestionType::Confirm => {
                    question.recommended = recommended.and_then(Value::as_str).and_then(confirmed);
                }
                QuestionType::Text => {
                    question.format = Some(
                        q.get("format")
                            .and_then(Value::as_str)
                            .and_then(|f| TextFormat::parse(&f.trim().to_ascii_lowercase()))
                            .unwrap_or_default(),
                    );
                    question.placeholder = field(q, "placeholder", summary::SUMMARY_CAP);
                    question.prefill = q
                        .get("default")
                        .and_then(Value::as_str)
                        .and_then(|d| summary::block(d, BLOCK_CAP));
                }
                QuestionType::Output => {
                    question.placeholder = field(q, "placeholder", summary::SUMMARY_CAP);
                    question.command = q
                        .get("command")
                        .and_then(Value::as_str)
                        .and_then(|c| summary::block(c, BLOCK_CAP));
                }
            }
            Some(question)
        })
        .collect()
}

pub fn recommended_picks(questions: &[AskQuestion]) -> Option<String> {
    let picks: Vec<String> = questions
        .iter()
        .enumerate()
        .filter_map(|(i, q)| {
            let pick = match q.kind {
                QuestionType::Choice => q.options.get(q.recommended?)?.label.clone(),
                QuestionType::Multi => {
                    let labels: Vec<&str> = q
                        .recommended_set
                        .iter()
                        .filter_map(|p| q.options.get(*p))
                        .map(|o| o.label.as_str())
                        .collect();
                    if labels.is_empty() {
                        return None;
                    }
                    labels.join(", ")
                }
                QuestionType::Confirm => ["Yes", "No"].get(q.recommended?)?.to_string(),
                QuestionType::Text => summary::text(q.prefill.as_deref()?),
                QuestionType::Output => return None,
            };
            Some(format!("{}. {pick}", i + 1))
        })
        .collect();
    (!picks.is_empty()).then(|| picks.join("; "))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Ask {
    pub kind: AskKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<AskQuestion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold: Option<HoldKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
    pub source: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub live: bool,
    pub since: i64,
}

const QUESTION_WINDOW: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inferred {
    pub text: String,
    pub questions: Vec<AskQuestion>,
    pub context: Option<String>,
}

const REPLY_CUES: [&str; 9] = [
    "let me know",
    "tell me",
    "reply with",
    "which do you want",
    "send me",
    "pass these",
    "your answer",
    "your reply",
    "your call",
];

const NO_REPLY_HEADS: [&str; 2] = ["no", "nothing"];
const NO_REPLY_TAILS: [&str; 2] = ["needed", "required"];

fn waives_reply(lower: &str) -> bool {
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        NO_REPLY_HEADS.contains(w)
            && words[i + 1..]
                .iter()
                .take(3)
                .any(|t| NO_REPLY_TAILS.contains(t))
    })
}

fn asks_for_reply(trailer: &[&str]) -> bool {
    let joined = trailer.join(" ");
    if sentences(&joined).last().is_some_and(|s| asks(s)) {
        return true;
    }
    let lower = joined.to_lowercase();
    REPLY_CUES.iter().any(|w| lower.contains(w)) && !waives_reply(&lower)
}

pub fn question(ending: &str) -> Option<Inferred> {
    let all: Vec<&str> = ending.lines().collect();
    let mut prose = Vec::new();
    let mut at = Vec::new();
    let mut fenced = false;
    for (i, line) in all.iter().enumerate() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if !fenced {
            prose.push(*line);
            at.push(i);
        }
    }
    let Some(block) = numbered_block(&prose) else {
        return closing(&prose).map(|text| Inferred {
            text,
            questions: Vec::new(),
            context: Some(ending.to_owned()),
        });
    };
    let lead_line = prose[..block.from]
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .filter(|l| l.ends_with(':'))
        .and_then(|l| sentences(l).last().copied());
    let lead = lead_line.map(|l| {
        summary::capped(
            &format!("{}.", l.trim_end_matches(':')),
            summary::ASK_TEXT_CAP,
        )
    });
    let trailer = &prose[block.to..];
    let after = closing(trailer);
    if after.is_none() && trailer.iter().any(|l| !l.trim().is_empty()) && !asks_for_reply(trailer) {
        return None;
    }
    let before = all[..at[block.from]].join("\n");
    let mut context = before.trim_end();
    if after.is_none()
        && let Some(sentence) = lead_line
    {
        context = context.strip_suffix(sentence).unwrap_or(context).trim_end();
    }
    let context = context.trim_start_matches('\n');
    let text = after
        .or(lead)
        .or_else(|| opening(&prose[..block.from]))
        .unwrap_or_else(|| format!("{} questions in the closing message.", block.items.len()));
    Some(Inferred {
        text,
        questions: block.items.iter().map(|i| item_question(i)).collect(),
        context: Some(context.to_owned()).filter(|c| !c.trim().is_empty()),
    })
}

fn closing(prose: &[&str]) -> Option<String> {
    let joined = prose.join("\n");
    let last = joined
        .split("\n\n")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .last()?;
    let sentences = sentences(last);
    let from = sentences.len().saturating_sub(QUESTION_WINDOW);
    let first = (from..sentences.len()).find(|&i| asks(sentences[i]))?;
    let text = sentences[first..].join(" ");
    Some(tail_line(&text))
}

fn opening(prose: &[&str]) -> Option<String> {
    let joined = prose.join("\n");
    let first = joined
        .split("\n\n")
        .map(|p| p.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|p| !p.is_empty())?;
    let sentence = sentences(&first).first().copied()?;
    Some(summary::capped(sentence, summary::ASK_TEXT_CAP))
}

fn stated_default(plain: &str) -> Option<(String, String, Option<String>)> {
    parenthesized_default(plain).or_else(|| trailing_default(plain))
}

fn trailing_default(plain: &str) -> Option<(String, String, Option<String>)> {
    const LEAD: &str = "default:";
    let asked = plain.find('?')?;
    let lower = plain.to_ascii_lowercase();
    let start = lower
        .match_indices(LEAD)
        .map(|(i, _)| i)
        .filter(|&i| i > asked)
        .find(|&i| plain[..i].trim_end().ends_with(['?', '.', '!']))?;
    let after = plain[start + LEAD.len()..].trim();
    let parts = sentences(after);
    let value = parts.first()?.trim_end_matches('.').trim();
    if value.is_empty() {
        return None;
    }
    let reason = Some(parts[1..].join(" ")).filter(|r| !r.is_empty());
    Some((
        plain[..start].trim_end().to_owned(),
        value.to_owned(),
        reason,
    ))
}

fn parenthesized_default(plain: &str) -> Option<(String, String, Option<String>)> {
    const OPEN: &str = "(default:";
    let start = plain.to_ascii_lowercase().find(OPEN)?;
    let mut depth = 0usize;
    let close = plain[start..].char_indices().find_map(|(i, c)| {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(start + i);
                }
            }
            _ => {}
        }
        None
    })?;
    let inner = plain[start + OPEN.len()..close].trim();
    let parts = sentences(inner);
    let value = parts.first()?.trim_end_matches('.').trim();
    if value.is_empty() {
        return None;
    }
    let reason = Some(parts[1..].join(" ")).filter(|r| !r.is_empty());
    let rest = format!(
        "{} {}",
        plain[..start].trim_end(),
        plain[close + 1..].trim_start()
    );
    Some((rest.trim().to_owned(), value.to_owned(), reason))
}

struct Block {
    from: usize,
    to: usize,
    items: Vec<String>,
}

fn numbered_block(lines: &[&str]) -> Option<Block> {
    let mut blocks: Vec<Block> = Vec::new();
    let mut open: Option<Block> = None;
    let mut gap = false;
    for (i, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            gap = true;
            continue;
        }
        if let Some((n, rest)) = item_start(line) {
            match open.as_mut() {
                Some(block) if n == block.items.len() + 1 => {
                    block.items.push(rest.to_owned());
                    block.to = i + 1;
                }
                _ => {
                    blocks.extend(open.take());
                    open = (n == 1).then(|| Block {
                        from: i,
                        to: i + 1,
                        items: vec![rest.to_owned()],
                    });
                }
            }
        } else if let Some(block) = open.as_mut() {
            if gap && !line.starts_with([' ', '\t']) {
                blocks.extend(open.take());
            } else if let Some(item) = block.items.last_mut() {
                item.push(' ');
                item.push_str(line.trim());
                block.to = i + 1;
            }
        }
        gap = false;
    }
    blocks.extend(open);
    blocks
        .into_iter()
        .rev()
        .find(|b| b.items.len() >= 2 && b.items.iter().all(|i| i.contains('?')))
}

fn item_start(line: &str) -> Option<(usize, &str)> {
    let indent = line.len() - line.trim_start().len();
    if indent > 3 {
        return None;
    }
    let trimmed = line.trim_start();
    let digits = trimmed.len()
        - trimmed
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .len();
    if !(1..=2).contains(&digits) {
        return None;
    }
    let rest = trimmed[digits..].strip_prefix(['.', ')'])?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some((trimmed[..digits].parse().ok()?, rest.trim()))
}

fn item_question(item: &str) -> AskQuestion {
    let mut theme = String::new();
    let mut rest = item.trim();
    if let Some(bold) = rest.strip_prefix("**")
        && let Some(close) = bold.find("**")
    {
        let inner = bold[..close].trim();
        let after = &bold[close + 2..];
        if let Some(name) = inner.strip_suffix(':') {
            theme = summary::text(name);
            rest = after.trim();
        } else if let Some(after) = after.strip_prefix(':') {
            theme = summary::text(inner);
            rest = after.trim();
        }
    }
    let mut plain = rest.replace("**", "");
    let mut prefill = None;
    let mut reason = None;
    if let Some((rest, value, why)) = stated_default(&plain) {
        plain = rest;
        prefill = summary::block(&value, BLOCK_CAP);
        reason = why;
    }
    let (text, why) = match plain.find('?') {
        Some(end) => plain.split_at(end + 1),
        None => (plain.as_str(), ""),
    };
    let why = [reason.as_deref().unwrap_or(""), why.trim()]
        .iter()
        .filter(|w| !w.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    AskQuestion {
        theme,
        text: summary::capped(text, summary::QUESTION_CAP),
        why: Some(summary::capped(&why, summary::QUESTION_CAP)).filter(|w| !w.is_empty()),
        kind: QuestionType::Text,
        format: Some(TextFormat::Plain),
        prefill,
        ..AskQuestion::default()
    }
}

fn sentences(paragraph: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = paragraph.as_bytes();
    for (i, c) in paragraph.char_indices() {
        if matches!(c, '.' | '?' | '!') {
            let next = bytes.get(i + 1).copied();
            if next.is_none_or(|b| b.is_ascii_whitespace()) {
                let s = paragraph[start..=i].trim();
                if !s.is_empty() {
                    out.push(s);
                }
                start = i + 1;
            }
        }
    }
    let rest = paragraph[start..].trim();
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

fn asks(sentence: &str) -> bool {
    sentence
        .trim_end_matches(['*', '_', '`', ')', '"', '\'', ' '])
        .ends_with('?')
}

fn tail_line(text: &str) -> String {
    let cap = summary::ASK_TEXT_CAP;
    let line = summary::capped(&text.replace('\n', " "), cap);
    if text.chars().count() <= cap {
        return line;
    }
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let skip = collapsed.chars().count().saturating_sub(cap - 1);
    let tail: String = collapsed.chars().skip(skip).collect();
    format!("\u{2026}{}", summary::capped(&tail, cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(ending: &str) -> Option<String> {
        question(ending).map(|i| i.text)
    }

    #[test]
    fn a_closing_question_is_an_ask() {
        assert_eq!(
            asked("Done: the board is gone.\n\nShould I delete the mockup branch too?").as_deref(),
            Some("Should I delete the mockup branch too?")
        );
        assert_eq!(
            asked("Want me to start with step 0? I'd run the spec first. It is small.").as_deref(),
            Some("Want me to start with step 0? I'd run the spec first. It is small.")
        );
        assert_eq!(
            asked("**Should I commit the mockup?**").as_deref(),
            Some("**Should I commit the mockup?**")
        );
        assert!(question("Should I go?").unwrap().questions.is_empty());
    }

    #[test]
    fn a_report_is_not_an_ask() {
        assert_eq!(asked("All green. Nothing else is pending from me."), None);
        assert_eq!(
            asked("Why did it fail?\n\nIt was the lock. Fixed and pushed."),
            None
        );
        assert_eq!(asked("Run:\n```\ntest -f x || echo missing?\n```"), None);
        assert_eq!(asked(""), None);
        assert_eq!(
            asked("Shipped:\n\n1. the parser\n2. the board\n\nAll green."),
            None
        );
        assert_eq!(asked("Done.\n\n```\n1. a?\n2. b?\n```\n\nAll green."), None);
    }

    #[test]
    fn a_long_question_keeps_its_end() {
        let long = format!("{} is that right?", "word ".repeat(300));
        let got = asked(&long).unwrap();
        assert!(got.starts_with('\u{2026}'), "{got}");
        assert!(got.ends_with("is that right?"), "{got}");
        assert!(got.chars().count() <= summary::ASK_TEXT_CAP + 1);
        let normal = format!("{} is that right?", "word ".repeat(80));
        assert!(!asked(&normal).unwrap().contains('\u{2026}'));
    }

    #[test]
    fn numbered_questions_anywhere_in_a_closing_message_are_its_questions() {
        let ending = "I've written a first draft but can't finalize it yet.\n\nBefore I can finish it I need three answers from the operator:\n\n1. **Recipients:** who does the email go to? My suggestion is the immediate team plus their manager.\n2. **Tone:** formal or casual? I'd go casual.\n3. Keep the risks section,\n   or drop it? I'd keep it.\n\nclaude 2: please pass these questions to the operator and send me their reply.";
        let got = question(ending).unwrap();
        assert_eq!(
            got.text,
            "Before I can finish it I need three answers from the operator."
        );
        assert_eq!(got.questions.len(), 3);
        assert!(got.questions.iter().all(|q| q.kind == QuestionType::Text));
        assert_eq!(got.questions[0].theme, "Recipients");
        assert_eq!(got.questions[0].text, "who does the email go to?");
        assert_eq!(
            got.questions[0].why.as_deref(),
            Some("My suggestion is the immediate team plus their manager.")
        );
        assert_eq!(got.questions[1].theme, "Tone");
        assert_eq!(got.questions[2].theme, "");
        assert_eq!(got.questions[2].text, "Keep the risks section, or drop it?");
        let after =
            question("Two things:\n1) Which region?\n2) Which size?\n\nShall I wait?").unwrap();
        assert_eq!(after.text, "Shall I wait?");
        assert_eq!(after.questions.len(), 2);
    }

    #[test]
    fn numbered_questions_before_a_closing_report_are_not_an_ask() {
        let report = "Done, all landed.\n\nOpen questions for later, nothing blocks:\n1. Should the cap be 2000?\n2. Do we want caching?\n\nAll green, nothing needed from you.";
        assert_eq!(question(report), None);
        let last = question("Before I go on:\n1. Which region?\n2. Which size?").unwrap();
        assert_eq!(last.questions.len(), 2);
        let deferred = question(
            "Two things:\n1. Which region?\n2. Which size?\n\nSend me the reply and I will finish.",
        )
        .unwrap();
        assert_eq!(deferred.questions.len(), 2);
    }

    #[test]
    fn a_trailer_that_says_no_reply_is_needed_is_not_an_ask() {
        for trailer in [
            "All green, no answer needed.",
            "Nothing needed from you; I answered these myself.",
            "No reply needed, these are answered in the doc.",
            "Questions for the retro, not needed now.",
            "Let me know if it breaks; no answer needed.",
            "Tell me later, no action required.",
        ] {
            let ending = format!("Done.\n\n1. Should X?\n2. Should Y?\n\n{trailer}");
            assert_eq!(question(&ending), None, "{trailer}");
        }
        for trailer in [
            "Let me know and I will finish.",
            "Reply with the numbers.",
            "Which do you want first.",
            "Once you pick, I finish. Shall I wait?",
            "Reply with the numbers; no reply by Friday means I take the defaults.",
            "Let me know. If no answer comes, I will hold.",
            "Tell me which are not needed and I will drop them.",
        ] {
            let ending = format!("Done.\n\n1. Should X?\n2. Should Y?\n\n{trailer}");
            assert!(question(&ending).is_some(), "{trailer}");
        }
        assert_eq!(
            question("Done.\n\n1. Should X?\n2. Should Y?\n\nThat answers the review."),
            None
        );
    }

    #[test]
    fn an_inferred_headline_is_the_first_sentence_before_its_questions() {
        let trial = "I've written a first draft to `$FLYWHEEL_SCRATCH/update.md` but can't finalize it yet. It has three short sections (Shipped, In progress, Risks), and every item is invented placeholder content tagged `[DRAFT]` under a draft banner. No repository files were touched.\n\nBefore I can finish it I need three answers from the operator:\n\n1. **Recipients:** who does the email go to? My suggestion is the immediate team plus their manager, because the draft's level of detail fits that group.\n2. **Tone:** formal or casual? I'd go casual, since it's an internal weekly team update. If the email is going to leadership or outside the team, say formal.\n3. **Risks section:** keep it or drop it? I'd keep it, because flagging blockers early is the main thing a weekly update is for. Drop it if the audience is senior or external and you'd rather raise risks separately.\n\nclaude 2: please pass these questions to the operator and send me their reply. Once I have it I'll finalize the file and report back, quoting the reply word for word.";
        let got = question(trial).unwrap();
        assert_eq!(
            got.text,
            "Before I can finish it I need three answers from the operator."
        );
        assert_eq!(got.questions.len(), 3);
        let repilot = "I've written a first draft to `scratch/update.md`. It's marked as a draft in a comment at the top and in the title. The team, numbers and dates in it are made up, and it uses the defaults below for now.\n\n1. Who should it go to? (Default: the engineering team list.)\n2. Should the tone be formal or casual? (Default: casual. I recommend it because it is an internal update.)\n3. Should I keep the Risks section? (default: keep it (it is short). I recommend that because blockers surface early.)\n\nReply with the numbers; no reply by Friday means I take the defaults.";
        let got = question(repilot).unwrap();
        assert_eq!(
            got.text,
            "I've written a first draft to `scratch/update.md`."
        );
        let q: Vec<(&str, Option<&str>, Option<&str>)> = got
            .questions
            .iter()
            .map(|q| (q.text.as_str(), q.prefill.as_deref(), q.why.as_deref()))
            .collect();
        assert_eq!(
            q,
            vec![
                (
                    "Who should it go to?",
                    Some("the engineering team list"),
                    None
                ),
                (
                    "Should the tone be formal or casual?",
                    Some("casual"),
                    Some("I recommend it because it is an internal update.")
                ),
                (
                    "Should I keep the Risks section?",
                    Some("keep it (it is short)"),
                    Some("I recommend that because blockers surface early.")
                ),
            ]
        );
        assert!(got.questions.iter().all(|q| q.kind == QuestionType::Text));
        assert_eq!(
            recommended_picks(&got.questions).as_deref(),
            Some("1. the engineering team list; 2. casual; 3. keep it (it is short)")
        );
        let bare =
            question("```\nlog\n```\n1. Which region?\n2. Which size?\n\nLet me know.").unwrap();
        assert_eq!(bare.text, "2 questions in the closing message.");
    }

    #[test]
    fn a_default_without_parentheses_is_prefilled() {
        let ending = "Two choices before I finish.\n\n1. Who should it go to? Default: the team list.\n2. Tone? Default: casual. I recommend it because it is internal.\n3. Keep the Risks section? I'd say the default: is that we keep it.\n4. Which day? Mondays are quiet. Default: Monday\n\nReply with the numbers.";
        let got = question(ending).unwrap();
        let q: Vec<(&str, Option<&str>, Option<&str>)> = got
            .questions
            .iter()
            .map(|q| (q.text.as_str(), q.prefill.as_deref(), q.why.as_deref()))
            .collect();
        assert_eq!(
            q,
            vec![
                ("Who should it go to?", Some("the team list"), None),
                (
                    "Tone?",
                    Some("casual"),
                    Some("I recommend it because it is internal.")
                ),
                (
                    "Keep the Risks section?",
                    None,
                    Some("I'd say the default: is that we keep it.")
                ),
                ("Which day?", Some("Monday"), Some("Mondays are quiet.")),
            ]
        );
        assert_eq!(stated_default("Default: casual. Tone?"), None);
    }

    #[test]
    fn an_inferred_card_context_is_the_prose_before_its_questions() {
        let ending = "I drafted it to `update.md`.\n\n```\nsome: output\n```\n\nBefore I finish I need two answers:\n\n1. **Tone:** formal or casual?\n2. Keep the risks section?\n\nLet me know. Thanks!";
        let got = question(ending).unwrap();
        assert_eq!(got.text, "Before I finish I need two answers.");
        assert_eq!(
            got.context.as_deref(),
            Some("I drafted it to `update.md`.\n\n```\nsome: output\n```")
        );
        let bare = question("1. Which region?\n2. Which size?\n\nLet me know.").unwrap();
        assert_eq!(bare.context, None);
        let lead = question("Context here. Two things:\n1) Which region?\n2) Which size?").unwrap();
        assert_eq!(lead.context.as_deref(), Some("Context here."));
        let plain = "us-east-1 is cheaper.\n\nWhich region?";
        assert_eq!(question(plain).unwrap().context.as_deref(), Some(plain));
    }

    #[test]
    fn numbered_or_lettered_prose_is_counted_only_in_sequence() {
        assert_eq!(enumerated("(1) a? (2) b? (3) c?", false, false), Some(3));
        assert_eq!(enumerated("1) a? 2) b?", false, false), Some(2));
        assert_eq!(enumerated("Intro\n1. a?\n2. b?\n", false, false), Some(2));
        assert_eq!(
            enumerated("minor (2.4.0) or major (3.0.0)?", false, false),
            None
        );
        assert_eq!(enumerated("(2) then (3)?", false, false), None);
        assert_eq!(enumerated("f(1) and f(2)?", false, false), None);
        assert_eq!(enumerated("(a) name? and (b) dir?", false, false), None);
        assert_eq!(enumerated("(a) name? and (b) dir?", true, false), Some(2));
        assert_eq!(enumerated("version 1. Then 2. done?", false, false), None);
    }

    #[test]
    fn only_numbered_questions_or_requested_replies_count() {
        assert_eq!(
            enumerated("Found:\n1. a.\n2. b.\n\nWhich?", false, false),
            None
        );
        assert_eq!(enumerated("1) a 2) b", false, false), None);
        assert_eq!(enumerated("1) a 2) b", false, true), Some(2));
        assert_eq!(
            enumerated(
                "Please reply with: (1) the bump; (2) the date.",
                false,
                false
            ),
            Some(2)
        );
        assert_eq!(
            enumerated("1. Which region?\n2. Which size.\n", false, false),
            None
        );
    }

    #[test]
    fn a_context_listing_steps_or_findings_is_not_refused() {
        let approval = serde_json::json!({
            "text": "Approve landing the branch?", "hold": "awaiting_approval",
            "recommendation": "Approve",
            "context": "Landing will:\n1. Merge feat/x into main.\n2. Run the full gate.\n3. Delete the worktree."});
        assert_eq!(ask_problem(&approval), None);
        let asking = serde_json::json!({
            "text": "Approve these?", "hold": "awaiting_approval", "recommendation": "Yes",
            "context": "Two choices before landing:\n1. Squash the commits?\n2. Delete the branch?"});
        assert_eq!(ask_problem(&asking), None);
        let findings = serde_json::json!({
            "text": "Which region should the bucket live in?",
            "context": "What I found:\n1. us-east-1 has the data.\n2. eu-west-1 has the users."});
        assert_eq!(ask_problem(&findings), None);
        let prose = serde_json::json!({
            "text": "Two answers before I go on.",
            "context": "Tell me:\n1. Which region should it live in?\n2. How big?"});
        assert!(ask_problem(&prose).is_some_and(|p| p.contains("numbers 2 questions")));
        let requested = serde_json::json!({
            "text": "Three facts for the release plan.",
            "context": "Please reply with: (1) the bump; (2) the publish date; (3) wording to avoid."});
        assert!(ask_problem(&requested).is_some_and(|p| p.contains("numbers 3 questions")));
    }

    #[test]
    fn a_two_way_lettered_headline_is_one_question() {
        let decide = serde_json::json!({
            "kind": "decide", "text": "Keep (a) the cache or (b) drop it?",
            "options": ["Keep the cache", "Drop it"], "recommendation": "Keep the cache",
            "context": "The cache saves two minutes per build but holds stale artifacts."});
        assert_eq!(ask_problem(&decide), None);
        let three = serde_json::json!({"text": "Do (a) the docs, (b) the tests and (c) the code?"});
        assert!(ask_problem(&three).is_some_and(|p| p.contains("lists 3 questions")));
        let each = serde_json::json!({"text": "Two things: (a) which name? (b) which dir?"});
        assert!(ask_problem(&each).is_some_and(|p| p.contains("lists 2 questions")));
        let replied =
            serde_json::json!({"text": "In your reply also give (a) your name and (b) your dir."});
        assert!(ask_problem(&replied).is_some_and(|p| p.contains("lists 2 questions")));
    }

    #[test]
    fn old_questions_read_as_choices() {
        let old: AskQuestion = serde_json::from_value(serde_json::json!({
            "theme": "Hub", "text": "Which?", "options": [{"label": "a"}, {"label": "b"}],
            "recommended": 1}))
        .unwrap();
        assert_eq!(old.kind, QuestionType::Choice);
        assert_eq!(old.recommended, Some(1));
        let served = serde_json::to_value(&old).unwrap();
        assert_eq!(served["type"], "choice");
        assert!(served.get("recommended_set").is_none());
        assert!(served.get("format").is_none());
    }
}
