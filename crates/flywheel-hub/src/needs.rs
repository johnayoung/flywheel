use crate::telemetry::event::{AskQuestion, QuestionType, TextFormat};
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const SKIPPED: &str = "(skipped)";
pub const ANSWER_OR_SKIP: &str = "Answer this, or Skip.";
const RECOMMENDED: &str = " (recommended)";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indices: Option<Vec<usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub yes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skipped: bool,
}

impl Answer {
    pub fn skip() -> Self {
        Self {
            skipped: true,
            ..Self::default()
        }
    }

    pub fn pick(index: usize) -> Self {
        Self {
            index: Some(index),
            ..Self::default()
        }
    }

    pub fn picks(indices: Vec<usize>) -> Self {
        Self {
            indices: Some(indices),
            ..Self::default()
        }
    }

    pub fn yes(yes: bool) -> Self {
        Self {
            yes: Some(yes),
            ..Self::default()
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskAnswer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answers: Vec<Answer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub preview: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub question: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.question {
            Some(i) => write!(f, "question {}: {}", i + 1, self.message),
            None => f.write_str(&self.message),
        }
    }
}

fn problem(question: Option<usize>, message: impl Into<String>) -> Problem {
    Problem {
        question,
        message: message.into(),
    }
}

pub fn label_of(q: &AskQuestion) -> &str {
    let raw = if q.theme.is_empty() {
        q.text.as_str()
    } else {
        q.theme.as_str()
    };
    let trimmed = raw.trim_end();
    let stripped = trimmed.trim_end_matches(['?', ':']);
    if stripped.len() == trimmed.len() {
        raw
    } else {
        stripped.trim_end()
    }
}

pub fn has_recommendation(q: &AskQuestion) -> bool {
    match q.kind {
        QuestionType::Multi => !q.recommended_set.is_empty(),
        QuestionType::Text => q.prefill.as_deref().is_some_and(|d| !d.is_empty()),
        QuestionType::Output => false,
        QuestionType::Choice | QuestionType::Confirm => q.recommended.is_some(),
    }
}

pub fn recommended_answer(q: &AskQuestion) -> Option<Answer> {
    if !has_recommendation(q) {
        return None;
    }
    Some(match q.kind {
        QuestionType::Multi => Answer::picks(q.recommended_set.clone()),
        QuestionType::Text => Answer::text(q.prefill.clone().unwrap_or_default()),
        QuestionType::Confirm => Answer::yes(q.recommended == Some(0)),
        QuestionType::Choice | QuestionType::Output => Answer::pick(q.recommended?),
    })
}

static EMAIL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").expect("email pattern"));
static URL: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(?i)^[a-z][a-z0-9+.-]*://\S+$").expect("url pattern"));
static DATE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}$").expect("date pattern"));

pub fn format_problem(format: TextFormat, value: &str) -> Option<&'static str> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    let bad = match format {
        TextFormat::Email => !EMAIL.is_match(v),
        TextFormat::Url => !URL.is_match(v),
        TextFormat::Phone => {
            let shape = v.strip_prefix('+').unwrap_or(v);
            shape.is_empty()
                || !shape
                    .chars()
                    .all(|c| c.is_ascii_digit() || c.is_whitespace() || "().-".contains(c))
                || v.chars().filter(char::is_ascii_digit).count() < 6
        }
        TextFormat::Number => !v.parse::<f64>().is_ok_and(f64::is_finite),
        TextFormat::Date => !DATE.is_match(v),
        TextFormat::Plain | TextFormat::Long | TextFormat::Path => false,
    };
    bad.then_some(match format {
        TextFormat::Email => "Enter an email address, like name@example.com.",
        TextFormat::Url => "Enter a full URL, starting with https://.",
        TextFormat::Phone => "Enter a phone number: digits, spaces and + ( ) - only.",
        TextFormat::Number => "Enter a number, like 42 or 3.5.",
        _ => "Enter a full date.",
    })
}

