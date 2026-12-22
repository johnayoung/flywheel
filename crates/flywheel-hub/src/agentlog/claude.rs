use super::*;

pub(super) fn events(value: &Value, events: &mut Vec<Event>) {
    if let Some(session) = str_of(value, "sessionId") {
        events.push(Event::Session(session.to_owned()));
    }
    let role = match str_of(value, "type") {
        Some("user") => Role::User,
        Some("assistant") => Role::Assistant,
        _ => return,
    };
    let Some(message) = value.get("message") else {
        return;
    };
    if role == Role::Assistant {
        if let Some(model) = str_of(message, "model").filter(|m| real_model(m)) {
            events.push(Event::Model(model.to_owned()));
        }
        if let Some(turn) = usage(value, message) {
            events.push(Event::Usage(turn));
        }
    }
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return;
    }
    let Some(id) = str_of(value, "uuid").or_else(|| str_of(message, "id")) else {
        return;
    };
    let mut parts = Vec::new();
    let mut tools = Vec::new();
    let mut results = Vec::new();
    match message.get("content") {
        Some(Value::String(text)) => parts.push(Part {
            kind: PartKind::Text,
            text: text.clone(),
        }),
        Some(Value::Array(content)) => {
            for part in content {
                match str_of(part, "type") {
                    Some("text") => parts.extend(str_of(part, "text").map(|text| Part {
                        kind: PartKind::Text,
                        text: text.to_owned(),
                    })),
                    Some("tool_use") => tools.push(part),
                    Some("tool_result") => results.push(part),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if !parts.is_empty() {
        events.push(Event::Text {
            role,
            id: id.to_owned(),
            parts,
        });
    }
    for (i, part) in tools.into_iter().enumerate() {
        events.push(Event::ToolCall {
            id: format!("{id}#tool{i}"),
            name: str_of(part, "name").unwrap_or("tool").to_owned(),
            input: part.get("input").map(tool_text).unwrap_or_default(),
            call: str_of(part, "id").map(str::to_owned),
            subject: part.get("input").and_then(tool_subject),
        });
    }
    for (i, part) in results.into_iter().enumerate() {
        events.push(Event::ToolResult {
            id: format!("{id}#result{i}"),
            call: str_of(part, "tool_use_id").unwrap_or_default().to_owned(),
            output: part.get("content").map(result_text).unwrap_or_default(),
            error: part.get("is_error").and_then(Value::as_bool) == Some(true),
        });
    }
}

fn usage(value: &Value, message: &Value) -> Option<Turn> {
    let usage = message.get("usage").filter(|u| u.is_object())?;
    let model = str_of(message, "model").filter(|m| real_model(m))?;
    let written = count(usage, "cache_creation_input_tokens");
    let (write_5m, write_1h) = match usage.get("cache_creation") {
        Some(split) if split.is_object() => (
            count(split, "ephemeral_5m_input_tokens"),
            count(split, "ephemeral_1h_input_tokens"),
        ),
        _ => (written, 0),
    };
    let tokens = Tokens {
        input: count(usage, "input_tokens"),
        output: count(usage, "output_tokens"),
        cache_read: count(usage, "cache_read_input_tokens"),
        cache_write_5m: write_5m,
        cache_write_1h: write_1h,
    };
    if tokens.is_zero() {
        return None;
    }
    Some(Turn {
        id: str_of(message, "id")
            .or_else(|| str_of(value, "uuid"))
            .map(str::to_owned),
        model: model.to_owned(),
        fast: str_of(usage, "speed") == Some("fast"),
        timestamp: str_of(value, "timestamp").map(str::to_owned),
        tokens,
    })
}

pub(crate) fn has_reply(bytes: &[u8]) -> bool {
    contains(bytes, b"\"type\":\"text\"") && contains(bytes, b"\"type\":\"assistant\"")
}

pub(crate) fn has_usage(bytes: &[u8]) -> bool {
    contains(bytes, b"\"usage\"") && contains(bytes, b"\"type\":\"assistant\"")
}

pub(crate) fn reply_texts(parts: Vec<Part>) -> Option<Vec<String>> {
    Some(parts.into_iter().map(|p| p.text).collect())
}

pub(crate) fn drafts(bytes: &[u8]) -> Vec<Draft> {
    if !contains(bytes, b"\"queue-operation\"") || !contains(bytes, b"<task-notification>") {
        return Vec::new();
    }
    serde_json::from_slice::<Value>(bytes)
        .map(|value| telemetry::claude::queued_background_ends(&value, telemetry::now_ms()))
        .unwrap_or_default()
}
