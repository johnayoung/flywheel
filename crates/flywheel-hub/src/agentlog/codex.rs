use super::*;

const CONTEXT_PREFIXES: &[&str] = &["<environment_context>", "<user_instructions>"];

pub(super) fn events(value: &Value, offset: u64, events: &mut Vec<Event>) {
    let item = match str_of(value, "type") {
        Some("session_meta") => {
            if let Some(id) = value.get("payload").and_then(|p| str_of(p, "id")) {
                events.push(Event::Session(id.to_owned()));
            }
            return;
        }
        Some("turn_context") => {
            if let Some(model) = value
                .get("payload")
                .and_then(|p| str_of(p, "model"))
                .filter(|m| !m.is_empty())
            {
                events.push(Event::Model(model.to_owned()));
            }
            return;
        }
        Some("event_msg") => {
            events.extend(value.get("payload").and_then(token_count));
            return;
        }
        Some("response_item") => match value.get("payload") {
            Some(payload) => payload,
            None => return,
        },
        _ => value,
    };
    let id = || {
        str_of(item, "id")
            .or_else(|| str_of(item, "call_id"))
            .map_or_else(|| format!("@{offset}"), str::to_owned)
    };
    let call = |name: &str, input: Option<&Value>| Event::ToolCall {
        id: id(),
        name: name.to_owned(),
        input: input.map(tool_text).unwrap_or_default(),
        call: str_of(item, "call_id").map(str::to_owned),
        subject: input.and_then(tool_subject),
    };
    let event = match str_of(item, "type") {
        Some("message") => {
            let role = match str_of(item, "role") {
                Some("user") => Role::User,
                Some("assistant") => Role::Assistant,
                _ => return,
            };
            let parts: Vec<Part> = item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    let kind = match str_of(p, "type") {
                        Some("input_text") => PartKind::Input,
                        Some("output_text") => PartKind::Output,
                        _ => return None,
                    };
                    str_of(p, "text").map(|text| Part {
                        kind,
                        text: text.to_owned(),
                    })
                })
                .collect();
            if parts.is_empty() || (role == Role::User && injected_context(&parts)) {
                return;
            }
            Event::Text {
                role,
                id: id(),
                parts,
            }
        }
        Some("function_call") => call(
            str_of(item, "name").unwrap_or("function"),
            item.get("arguments"),
        ),
        Some("custom_tool_call") => call(str_of(item, "name").unwrap_or("tool"), item.get("input")),
        Some("local_shell_call") => {
            let command = item
                .get("action")
                .and_then(|a| a.get("command"))
                .and_then(Value::as_array)
                .map(|argv| {
                    argv.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            call("shell", Some(&Value::String(command)))
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let Some(call) = str_of(item, "call_id") else {
                return;
            };
            let output = match item.get("output") {
                Some(Value::String(text)) => serde_json::from_str::<Value>(text)
                    .ok()
                    .and_then(|v| v.get("output").and_then(Value::as_str).map(str::to_owned))
                    .unwrap_or_else(|| text.clone()),
                Some(other) => result_text(other),
                None => String::new(),
            };
            Event::ToolResult {
                id: format!("{}#result", id()),
                call: call.to_owned(),
                output,
                error: false,
            }
        }
        _ => return,
    };
    events.push(event);
}

fn injected_context(parts: &[Part]) -> bool {
    let text = parts
        .iter()
        .map(|p| p.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let trimmed = text.trim_start();
    CONTEXT_PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn token_count(payload: &Value) -> Option<Event> {
    if str_of(payload, "type")? != "token_count" {
        return None;
    }
    let info = payload.get("info").filter(|i| i.is_object())?;
    let total = info
        .get("total_token_usage")
        .and_then(CodexTotals::from_json);
    let last = info
        .get("last_token_usage")
        .and_then(CodexTotals::from_json);
    (total.is_some() || last.is_some()).then_some(Event::TokenCount { total, last })
}

pub(crate) fn has_reply(bytes: &[u8]) -> bool {
    contains(bytes, b"\"output_text\"")
}

pub(crate) fn has_usage(bytes: &[u8]) -> bool {
    contains(bytes, b"token_count") || contains(bytes, b"turn_context")
}

pub(crate) fn reply_texts(parts: Vec<Part>) -> Option<Vec<String>> {
    let outputs: Vec<String> = parts
        .into_iter()
        .filter(|p| p.kind == PartKind::Output)
        .map(|p| p.text)
        .collect();
    (!outputs.is_empty()).then(|| vec![outputs.concat()])
}

pub(crate) fn drafts(bytes: &[u8]) -> Vec<Draft> {
    if !telemetry::codex::relevant(bytes) {
        return Vec::new();
    }
    serde_json::from_slice::<Value>(bytes)
        .map(|value| telemetry::codex::line(&value, telemetry::now_ms()))
        .unwrap_or_default()
}
