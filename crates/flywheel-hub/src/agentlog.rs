mod claude;
mod codex;
pub(crate) mod gemini;
mod tail;

pub use tail::{JsonlTail, Read};

use crate::telemetry::{self, Draft};
use crate::usage::{CodexTotals, Tokens, Turn};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
pub const READ_CHUNK: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Claude,
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartKind {
    Text,
    Input,
    Output,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub kind: PartKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Session(String),
    Model(String),
    Text {
        role: Role,
        id: String,
        parts: Vec<Part>,
    },
    ToolCall {
        id: String,
        name: String,
        input: String,
        call: Option<String>,
        subject: Option<String>,
    },
    ToolResult {
        id: String,
        call: String,
        output: String,
        error: bool,
    },
    Usage(Turn),
    TokenCount {
        total: Option<CodexTotals>,
        last: Option<CodexTotals>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Line {
    pub timestamp: Option<String>,
    pub events: Vec<Event>,
}

pub fn parse(format: Format, value: &Value, offset: u64) -> Line {
    let mut line = Line {
        timestamp: str_of(value, format.timestamp_key()).map(str::to_owned),
        events: Vec::new(),
    };
    match format {
        Format::Claude => claude::events(value, &mut line.events),
        Format::Codex => codex::events(value, offset, &mut line.events),
        Format::Gemini => gemini::events(value, &mut line.events),
    }
    line
}

impl Format {
    fn timestamp_key(self) -> &'static str {
        match self {
            Self::Claude | Self::Codex => "timestamp",
            Self::Gemini => "created_at",
        }
    }

    pub(crate) fn has_reply(self, bytes: &[u8]) -> bool {
        match self {
            Self::Claude => claude::has_reply(bytes),
            Self::Codex => codex::has_reply(bytes),
            Self::Gemini => gemini::has_reply(bytes),
        }
    }

    pub(crate) fn has_usage(self, bytes: &[u8]) -> bool {
        match self {
            Self::Claude => claude::has_usage(bytes),
            Self::Codex => codex::has_usage(bytes),
            Self::Gemini => gemini::has_usage(bytes),
        }
    }

    pub(crate) fn reply_texts(self, parts: Vec<Part>) -> Option<Vec<String>> {
        match self {
            Self::Claude => claude::reply_texts(parts),
            Self::Codex => codex::reply_texts(parts),
            Self::Gemini => gemini::reply_texts(parts),
        }
    }

    pub(crate) fn drafts(self, bytes: &[u8]) -> Vec<Draft> {
        match self {
            Self::Claude => claude::drafts(bytes),
            Self::Codex => codex::drafts(bytes),
            Self::Gemini => gemini::drafts(bytes),
        }
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

pub fn tool_text(input: &Value) -> String {
    match input {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(parsed @ Value::Object(_)) => tool_text(&parsed),
            _ => text.clone(),
        },
        Value::Object(fields) => {
            let mut lines = Vec::new();
            fields_text(fields, "", "", &mut lines);
            lines.join("\n")
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

const SUBJECT_KEYS: &[&str] = &[
    "command",
    "cmd",
    "file_path",
    "notebook_path",
    "pattern",
    "url",
    "query",
    "path",
    "description",
    "prompt",
];

pub fn tool_subject(input: &Value) -> Option<String> {
    let fields = match input {
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(fields)) => fields,
            _ => return None,
        },
        Value::Object(fields) => fields.clone(),
        _ => return None,
    };
    let given = |value: &Value| match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.clone()),
        Value::Array(items) if !items.is_empty() => Some(value.to_string()),
        _ => None,
    };
    let question = || {
        fields
            .get("questions")?
            .as_array()?
            .first()?
            .get("question")
            .and_then(given)
    };
    SUBJECT_KEYS
        .iter()
        .find_map(|k| fields.get(*k).and_then(given))
        .or_else(question)
        .or_else(|| {
            fields.values().find_map(|v| match v {
                Value::String(_) => given(v),
                _ => None,
            })
        })
}

const TOOL_TEXT_DEPTH: usize = 4;

fn fields_text(
    fields: &serde_json::Map<String, Value>,
    first: &str,
    indent: &str,
    lines: &mut Vec<String>,
) {
    for (i, (key, value)) in fields.iter().enumerate() {
        let lead = if i == 0 { first } else { indent };
        let items = value.as_array().filter(|items| {
            indent.len() < TOOL_TEXT_DEPTH * 4
                && !items.is_empty()
                && items.iter().all(Value::is_object)
        });
        match (value, items) {
            (_, Some(items)) => {
                lines.push(format!("{lead}{key}:"));
                let inner = format!("{indent}    ");
                for item in items {
                    if let Value::Object(item) = item {
                        fields_text(item, &format!("{indent}  - "), &inner, lines);
                    }
                }
            }
            (Value::String(text), None) => lines.push(format!("{lead}{key}: {text}")),
            (other, None) => lines.push(format!("{lead}{key}: {other}")),
        }
    }
}

fn result_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match str_of(p, "type") {
                Some("text") => str_of(p, "text").map(str::to_owned),
                Some("image") => Some("[image]".to_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn real_model(model: &str) -> bool {
    !model.is_empty() && !model.starts_with('<')
}

#[cfg(test)]
mod tests;
