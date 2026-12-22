use super::scan::Corpus;
use super::{MAX_MESSAGE_BYTES, MAX_TRANSCRIPT_BYTES, MessageKind};
use crate::agentlog::{self, Event, Format, JsonlTail, Line, Read, Role};
use serde::Serialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub id: String,
    pub role: Role,
    pub kind: MessageKind,
    pub tool: Option<String>,
    pub timestamp: Option<String>,
    pub text: String,
    pub call: Option<String>,
    pub error: bool,
    pub subject: Option<String>,
}

fn tool_message(
    id: String,
    name: &str,
    input: String,
    call: Option<String>,
    subject: Option<String>,
    timestamp: Option<String>,
) -> Extracted {
    Extracted {
        subject,
        id,
        role: Role::Assistant,
        kind: MessageKind::Tool,
        tool: Some(name.to_owned()),
        timestamp,
        call,
        error: false,
        text: if input.is_empty() {
            name.to_owned()
        } else {
            format!("{name}\n{input}")
        },
    }
}

pub fn messages_of(format: Format, line: Line) -> Vec<Extracted> {
    let joiner = match format {
        Format::Claude => "\n\n",
        Format::Codex | Format::Gemini => "\n",
    };
    let mut out = Vec::new();
    for event in line.events {
        match event {
            Event::Text { role, id, parts } => {
                let text = parts
                    .iter()
                    .map(|p| p.text.as_str())
                    .collect::<Vec<_>>()
                    .join(joiner);
                if !text.trim().is_empty() {
                    out.push(Extracted {
                        id,
                        role,
                        kind: MessageKind::Text,
                        tool: None,
                        timestamp: line.timestamp.clone(),
                        text,
                        call: None,
                        error: false,
                        subject: None,
                    });
                }
            }
            Event::ToolCall {
                id,
                name,
                input,
                call,
                subject,
            } => {
                out.push(tool_message(
                    id,
                    &name,
                    input,
                    call,
                    subject,
                    line.timestamp.clone(),
                ));
            }
            Event::ToolResult {
                id,
                call,
                output,
                error,
            } => out.push(Extracted {
                id,
                role: Role::User,
                kind: MessageKind::Result,
                tool: None,
                timestamp: line.timestamp.clone(),
                text: output,
                call: Some(call),
                error,
                subject: None,
            }),
            Event::Session(_) | Event::Model(_) | Event::Usage(_) | Event::TokenCount { .. } => {}
        }
    }
    out
}

pub fn claude_messages(value: &Value) -> Vec<Extracted> {
    messages_of(Format::Claude, agentlog::parse(Format::Claude, value, 0))
}

pub fn codex_messages(value: &Value, offset: u64) -> Vec<Extracted> {
    messages_of(Format::Codex, agentlog::parse(Format::Codex, value, offset))
}

#[derive(Debug, Clone, Serialize)]
pub struct MessageMeta {
    pub index: u64,
    pub message_id: String,
    pub role: Role,
    pub kind: MessageKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    pub timestamp: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_index: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
}

const CALL_LABEL_CHARS: usize = 80;

pub fn call_label(text: &str, subject: Option<&str>) -> String {
    let mut lines = text.lines();
    let name = lines.next().unwrap_or_default().trim();
    let value = subject.map(argv_text).unwrap_or_else(|| {
        let input: Vec<&str> = lines.filter(|l| !l.trim().is_empty()).collect();
        input
            .iter()
            .find_map(|l| l.strip_prefix("*** ").and_then(|l| l.split_once("File: ")))
            .map(|(_, f)| f.trim().to_owned())
            .or_else(|| input.first().map(|l| l.trim().to_owned()))
            .unwrap_or_default()
    });
    let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars = value.chars().count();
    let value = if chars <= CALL_LABEL_CHARS {
        value
    } else if !value.contains(' ') && value.contains('/') {
        let skip = chars - (CALL_LABEL_CHARS - 1);
        let at = value.char_indices().nth(skip).map_or(0, |(at, _)| at);
        format!("\u{2026}{}", &value[at..])
    } else {
        let at = value
            .char_indices()
            .nth(CALL_LABEL_CHARS)
            .map_or(value.len(), |(at, _)| at);
        format!("{}\u{2026}", &value[..at])
    };
    match (name.is_empty(), value.is_empty()) {
        (_, true) => name.to_owned(),
        (true, false) => value,
        (false, false) => format!("{name}: {value}"),
    }
}

fn argv_text(value: &str) -> String {
    let Ok(argv) = serde_json::from_str::<Vec<String>>(value) else {
        return value.to_owned();
    };
    match argv.as_slice() {
        [shell, flag, script]
            if matches!(shell.rsplit('/').next(), Some("bash" | "sh" | "zsh"))
                && matches!(flag.as_str(), "-c" | "-lc") =>
        {
            script.clone()
        }
        _ => argv.join(" "),
    }
}