fn pasted(text: &str) -> &str {
    let lead = text.len() - text.trim_start().len();
    let start = text[..lead].rfind('\n').map_or(0, |n| n + 1);
    text[start..].trim_end()
}

fn fenced(text: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let width = if longest >= 3 { longest + 1 } else { 3 };
    let bar = "`".repeat(width);
    format!("{bar}\n{text}\n{bar}")
}

enum Said {
    Line(String, bool),
    Block(String),
}

fn kind_word(kind: QuestionType) -> &'static str {
    match kind {
        QuestionType::Choice => "a choice: give index or text",
        QuestionType::Multi => "a multi pick: give indices and/or text",
        QuestionType::Confirm => "a confirm: give yes",
        QuestionType::Text => "a text answer: give text",
        QuestionType::Output => "an output: give text",
    }
}

fn said(i: usize, q: &AskQuestion, a: &Answer) -> Result<Said, Problem> {
    let wrong = || problem(Some(i), format!("it is {} (or skipped)", kind_word(q.kind)));
    let fields = (
        a.index.is_some(),
        a.indices.is_some(),
        a.yes.is_some(),
        a.text.is_some(),
    );
    if a.skipped {
        return if fields == (false, false, false, false) {
            Ok(Said::Line(SKIPPED.to_owned(), false))
        } else {
            Err(problem(Some(i), "skipped takes no other field"))
        };
    }
    let own = a.text.as_deref().map(str::trim).filter(|t| !t.is_empty());
    match q.kind {
        QuestionType::Choice => {
            if a.indices.is_some() || a.yes.is_some() {
                return Err(wrong());
            }
            match (a.index, own) {
                (Some(_), Some(_)) => Err(problem(Some(i), "give index or text, not both")),
                (Some(j), None) => {
                    let option = q.options.get(j).ok_or_else(|| {
                        problem(
                            Some(i),
                            format!("no option {} (it has {})", j + 1, q.options.len()),
                        )
                    })?;
                    Ok(Said::Line(option.label.clone(), q.recommended == Some(j)))
                }
                (None, Some(text)) => Ok(Said::Line(text.to_owned(), false)),
                (None, None) => Err(problem(Some(i), ANSWER_OR_SKIP)),
            }
        }
        QuestionType::Multi => {
            if a.index.is_some() || a.yes.is_some() {
                return Err(wrong());
            }
            if a.indices.is_none() && a.text.is_none() {
                return Err(problem(Some(i), ANSWER_OR_SKIP));
            }
            let mut picked = a.indices.clone().unwrap_or_default();
            picked.sort_unstable();
            picked.dedup();
            if let Some(j) = picked.iter().find(|j| **j >= q.options.len()) {
                return Err(problem(
                    Some(i),
                    format!("no option {} (it has {})", j + 1, q.options.len()),
                ));
            }
            let mut labels: Vec<String> =
                picked.iter().map(|j| q.options[*j].label.clone()).collect();
            if let Some(text) = own {
                labels.push(text.to_owned());
            }
            let mut wanted = q.recommended_set.clone();
            wanted.sort_unstable();
            let rec = !q.recommended_set.is_empty() && own.is_none() && picked == wanted;
            if labels.is_empty() {
                Ok(Said::Line("none".to_owned(), rec))
            } else {
                Ok(Said::Line(labels.join(", "), rec))
            }
        }
        QuestionType::Confirm => {
            if a.index.is_some() || a.indices.is_some() || a.text.is_some() {
                return Err(wrong());
            }
            let yes = a.yes.ok_or_else(|| problem(Some(i), ANSWER_OR_SKIP))?;
            let word = if yes { "Yes" } else { "No" };
            let pick = usize::from(!yes);
            Ok(Said::Line(word.to_owned(), q.recommended == Some(pick)))
        }
        QuestionType::Text => {
            if a.index.is_some() || a.indices.is_some() || a.yes.is_some() {
                return Err(wrong());
            }
            let text = own.ok_or_else(|| problem(Some(i), ANSWER_OR_SKIP))?;
            if let Some(bad) = format_problem(q.format.unwrap_or_default(), text) {
                return Err(problem(Some(i), bad));
            }
            let default = q.prefill.as_deref().unwrap_or("").trim();
            Ok(Said::Line(text.to_owned(), text == default))
        }
        QuestionType::Output => {
            if a.index.is_some() || a.indices.is_some() || a.yes.is_some() {
                return Err(wrong());
            }
            if own.is_none() {
                return Err(problem(Some(i), ANSWER_OR_SKIP));
            }
            Ok(Said::Block(
                pasted(a.text.as_deref().unwrap_or("")).to_owned(),
            ))
        }
    }
}

