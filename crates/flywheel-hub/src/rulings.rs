use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const MAX_RULINGS: usize = 40;
pub const MAX_TEXT_CHARS: usize = 1000;
pub const MAX_NOTE_CHARS: usize = 200;
pub const MAX_TOPIC_CHARS: usize = 64;
pub const BRIEF_MAX_CHARS: usize = 6000;
pub const SHORT_CHARS: usize = 100;
const COMPACT_CHARS: usize = 500;
const COMPACT_NOTED_CHARS: usize = 200;
const LEFT_OUT_ROOM: usize = 100;
pub const MAX_POINTER_CHARS: usize = 200;
pub const RECORDED_EVENT: &str = "ruling.recorded";
pub const LINKED_EVENT: &str = "ruling.linked";
pub const RETIRED_EVENT: &str = "ruling.retired";
pub const INHERITED_EVENT: &str = "ruling.inherited";
pub const EVENT_KINDS: [&str; 4] = [RECORDED_EVENT, LINKED_EVENT, RETIRED_EVENT, INHERITED_EVENT];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnforcementKind {
    Hook,
    Lint,
    Test,
    Structure,
    Judgment,
}

impl EnforcementKind {
    pub const NAMES: [&'static str; 5] = ["hook", "lint", "test", "structure", "judgment"];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::Lint => "lint",
            Self::Test => "test",
            Self::Structure => "structure",
            Self::Judgment => "judgment",
        }
    }

    pub fn parse(value: &str) -> Result<Self, RulingError> {
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "hook" => Self::Hook,
            "lint" => Self::Lint,
            "test" => Self::Test,
            "structure" => Self::Structure,
            "judgment" => Self::Judgment,
            _ => {
                return Err(RulingError(format!(
                    "enforced_by {value:?}: one of {}",
                    Self::NAMES.join(", ")
                )));
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enforcement {
    pub kind: EnforcementKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pointer: Option<String>,
}

impl Enforcement {
    pub fn tag(&self) -> String {
        match &self.pointer {
            Some(pointer) => format!("[{}: {pointer}]", self.kind.as_str()),
            None => format!("[{}]", self.kind.as_str()),
        }
    }
}

pub fn pointer_path(pointer: &str) -> &str {
    let end = pointer
        .find(|c: char| c == ':' || c == '#' || c.is_whitespace())
        .unwrap_or(pointer.len());
    &pointer[..end]
}

pub fn check_enforcement(given: &Enforcement, folder: &Path) -> Result<Enforcement, RulingError> {
    let pointer = trimmed(given.pointer.as_deref());
    if let Some(p) = &pointer
        && p.chars().count() > MAX_POINTER_CHARS
    {
        return Err(RulingError(format!(
            "a pointer is at most {MAX_POINTER_CHARS} characters: a path, optionally :line or \
             ::test_name"
        )));
    }
    let kind = given.kind;
    if kind == EnforcementKind::Judgment {
        return Ok(Enforcement { kind, pointer });
    }
    let Some(p) = pointer else {
        return Err(RulingError(format!(
            "enforced_by {}: give pointer, the path of the check under your folder {} (e.g. \
             scripts/guard.sh); a ruling left to judgment is enforced_by judgment",
            kind.as_str(),
            folder.display()
        )));
    };
    let path = pointer_path(&p);
    let missing = || {
        RulingError(format!(
            "pointer {p:?}: {path:?} does not exist under your folder {}; land the check first, \
             then link it",
            folder.display()
        ))
    };
    if path.is_empty() {
        return Err(missing());
    }
    let root = folder.canonicalize().map_err(|_| missing())?;
    let target = root.join(path).canonicalize().map_err(|_| missing())?;
    if !target.starts_with(&root) {
        return Err(missing());
    }
    Ok(Enforcement {
        kind,
        pointer: Some(p),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ruling {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub by: String,
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforced_by: Option<Enforcement>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub once: bool,
}

impl Ruling {
    pub fn mechanical(&self) -> bool {
        self.enforced_by
            .as_ref()
            .is_some_and(|e| e.kind != EnforcementKind::Judgment)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct RulingError(pub String);

#[derive(Debug, Clone, PartialEq)]
pub struct RulingEvent {
    pub kind: String,
    pub session: String,
    pub ts: i64,
    pub body: serde_json::Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewRuling {
    pub text: String,
    pub topic: Option<String>,
    pub note: Option<String>,
    pub enforced_by: Option<Enforcement>,
    pub once: bool,
}

pub const SCOPES: [&str; 2] = ["once", "passes_on"];

pub fn parse_scope(value: &str) -> Result<bool, RulingError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "once" => Ok(true),
        "passes_on" => Ok(false),
        _ => Err(RulingError(format!(
            "scope {value:?}: one of {}",
            SCOPES.join(", ")
        ))),
    }
}

fn trimmed(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn one_line_note(value: Option<&str>) -> Option<String> {
    let line = value?.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= MAX_NOTE_CHARS {
        return Some(line);
    }
    let mut clipped: String = line.chars().take(MAX_NOTE_CHARS - 3).collect();
    if let Some(space) = clipped.rfind(' ').filter(|at| *at >= clipped.len() / 2) {
        clipped.truncate(space);
    }
    clipped.push_str("...");
    Some(clipped)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RulingAction {
    Record(NewRuling),
    Retire(String),
    Link(String, Enforcement),
    List,
}

pub fn validate_topic(topic: &str) -> Result<(), RulingError> {
    let ok = !topic.is_empty()
        && topic.chars().count() <= MAX_TOPIC_CHARS
        && topic
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && topic.chars().all(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | ':' | '/' | '-')
        });
    if ok {
        Ok(())
    } else {
        Err(RulingError(format!(
            "topic {topic:?}: 1-{MAX_TOPIC_CHARS} lowercase letters, digits, '.', '_', ':', '/', \
             '-', starting with a letter or digit"
        )))
    }
}

fn next_id<'a>(rulings: impl IntoIterator<Item = &'a Ruling>) -> String {
    let top = rulings
        .into_iter()
        .filter_map(|r| r.id.strip_prefix('r')?.parse::<u32>().ok())
        .max()
        .unwrap_or(0);
    format!("r{}", top + 1)
}

pub fn record(
    rulings: &mut Vec<Ruling>,
    new: &NewRuling,
    by: &str,
    at: DateTime<Utc>,
) -> Result<(Ruling, Option<Ruling>), RulingError> {
    let text = new.text.trim();
    if text.is_empty() {
        return Err(RulingError(
            "give text: the operator's ruling, in their words".into(),
        ));
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(RulingError(format!(
            "a ruling is at most {MAX_TEXT_CHARS} characters: record each decision on its own"
        )));
    }
    let topic = trimmed(new.topic.as_deref()).map(|t| t.to_ascii_lowercase());
    if let Some(topic) = &topic {
        validate_topic(topic)?;
    }
    let note = one_line_note(new.note.as_deref());
    let replaced_at = topic
        .as_ref()
        .and_then(|t| rulings.iter().position(|r| r.topic.as_ref() == Some(t)));
    if replaced_at.is_none() && rulings.len() >= MAX_RULINGS {
        return Err(RulingError(format!(
            "a session keeps at most {MAX_RULINGS} rulings: retire ones that no longer hold, \
             or record this one on the topic of the one it replaces"
        )));
    }
    let ruling = Ruling {
        id: next_id(rulings.iter()),
        topic,
        text: text.to_owned(),
        note,
        by: by.to_owned(),
        at,
        enforced_by: new.enforced_by.clone(),
        once: new.once,
    };
    let replaced = replaced_at.map(|i| rulings.remove(i));
    rulings.push(ruling.clone());
    Ok((ruling, replaced))
}

fn position(rulings: &[Ruling], which: &str) -> Result<usize, RulingError> {
    let which = which.trim();
    rulings
        .iter()
        .position(|r| r.id == which)
        .or_else(|| {
            let topic = which.to_ascii_lowercase();
            rulings
                .iter()
                .position(|r| r.topic.as_deref() == Some(topic.as_str()))
        })
        .ok_or_else(|| {
            RulingError(format!(
                "no ruling has id or topic {which:?} (record_ruling with no arguments lists them)"
            ))
        })
}

pub fn retire(rulings: &mut Vec<Ruling>, which: &str) -> Result<Ruling, RulingError> {
    let at = position(rulings, which)?;
    Ok(rulings.remove(at))
}

pub fn link(
    rulings: &mut [Ruling],
    which: &str,
    enforcement: Enforcement,
) -> Result<(Ruling, Option<Enforcement>), RulingError> {
    let at = position(rulings, which)?;
    let previous = rulings[at].enforced_by.replace(enforcement);
    Ok((rulings[at].clone(), previous))
}

pub fn inherit(rulings: &mut Vec<Ruling>, inherited: &[Ruling]) -> usize {
    let mut added = 0;
    for ruling in inherited.iter().filter(|r| !r.once) {
        if rulings.len() >= MAX_RULINGS {
            break;
        }
        let held = rulings
            .iter()
            .any(|r| r.text == ruling.text || (ruling.topic.is_some() && r.topic == ruling.topic));
        if held {
            continue;
        }
        let mut copy = ruling.clone();
        if rulings.iter().any(|r| r.id == copy.id) {
            copy.id = next_id(rulings.iter().chain(inherited));
        }
        rulings.push(copy);
        added += 1;
    }
    added
}

fn words(ruling: &Ruling, chars: Option<usize>, noted: bool) -> String {
    let topic = ruling
        .topic
        .as_ref()
        .map(|t| format!(" [{t}]"))
        .unwrap_or_default();
    let once = if ruling.once { " (once)" } else { "" };
    let text = match chars {
        Some(n) if ruling.text.chars().count() > n => {
            let cut: String = ruling.text.chars().take(n).collect();
            format!("{cut}... (shortened)")
        }
        _ => ruling.text.clone(),
    };
    let note = ruling
        .note
        .as_ref()
        .filter(|_| noted)
        .map(|n| format!(" -- {n}"))
        .unwrap_or_default();
    format!("- {}{topic}{once} \"{text}\"{note}", ruling.id)
}

fn line(ruling: &Ruling, chars: Option<usize>) -> String {
    let enforced = ruling
        .enforced_by
        .as_ref()
        .map_or_else(|| "[unenforced]".to_owned(), Enforcement::tag);
    format!(
        "{} ({}, {}) {enforced}",
        words(ruling, chars, true),
        ruling.by,
        ruling.at.format("%Y-%m-%d %H:%M UTC")
    )
}

pub fn lines(rulings: &[Ruling]) -> Vec<String> {
    let mut out = Vec::with_capacity(rulings.len());
    let mut used = 0;
    let mut shortened = false;
    for ruling in rulings.iter().rev() {
        let full = line(ruling, None);
        let chosen = if used + full.len() <= BRIEF_MAX_CHARS {
            full
        } else {
            shortened = true;
            line(ruling, Some(SHORT_CHARS))
        };
        used += chosen.len() + 1;
        out.push(chosen);
    }
    out.reverse();
    if shortened {
        out.push(
            "(Some are shortened: record_ruling with no arguments lists them in full; retire \
             the ones that no longer hold.)"
                .to_owned(),
        );
    }
    out
}

fn chars(lines: &[String]) -> usize {
    lines.iter().map(|l| l.chars().count() + 1).sum()
}

pub fn compact_lines(rulings: &[Ruling], citing: &str, budget: usize) -> Vec<String> {
    let cited: std::collections::HashSet<&str> = citing
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .collect();
    let is_cited = |r: &Ruling| cited.contains(r.id.as_str());
    let held: Vec<&Ruling> = rulings
        .iter()
        .filter(|r| !r.mechanical() || is_cited(r))
        .collect();
    let whole: Vec<String> = held.iter().map(|r| words(r, None, true)).collect();
    if chars(&whole) <= budget {
        return whole;
    }
    let room = budget.saturating_sub(LEFT_OUT_ROOM);
    let least = |r: &Ruling| words(r, Some(SHORT_CHARS), !is_cited(r));
    let (first, rest): (Vec<usize>, Vec<usize>) =
        (0..held.len()).rev().partition(|&at| is_cited(held[at]));
    let mut reserved: usize = first
        .iter()
        .map(|&at| least(held[at]).chars().count() + 1)
        .sum();
    let mut out: Vec<(usize, String)> = Vec::new();
    let mut used = 0;
    let mut shortened = 0;
    for at in first.into_iter().chain(rest) {
        let ruling = held[at];
        let short = least(ruling);
        if is_cited(ruling) {
            reserved -= short.chars().count() + 1;
        }
        let most = if ruling.note.is_some() {
            COMPACT_NOTED_CHARS
        } else {
            COMPACT_CHARS
        };
        let fits = |line: &String, kept: usize| used + kept + line.chars().count() < room;
        let line = [most, SHORT_CHARS]
            .into_iter()
            .map(|n| words(ruling, Some(n), true))
            .find(|line| fits(line, reserved))
            .or_else(|| Some(short).filter(|line| fits(line, 0)));
        let Some(line) = line else {
            continue;
        };
        used += line.chars().count() + 1;
        shortened += usize::from(line != whole[at]);
        out.push((at, line));
    }
    out.sort_by_key(|(at, _)| *at);
    let left_out = held.len() - out.len();
    let mut out: Vec<String> = out.into_iter().map(|(_, line)| line).collect();
    let tail = format!(
        "({left_out} left out, {shortened} shortened: record_ruling with no arguments lists them.)"
    );
    if used + tail.chars().count() < budget {
        out.push(tail);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: u32) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(&format!("2026-11-23T10:{minute:02}:00Z"))
            .unwrap()
            .with_timezone(&Utc)
    }

    fn new(text: &str, topic: Option<&str>) -> NewRuling {
        NewRuling {
            text: text.to_owned(),
            topic: topic.map(str::to_owned),
            note: None,
            enforced_by: None,
            once: false,
        }
    }

    #[test]
    fn a_ruling_on_a_topic_replaces_the_older_one() {
        let mut rulings = Vec::new();
        record(
            &mut rulings,
            &new("keep the old schema", Some("schema")),
            "lead",
            at(1),
        )
        .unwrap();
        record(
            &mut rulings,
            &new("no merges on friday", None),
            "lead",
            at(2),
        )
        .unwrap();
        let (ruling, replaced) = record(
            &mut rulings,
            &new("move to schema v2", Some("Schema")),
            "lead",
            at(3),
        )
        .unwrap();
        assert_eq!(ruling.id, "r3");
        assert_eq!(replaced.unwrap().text, "keep the old schema");
        let texts: Vec<&str> = rulings.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["no merges on friday", "move to schema v2"]);
    }

    #[test]
    fn retire_by_id_or_topic_and_refuse_what_is_not_there() {
        let mut rulings = Vec::new();
        record(&mut rulings, &new("a", Some("one")), "lead", at(1)).unwrap();
        record(&mut rulings, &new("b", None), "lead", at(2)).unwrap();
        assert_eq!(retire(&mut rulings, "r2").unwrap().text, "b");
        assert_eq!(retire(&mut rulings, "one").unwrap().text, "a");
        assert!(retire(&mut rulings, "r1").is_err());
        assert!(rulings.is_empty());
    }

    #[test]
    fn a_long_or_multi_line_note_is_kept_as_one_clipped_line() {
        let mut rulings = Vec::new();
        let noted = NewRuling {
            note: Some("  two\nlines\t here ".into()),
            ..new("x", None)
        };
        let (kept, _) = record(&mut rulings, &noted, "lead", at(1)).unwrap();
        assert_eq!(kept.note.as_deref(), Some("two lines here"));
        let long = NewRuling {
            note: Some("word ".repeat(100)),
            ..new("y", None)
        };
        let (kept, _) = record(&mut rulings, &long, "lead", at(2)).unwrap();
        let note = kept.note.unwrap();
        assert!(note.chars().count() <= MAX_NOTE_CHARS, "{note}");
        assert!(note.ends_with("word..."), "{note}");
        let blank = NewRuling {
            note: Some(" \n ".into()),
            ..new("z", None)
        };
        assert_eq!(
            record(&mut rulings, &blank, "lead", at(3)).unwrap().0.note,
            None
        );
    }

    #[test]
    fn bad_rulings_are_refused_whole() {
        let mut rulings = Vec::new();
        assert!(record(&mut rulings, &new("  ", None), "lead", at(1)).is_err());
        assert!(record(&mut rulings, &new("x", Some("Bad Topic")), "lead", at(1)).is_err());
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        assert!(record(&mut rulings, &new(&long, None), "lead", at(1)).is_err());
        assert!(rulings.is_empty());
        for n in 0..MAX_RULINGS {
            record(
                &mut rulings,
                &new(&format!("rule {n}"), None),
                "lead",
                at(1),
            )
            .unwrap();
        }
        assert!(record(&mut rulings, &new("one more", None), "lead", at(2)).is_err());
    }

    #[test]
    fn a_successor_inherits_what_it_does_not_hold() {
        let mut old = Vec::new();
        record(
            &mut old,
            &new("keep the old schema", Some("schema")),
            "lead",
            at(1),
        )
        .unwrap();
        record(&mut old, &new("no merges on friday", None), "lead", at(2)).unwrap();
        record(
            &mut old,
            &new("review every milestone", None),
            "lead",
            at(3),
        )
        .unwrap();
        let mut mine = Vec::new();
        record(
            &mut mine,
            &new("schema v2 now", Some("schema")),
            "lead-2",
            at(4),
        )
        .unwrap();
        record(
            &mut mine,
            &new("no merges on friday", None),
            "lead-2",
            at(5),
        )
        .unwrap();
        assert_eq!(inherit(&mut mine, &old), 1);
        let last = mine.last().unwrap();
        assert_eq!(
            (last.id.as_str(), last.text.as_str()),
            ("r3", "review every milestone")
        );
        assert_eq!(last.by, "lead");
    }

    #[test]
    fn an_inherited_ruling_keeps_its_id_unless_the_receiver_holds_it() {
        let mut old = Vec::new();
        for n in 1..=5 {
            let ruling = NewRuling {
                once: n == 4,
                ..new(&format!("rule {n}"), None)
            };
            record(&mut old, &ruling, "lead", at(n)).unwrap();
        }
        retire(&mut old, "r2").unwrap();
        let ids = |rulings: &[Ruling]| -> Vec<(String, String)> {
            rulings
                .iter()
                .map(|r| (r.id.clone(), r.text.clone()))
                .collect()
        };
        let pair = |id: &str, text: &str| (id.to_owned(), text.to_owned());
        let mut fresh = Vec::new();
        assert_eq!(inherit(&mut fresh, &old), 3);
        assert_eq!(
            ids(&fresh),
            [
                pair("r1", "rule 1"),
                pair("r3", "rule 3"),
                pair("r5", "rule 5")
            ]
        );
        let (next, _) = record(&mut fresh, &new("later", None), "lead-2", at(6)).unwrap();
        assert_eq!(next.id, "r6");

        let mut holding = Vec::new();
        record(&mut holding, &new("mine", None), "lead-2", at(6)).unwrap();
        assert_eq!(inherit(&mut holding, &old), 3);
        assert_eq!(
            ids(&holding),
            [
                pair("r1", "mine"),
                pair("r6", "rule 1"),
                pair("r3", "rule 3"),
                pair("r5", "rule 5")
            ]
        );
        let (next, _) = record(&mut holding, &new("later", None), "lead-2", at(7)).unwrap();
        assert_eq!(next.id, "r7");
    }

    #[test]
    fn a_cited_ruling_with_a_long_note_and_topic_still_shows_in_the_least_room() {
        let mut rulings = Vec::new();
        let topic = "t".repeat(MAX_TOPIC_CHARS);
        for n in 1..=3 {
            let noted = NewRuling {
                note: Some("n".repeat(MAX_NOTE_CHARS)),
                ..new(
                    &format!("{n} {}", "y".repeat(300)),
                    (n == 1).then_some(&topic),
                )
            };
            record(&mut rulings, &noted, "lead", at(n)).unwrap();
        }
        let budget = 260 + LEFT_OUT_ROOM;
        let shown = compact_lines(&rulings, "STOPPED by r1.", budget);
        assert_eq!(
            shown,
            [
                format!("- r1 [{topic}] \"1 {}... (shortened)\"", "y".repeat(98)),
                "(2 left out, 1 shortened: record_ruling with no arguments lists them.)".to_owned()
            ]
        );
        assert!(chars(&shown) <= budget, "{}", chars(&shown));
        assert_eq!(
            compact_lines(&rulings, "", budget),
            ["(3 left out, 0 shortened: record_ruling with no arguments lists them.)"]
        );
    }

    #[test]
    fn the_brief_keeps_the_newest_in_full() {
        let mut rulings = Vec::new();
        for n in 0..12 {
            let text = format!("{n} {}", "y".repeat(800));
            record(&mut rulings, &new(&text, None), "lead", at(n)).unwrap();
        }
        let lines = lines(&rulings);
        assert_eq!(lines.len(), 13);
        assert!(lines[0].contains("(shortened)"), "{}", lines[0]);
        assert!(!lines[11].contains("(shortened)"));
        assert!(lines[12].contains("shortened"));
        let total: usize = lines.iter().map(|l| l.len() + 1).sum();
        assert!(total < BRIEF_MAX_CHARS + 2000, "{total}");
    }

    #[test]
    fn a_once_ruling_is_not_inherited_and_loads_absent_as_passing_on() {
        let mut old = Vec::new();
        let once = NewRuling {
            once: true,
            ..new("skip the flaky test today", None)
        };
        record(&mut old, &once, "lead", at(1)).unwrap();
        record(&mut old, &new("no merges on friday", None), "lead", at(2)).unwrap();
        assert!(
            lines(&old)[0].starts_with("- r1 (once) \"skip"),
            "{:?}",
            lines(&old)
        );
        let mut mine = Vec::new();
        assert_eq!(inherit(&mut mine, &old), 1);
        assert_eq!(mine[0].text, "no merges on friday");
        let stored = r#"{"id":"r1","text":"x","by":"lead","at":"2026-11-23T10:01:00Z"}"#;
        assert!(!serde_json::from_str::<Ruling>(stored).unwrap().once);
        let json = serde_json::to_value(&old[0]).unwrap();
        assert_eq!(json["once"], true);
    }

    #[test]
    fn compact_lines_never_pass_the_budget_and_say_what_is_left_out() {
        let mut rulings = Vec::new();
        for n in 0..MAX_RULINGS as u32 {
            let text = format!("{n} {}", "y".repeat(900));
            record(&mut rulings, &new(&text, None), "lead", at(n % 60)).unwrap();
        }
        for budget in [0, 50, 200, 800, 2500] {
            let shown = compact_lines(&rulings, "", budget);
            assert!(chars(&shown) <= budget, "{budget}: {}", chars(&shown));
        }
        let shown = compact_lines(&rulings, "", 800);
        let newest = &shown[shown.len() - 2];
        assert_eq!(
            *newest,
            format!("- r40 \"39 {}... (shortened)\"", "y".repeat(497))
        );
        assert!(shown[0].starts_with("- r39 \"38 yyy"), "{}", shown[0]);
        assert_eq!(
            shown.last().unwrap(),
            "(38 left out, 2 shortened: record_ruling with no arguments lists them.)"
        );
        let cited = compact_lines(&rulings, "STOPPED by r3, not xr5 or r6_b or r404.", 800);
        assert!(cited[0].starts_with("- r3 \"2 yyy"), "{}", cited[0]);
        assert!(cited[1].starts_with("- r40 "), "{}", cited[1]);
        assert_eq!(cited.len(), 3, "{cited:?}");
        let several = compact_lines(&rulings, "r1 r2 r3 r4", 800);
        for (line, id) in several.iter().zip(["r1", "r2", "r3", "r4"]) {
            assert!(line.starts_with(&format!("- {id} ")), "{several:?}");
        }
        assert!(chars(&several) <= 800, "{several:?}");
    }

    #[test]
    fn a_compact_line_has_no_author_and_mechanical_rulings_are_neither_shown_nor_counted() {
        let mut rulings = Vec::new();
        let noted = NewRuling {
            note: Some("why".into()),
            ..new(&"n".repeat(400), Some("style"))
        };
        record(&mut rulings, &new("plain", None), "lead", at(1)).unwrap();
        for kind in [
            EnforcementKind::Hook,
            EnforcementKind::Lint,
            EnforcementKind::Test,
            EnforcementKind::Structure,
            EnforcementKind::Judgment,
        ] {
            let linked = NewRuling {
                enforced_by: Some(enforced(kind, Some("scripts/guard.sh"))),
                ..new(kind.as_str(), None)
            };
            record(&mut rulings, &linked, "lead", at(2)).unwrap();
        }
        assert_eq!(
            compact_lines(&rulings, "", usize::MAX),
            ["- r1 \"plain\"", "- r6 \"judgment\""]
        );
        assert_eq!(
            compact_lines(&rulings, "STOPPED by r2", usize::MAX),
            ["- r1 \"plain\"", "- r2 \"hook\"", "- r6 \"judgment\""]
        );
        record(&mut rulings, &noted, "lead", at(3)).unwrap();
        let whole = compact_lines(&rulings, "", 800);
        assert_eq!(
            whole[2..],
            [format!("- r7 [style] \"{}\" -- why", "n".repeat(400))]
        );
        let shown = compact_lines(&rulings, "", 400);
        assert_eq!(
            shown[2..],
            [
                format!("- r7 [style] \"{}... (shortened)\" -- why", "n".repeat(200)),
                "(0 left out, 1 shortened: record_ruling with no arguments lists them.)".to_owned()
            ]
        );
    }

    fn enforced(kind: EnforcementKind, pointer: Option<&str>) -> Enforcement {
        Enforcement {
            kind,
            pointer: pointer.map(str::to_owned),
        }
    }

    #[test]
    fn a_link_must_point_at_a_check_that_exists_under_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("repo");
        std::fs::create_dir_all(folder.join("scripts")).unwrap();
        std::fs::write(folder.join("scripts/guard.sh"), "").unwrap();
        std::fs::write(dir.path().join("outside.sh"), "").unwrap();
        let hook = |p: &str| enforced(EnforcementKind::Hook, Some(p));
        assert_eq!(
            check_enforcement(&hook(" scripts/guard.sh:12 "), &folder).unwrap(),
            hook("scripts/guard.sh:12")
        );
        assert!(check_enforcement(&hook("tests/it/x.rs::name"), &folder).is_err());
        let why = check_enforcement(&hook("scripts/nope.sh"), &folder).unwrap_err();
        assert!(why.0.contains("does not exist under your folder"), "{why}");
        assert!(check_enforcement(&hook("../outside.sh"), &folder).is_err());
        let outside = dir.path().join("outside.sh");
        assert!(check_enforcement(&hook(outside.to_str().unwrap()), &folder).is_err());
        let why = check_enforcement(&enforced(EnforcementKind::Test, None), &folder).unwrap_err();
        assert!(why.0.contains("give pointer"), "{why}");
        assert_eq!(
            check_enforcement(&enforced(EnforcementKind::Judgment, Some("  ")), &folder).unwrap(),
            enforced(EnforcementKind::Judgment, None)
        );
        assert!(EnforcementKind::parse("Lint").is_ok());
        assert!(EnforcementKind::parse("prose").is_err());
    }

    #[test]
    fn a_link_shows_in_the_lines_and_passes_to_a_successor() {
        let mut rulings = Vec::new();
        record(
            &mut rulings,
            &new("no target dir", Some("build")),
            "lead",
            at(1),
        )
        .unwrap();
        record(
            &mut rulings,
            &new("recommend and proceed", None),
            "lead",
            at(2),
        )
        .unwrap();
        let checked = NewRuling {
            enforced_by: Some(enforced(EnforcementKind::Lint, Some("scripts/comments.sh"))),
            ..new("no comments", None)
        };
        record(&mut rulings, &checked, "lead", at(3)).unwrap();
        let (linked, previous) = link(
            &mut rulings,
            "BUILD",
            enforced(EnforcementKind::Hook, Some("scripts/guard.sh")),
        )
        .unwrap();
        assert_eq!((linked.id.as_str(), previous), ("r1", None));
        link(
            &mut rulings,
            "r2",
            enforced(EnforcementKind::Judgment, None),
        )
        .unwrap();
        assert!(
            link(
                &mut rulings,
                "r9",
                enforced(EnforcementKind::Judgment, None)
            )
            .is_err()
        );
        let shown = lines(&rulings);
        assert!(
            shown[0].ends_with("UTC) [hook: scripts/guard.sh]"),
            "{}",
            shown[0]
        );
        assert!(shown[1].ends_with("UTC) [judgment]"), "{}", shown[1]);
        assert!(
            shown[2].ends_with("[lint: scripts/comments.sh]"),
            "{}",
            shown[2]
        );
        record(&mut rulings, &new("plain", None), "lead", at(4)).unwrap();
        assert!(lines(&rulings)[3].ends_with("UTC) [unenforced]"));
        let mut successor = Vec::new();
        assert_eq!(inherit(&mut successor, &rulings), 4);
        assert_eq!(successor[0].enforced_by, rulings[0].enforced_by);
        assert_eq!(successor[3].enforced_by, None);
    }

    #[test]
    fn a_ruling_saved_before_links_loads_unchanged() {
        let old = r#"{"id":"r1","text":"x","by":"lead","at":"2026-11-23T10:01:00Z"}"#;
        let ruling: Ruling = serde_json::from_str(old).unwrap();
        assert_eq!(ruling.enforced_by, None);
        assert_eq!(serde_json::to_string(&ruling).unwrap(), old);
        let linked = Ruling {
            enforced_by: Some(enforced(EnforcementKind::Test, Some("tests/it/main.rs"))),
            ..ruling
        };
        let json = serde_json::to_value(&linked).unwrap();
        assert_eq!(
            json["enforced_by"],
            serde_json::json!({"kind": "test", "pointer": "tests/it/main.rs"})
        );
    }
}