fn cut_to(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

#[derive(Debug)]
pub(crate) struct TranscriptIndex {
    tail: JsonlTail,
    format: Format,
    pub(crate) messages: VecDeque<MessageMeta>,
    pub(crate) corpus: Corpus,
    pub(crate) next_index: u64,
    pub(crate) error: Option<String>,
    pub(crate) meta_bytes: usize,
    pub(crate) cap: usize,
    calls: VecDeque<(String, String, u64, String)>,
}

const CALLS_KEPT: usize = 64;

pub(crate) fn meta_cost(meta: &MessageMeta) -> usize {
    std::mem::size_of::<MessageMeta>()
        + meta.message_id.len()
        + meta.tool.as_ref().map_or(0, String::len)
        + meta.timestamp.as_ref().map_or(0, String::len)
        + meta.call.as_ref().map_or(0, String::len)
}

impl TranscriptIndex {
    pub(crate) fn new(path: PathBuf, format: Format) -> Self {
        Self {
            tail: JsonlTail::new(path),
            format,
            messages: VecDeque::new(),
            corpus: Corpus::default(),
            next_index: 0,
            error: None,
            meta_bytes: 0,
            cap: MAX_TRANSCRIPT_BYTES,
            calls: VecDeque::new(),
        }
    }

    fn clear(&mut self) {
        self.messages.clear();
        self.corpus = Corpus::default();
        self.next_index = 0;
        self.error = None;
        self.meta_bytes = 0;
        self.calls.clear();
    }

    pub(crate) fn update(&mut self, deadline: Instant) -> bool {
        let mut tail = std::mem::take(&mut self.tail);
        let read = tail.read(Some(deadline), &mut |read| match read {
            Read::Restart => self.clear(),
            Read::Line { bytes, start } => self.line(bytes, start),
        });
        self.tail = tail;
        match read {
            Ok(complete) => {
                self.error = None;
                complete
            }
            Err(e) => {
                self.error = Some(format!("cannot read {}: {e}", self.tail.path.display()));
                true
            }
        }
    }

    fn line(&mut self, line: &[u8], offset: u64) {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        let messages = messages_of(self.format, agentlog::parse(self.format, &value, offset));
        for mut message in messages {
            let (mut call_index, mut call_text) = (None, None);
            match (message.kind, &message.call) {
                (MessageKind::Tool, Some(call)) => {
                    if self.calls.len() == CALLS_KEPT {
                        self.calls.pop_front();
                    }
                    let name = message.tool.clone().unwrap_or_default();
                    let label = call_label(&message.text, message.subject.as_deref());
                    self.calls
                        .push_back((call.clone(), name, self.next_index, label));
                }
                (MessageKind::Result, Some(call)) => {
                    let found = self.calls.iter().rev().find(|(id, ..)| id == call);
                    message.tool = found.map(|(_, name, ..)| name.clone());
                    call_index = found.map(|(_, _, index, _)| *index);
                    call_text = found.map(|(.., label)| label.clone());
                }
                _ => {}
            }
            let truncated = cut_to(&mut message.text, MAX_MESSAGE_BYTES);
            self.corpus.push(&message.text);
            let meta = MessageMeta {
                index: self.next_index,
                message_id: message.id,
                role: message.role,
                kind: message.kind,
                tool: message.tool,
                timestamp: message.timestamp,
                truncated,
                error: message.error,
                call_index,
                call: call_text,
            };
            self.meta_bytes += meta_cost(&meta);
            self.messages.push_back(meta);
            self.next_index += 1;
        }
        if self.footprint() > self.cap {
            let excess = self.footprint() - self.cap * 3 / 4;
            let (mut freed, mut n) = (0, 0);
            while freed < excess && n < self.messages.len() {
                freed += self.unit_cost(n);
                n += 1;
            }
            self.corpus.drop_front(n);
            for meta in self.messages.drain(..n) {
                self.meta_bytes -= meta_cost(&meta);
            }
        }
    }

    fn unit_cost(&self, unit: usize) -> usize {
        self.corpus.unit(unit).len()
            + 1
            + std::mem::size_of::<usize>()
            + meta_cost(&self.messages[unit])
    }

    pub(crate) fn footprint(&self) -> usize {
        self.corpus.text.len()
            + self.corpus.starts.len() * std::mem::size_of::<usize>()
            + self.meta_bytes
            + self.tail.pending_len()
    }

    pub(crate) fn first_index(&self) -> u64 {
        self.messages.front().map_or(self.next_index, |m| m.index)
    }
}