pub fn reply(questions: &[AskQuestion], request: &AskAnswer) -> Result<String, Problem> {
    if questions.is_empty() {
        if !request.answers.is_empty() {
            return Err(problem(
                None,
                "this ask has no questions: give text, not answers",
            ));
        }
        let text = pasted(request.text.as_deref().unwrap_or(""));
        if text.is_empty() {
            return Err(problem(None, "give the reply text"));
        }
        return Ok(text.to_owned());
    }
    if request.text.is_some() {
        return Err(problem(
            None,
            "this ask has typed questions: give answers (and an optional note), not text",
        ));
    }
    if request.answers.len() != questions.len() {
        return Err(problem(
            None,
            format!(
                "{} answers for {} questions: give one per question (skipped to pass)",
                request.answers.len(),
                questions.len()
            ),
        ));
    }
    let mut lines = Vec::with_capacity(questions.len() + 1);
    for (i, (q, a)) in questions.iter().zip(&request.answers).enumerate() {
        let label = format!("{}. {}:", i + 1, label_of(q));
        lines.push(match said(i, q, a)? {
            Said::Block(text) => format!("{label}\n{}", fenced(&text)),
            Said::Line(text, _) if text.contains('\n') => format!("{label}\n{text}"),
            Said::Line(text, rec) => {
                format!("{label} {text}{}", if rec { RECOMMENDED } else { "" })
            }
        });
    }
    let note = request.note.as_deref().unwrap_or("").trim();
    if !note.is_empty() {
        lines.push(format!("Note: {note}"));
    }
    Ok(pasted(&lines.join("\n")).to_owned())
}

