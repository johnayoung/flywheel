use crate::events::{AgentEvent, EventType};
use crate::fold::number_as_i64;
use crate::models::Usage;
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemPhase {
    Started,
    Updated,
    Completed,
}

#[derive(Debug, Default)]
pub struct ItemNormalizer {
    emitted_messages: HashSet<String>,
    started_tools: HashSet<String>,
}

fn field(item: &Map<String, Value>, key: &str) -> Value {
    item.get(key).cloned().unwrap_or(Value::Null)
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

impl ItemNormalizer {
    pub fn item(
        &mut self,
        item: &Map<String, Value>,
        phase: ItemPhase,
        native_type: &str,
    ) -> Option<Vec<AgentEvent>> {
        let item_type = item
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| item.get("item_type").and_then(Value::as_str))?;
        let id = item.get("id").and_then(Value::as_str);
        let completed = phase == ItemPhase::Completed;
        let failed = matches!(
            item.get("status").and_then(Value::as_str),
            Some("failed" | "declined")
        );
        let event = |kind, payload| AgentEvent::with_native(kind, native_type, payload);
        match item_type {
            "agent_message" => {
                if !completed {
                    return Some(Vec::new());
                }
                if let Some(id) = id
                    && !self.emitted_messages.insert(id.to_string())
                {
                    return Some(Vec::new());
                }
                let text = item.get("text").and_then(Value::as_str)?;
                Some(vec![event(
                    EventType::AssistantMessage,
                    json!({"text": text}),
                )])
            }
            "reasoning" if completed => Some(vec![event(
                EventType::Thought,
                json!({"thinking": field(item, "text")}),
            )]),
            "reasoning" => Some(Vec::new()),
            "command_execution" => {
                let exit_code = item.get("exit_code").and_then(Value::as_i64);
                self.tool(
                    id?,
                    native_type,
                    (
                        "command_execution",
                        json!({"command": field(item, "command")}),
                    ),
                    completed.then(|| {
                        (
                            failed || !matches!(exit_code, Some(0) | None),
                            field(item, "aggregated_output"),
                        )
                    }),
                )
            }
            "file_change" => {
                if !completed {
                    return Some(Vec::new());
                }
                let changes = match item.get("changes") {
                    Some(Value::Array(list)) => list.clone(),
                    _ => Vec::new(),
                };
                let mut events = self.tool(
                    id?,
                    native_type,
                    ("file_change", json!({"changes": changes})),
                    Some((failed, Value::Null)),
                )?;
                for change in changes.iter().filter_map(Value::as_object) {
                    events.push(event(
                        EventType::FileChanged,
                        json!({"path": field(change, "path"), "kind": field(change, "kind")}),
                    ));
                }
                Some(events)
            }
            "mcp_tool_call" => {
                let name = format!(
                    "mcp:{}.{}",
                    value_text(item.get("server")),
                    value_text(item.get("tool"))
                );
                let input = match item.get("arguments") {
                    Some(arguments @ Value::Object(_)) => arguments.clone(),
                    None | Some(Value::Null) => json!({}),
                    Some(other) => json!({"arguments": other}),
                };
                let content = item
                    .get("error")
                    .filter(|error| !error.is_null())
                    .or_else(|| item.get("result").and_then(|result| result.get("content")))
                    .cloned()
                    .unwrap_or(Value::Null);
                self.tool(
                    id?,
                    native_type,
                    (&name, input),
                    completed.then_some((failed, content)),
                )
            }
            "web_search" => {
                if !completed {
                    return Some(Vec::new());
                }
                self.tool(
                    id?,
                    native_type,
                    ("web_search", json!({"query": field(item, "query")})),
                    Some((failed, Value::Null)),
                )
            }
            "todo_list" if phase == ItemPhase::Started => Some(Vec::new()),
            "todo_list" => Some(vec![event(
                EventType::PlanUpdated,
                json!({"items": field(item, "items")}),
            )]),
            "error" => Some(vec![event(
                EventType::Error,
                json!({"message": field(item, "message")}),
            )]),
            _ => None,
        }
    }

    fn tool(
        &mut self,
        id: &str,
        native_type: &str,
        (name, input): (&str, Value),
        finished: Option<(bool, Value)>,
    ) -> Option<Vec<AgentEvent>> {
        let mut events = Vec::new();
        if self.started_tools.insert(id.to_string()) {
            events.push(AgentEvent::with_native(
                EventType::ToolCallStarted,
                native_type,
                json!({"tool_use_id": id, "tool_name": name, "tool_input": input}),
            ));
        }
        if let Some((is_error, content)) = finished {
            events.push(AgentEvent::with_native(
                EventType::ToolCallFinished,
                native_type,
                json!({"tool_use_id": id, "is_error": is_error, "content": content}),
            ));
        }
        Some(events)
    }
}