pub fn takes_note(questions: &[AskQuestion]) -> bool {
    match questions {
        [] => false,
        [only] => !matches!(only.kind, QuestionType::Text | QuestionType::Output),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::event::AskChoice;

    fn options(labels: &[&str]) -> Vec<AskChoice> {
        labels
            .iter()
            .map(|l| AskChoice {
                label: (*l).to_owned(),
                detail: None,
            })
            .collect()
    }

    fn contract() -> Vec<AskQuestion> {
        vec![
            AskQuestion {
                theme: "Shell".into(),
                text: "Which shell?".into(),
                options: options(&["bash", "fish", "zsh"]),
                recommended: Some(0),
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: "Editor".into(),
                text: "Which editor?".into(),
                options: options(&["Vim", "Neovim"]),
                recommended: Some(1),
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: "Targets".into(),
                text: "Which targets?".into(),
                kind: QuestionType::Multi,
                options: options(&["linux musl", "macOS aarch64", "windows"]),
                recommended_set: vec![0],
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: "Author email".into(),
                text: "Which email?".into(),
                kind: QuestionType::Text,
                format: Some(TextFormat::Email),
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: String::new(),
                text: "sw_vers output:".into(),
                kind: QuestionType::Output,
                command: Some("sw_vers".into()),
                ..AskQuestion::default()
            },
        ]
    }

    fn answered(answers: Vec<Answer>, note: Option<&str>) -> AskAnswer {
        AskAnswer {
            answers,
            note: note.map(str::to_owned),
            ..AskAnswer::default()
        }
    }

    #[test]
    fn the_contract_example_renders_byte_for_byte() {
        let request = answered(
            vec![
                Answer::pick(1),
                Answer::pick(1),
                Answer::picks(vec![1, 0]),
                Answer::text(" jordan@example.com "),
                Answer::text("\n\n  \nProductName: macOS\nProductVersion: 15.1\n\n"),
            ],
            Some("  thanks  "),
        );
        assert_eq!(
            reply(&contract(), &request).unwrap(),
            "1. Shell: fish\n2. Editor: Neovim (recommended)\n3. Targets: linux musl, macOS aarch64\n\
             4. Author email: jordan@example.com\n5. sw_vers output:\n```\nProductName: macOS\n\
             ProductVersion: 15.1\n```\nNote: thanks"
        );
    }

    #[test]
    fn every_recommendation_marks_its_line() {
        let questions = vec![
            contract().remove(0),
            contract().remove(2),
            AskQuestion {
                theme: "Ship".into(),
                text: "Ship now?".into(),
                kind: QuestionType::Confirm,
                recommended: Some(1),
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: "Name".into(),
                text: "Which name?".into(),
                kind: QuestionType::Text,
                prefill: Some("Jordan Lee".into()),
                ..AskQuestion::default()
            },
        ];
        let all: Vec<Answer> = questions
            .iter()
            .map(|q| recommended_answer(q).unwrap())
            .collect();
        assert_eq!(
            reply(&questions, &answered(all, None)).unwrap(),
            "1. Shell: bash (recommended)\n2. Targets: linux musl (recommended)\n\
             3. Ship: No (recommended)\n4. Name: Jordan Lee (recommended)"
        );
        let other = vec![
            Answer::pick(2),
            Answer::picks(vec![0, 2]),
            Answer::yes(true),
            Answer::text("Sam"),
        ];
        assert_eq!(
            reply(&questions, &answered(other, None)).unwrap(),
            "1. Shell: zsh\n2. Targets: linux musl, windows\n3. Ship: Yes\n4. Name: Sam"
        );
    }

    #[test]
    fn own_text_skips_and_none_read_as_the_web_sends_them() {
        let questions = vec![contract().remove(0), contract().remove(2), {
            let mut q = contract().remove(2);
            q.recommended_set.clear();
            q
        }];
        let request = answered(
            vec![
                Answer::text("  nushell "),
                Answer {
                    indices: Some(vec![0]),
                    text: Some("freebsd".into()),
                    ..Answer::default()
                },
                Answer::picks(vec![]),
            ],
            Some("   "),
        );
        assert_eq!(
            reply(&questions, &request).unwrap(),
            "1. Shell: nushell\n2. Targets: linux musl, freebsd\n3. Targets: none"
        );
        let skipped = answered(vec![Answer::skip(), Answer::skip(), Answer::skip()], None);
        assert_eq!(
            reply(&questions, &skipped).unwrap(),
            "1. Shell: (skipped)\n2. Targets: (skipped)\n3. Targets: (skipped)"
        );
    }

    #[test]
    fn output_fences_outrun_backticks_inside_and_long_text_breaks_the_line() {
        let questions = vec![
            AskQuestion {
                theme: "Log".into(),
                text: "Paste it".into(),
                kind: QuestionType::Output,
                ..AskQuestion::default()
            },
            AskQuestion {
                theme: "Why".into(),
                text: "Why?".into(),
                kind: QuestionType::Text,
                format: Some(TextFormat::Long),
                prefill: Some("a\nb".into()),
                ..AskQuestion::default()
            },
        ];
        let request = answered(
            vec![Answer::text("x\n````\ny ```"), Answer::text("a\nb")],
            None,
        );
        assert_eq!(
            reply(&questions, &request).unwrap(),
            "1. Log:\n`````\nx\n````\ny ```\n`````\n2. Why:\na\nb"
        );
    }

    #[test]
    fn labels_drop_trailing_marks_and_fall_back_to_the_question() {
        let q = |theme: &str, text: &str| AskQuestion {
            theme: theme.into(),
            text: text.into(),
            ..AskQuestion::default()
        };
        assert_eq!(label_of(&q("", "Which shell? ")), "Which shell");
        assert_eq!(label_of(&q("Shell ", "x")), "Shell ");
        assert_eq!(label_of(&q("a ? ?", "x")), "a ?");
        assert_eq!(label_of(&q("Port ?: ", "x")), "Port");
    }

    #[test]
    fn formats_follow_the_web_rules() {
        let bad = |f, v| format_problem(f, v).is_some();
        assert!(!bad(TextFormat::Email, "a@b.co"));
        assert!(bad(TextFormat::Email, "a@b"));
        assert!(!bad(TextFormat::Url, "HTTPS://x.dev/a"));
        assert!(bad(TextFormat::Url, "x.dev"));
        assert!(!bad(TextFormat::Phone, "+1 (555) 010-2030"));
        assert!(bad(TextFormat::Phone, "12345"));
        assert!(bad(TextFormat::Phone, "555-CALL-NOW"));
        assert!(!bad(TextFormat::Number, "3.5"));
        assert!(bad(TextFormat::Number, "inf"));
        assert!(bad(TextFormat::Number, "four"));
        assert!(!bad(TextFormat::Date, "2026-12-15"));
        assert!(bad(TextFormat::Date, "12/15/2026"));
        assert!(!bad(TextFormat::Path, "~/x y"));
        assert!(!bad(TextFormat::Email, "  "));
        let questions = vec![contract().remove(3)];
        let wrong = reply(&questions, &answered(vec![Answer::text("nope")], None)).unwrap_err();
        assert_eq!(
            wrong.to_string(),
            "question 1: Enter an email address, like name@example.com."
        );
    }

    #[test]
    fn empty_wrong_and_missing_answers_are_refused() {
        let questions = contract();
        let refused =
            |answers: Vec<Answer>| reply(&questions, &answered(answers, None)).unwrap_err();
        assert!(
            refused(vec![Answer::pick(0)])
                .message
                .contains("1 answers for 5")
        );
        let mut answers = vec![
            Answer::text("  "),
            Answer::pick(0),
            Answer::picks(vec![]),
            Answer::skip(),
            Answer::skip(),
        ];
        assert_eq!(refused(answers.clone()).message, ANSWER_OR_SKIP);
        answers[0] = Answer::pick(3);
        assert_eq!(
            refused(answers.clone()).to_string(),
            "question 1: no option 4 (it has 3)"
        );
        answers[0] = Answer::yes(true);
        assert!(refused(answers.clone()).message.contains("a choice"));
        answers[0] = Answer {
            skipped: true,
            index: Some(0),
            ..Answer::default()
        };
        assert!(refused(answers.clone()).message.contains("skipped takes"));
        answers[0] = Answer::pick(0);
        answers[4] = Answer::text("\n \n");
        assert_eq!(refused(answers).question, Some(4));
    }

    #[test]
    fn a_plain_ask_sends_its_text_and_typed_asks_refuse_text() {
        let plain = AskAnswer {
            text: Some("\n  \n  eu-west, it is closer\n\n".into()),
            ..AskAnswer::default()
        };
        assert_eq!(reply(&[], &plain).unwrap(), "  eu-west, it is closer");
        assert!(reply(&[], &AskAnswer::default()).is_err());
        assert!(reply(&contract(), &plain).is_err());
        assert!(takes_note(&contract()));
        assert!(!takes_note(&[contract().remove(3)]));
        assert!(takes_note(&[contract().remove(0)]));
    }

    #[test]
    fn the_request_reads_the_wire_shape() {
        let request: AskAnswer = serde_json::from_value(serde_json::json!({
            "since": 7,
            "answers": [{"index": 1}, {"indices": [0, 1]}, {"yes": false}, {"text": "x"}, {"skipped": true}],
            "note": "n"
        }))
        .unwrap();
        assert_eq!(request.answers[3], Answer::text("x"));
        assert_eq!(request.answers[4], Answer::skip());
        assert!(serde_json::from_value::<Answer>(serde_json::json!({"pick": 1})).is_err());
    }
}