fn snake_type(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "agentMessage" => "agent_message",
        "reasoning" => "reasoning",
        "commandExecution" => "command_execution",
        "fileChange" => "file_change",
        "mcpToolCall" => "mcp_tool_call",
        "webSearch" => "web_search",
        _ => return None,
    })
}

pub fn exec_shaped_item(item: &Map<String, Value>) -> Option<Map<String, Value>> {
    let kind = snake_type(item.get("type")?.as_str()?)?;
    let mut shaped = item.clone();
    shaped.insert("type".into(), json!(kind));
    match kind {
        "reasoning" => {
            let joined = ["summary", "content"]
                .iter()
                .filter_map(|key| item.get(*key)?.as_array())
                .find(|parts| !parts.is_empty())
                .map(|parts| {
                    let texts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
                    texts.join("\n")
                });
            shaped.insert("text".into(), json!(joined));
        }
        "command_execution" => {
            shaped.insert("exit_code".into(), field(item, "exitCode"));
            shaped.insert("aggregated_output".into(), field(item, "aggregatedOutput"));
        }
        "file_change" => {
            if let Some(Value::Array(changes)) = shaped.get_mut("changes") {
                for change in changes {
                    if let Some(kind) = change.pointer("/kind/type").cloned() {
                        change["kind"] = kind;
                    }
                }
            }
        }
        _ => {}
    }
    Some(shaped)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: i64,
    pub cached: i64,
    pub cache_write: i64,
    pub output: i64,
}

impl TokenCounts {
    pub fn read(raw: &Value, keys: [&str; 4]) -> Self {
        let int = |key: &str| raw.get(key).and_then(number_as_i64).unwrap_or(0);
        let [input, cached, cache_write, output] = keys;
        Self {
            input: int(input),
            cached: int(cached),
            cache_write: int(cache_write),
            output: int(output),
        }
    }

    pub fn from_app_server(raw: &Value) -> Self {
        Self::read(
            raw,
            [
                "inputTokens",
                "cachedInputTokens",
                "cacheWriteInputTokens",
                "outputTokens",
            ],
        )
    }

    pub fn minus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_sub(other.input),
            cached: self.cached.saturating_sub(other.cached),
            cache_write: self.cache_write.saturating_sub(other.cache_write),
            output: self.output.saturating_sub(other.output),
        }
    }

    pub fn plus(self, other: Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            cached: self.cached.saturating_add(other.cached),
            cache_write: self.cache_write.saturating_add(other.cache_write),
            output: self.output.saturating_add(other.output),
        }
    }

    pub fn usage(self) -> Usage {
        let uncached = self
            .input
            .saturating_sub(self.cached)
            .saturating_sub(self.cache_write)
            .max(0);
        Usage::from([
            ("input_tokens".to_string(), uncached),
            ("output_tokens".to_string(), self.output),
            ("cache_read_input_tokens".to_string(), self.cached),
            ("cache_creation_input_tokens".to_string(), self.cache_write),
        ])
    }
}
