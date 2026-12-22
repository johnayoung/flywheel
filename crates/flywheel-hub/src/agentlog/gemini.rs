use super::*;

const REQUEST_OPEN: &str = "<USER_REQUEST>\n";
const STARTED_AGO_MS: i64 = 60_000;
const REQUEST_CLOSE: &str = "\n</USER_REQUEST>";

pub fn request_text(content: &str) -> &str {
    let Some(rest) = content.trim_start().strip_prefix(REQUEST_OPEN) else {
        return content;
    };
    rest.rfind(REQUEST_CLOSE).map_or(rest, |end| &rest[..end])
}

fn output_text(content: &str) -> &str {
    let mut rest = content;
    for stamp in ["Created At: ", "Completed At: "] {
        if rest.starts_with(stamp) {
            rest = rest.split_once('\n').map_or("", |(_, tail)| tail);
        }
    }
    rest
}

pub(super) fn events(value: &Value, events: &mut Vec<Event>) {
    let Some(step) = value.get("step_index").and_then(Value::as_u64) else {
        return;
    };
    let content = str_of(value, "content").unwrap_or_default();
    match (str_of(value, "type"), str_of(value, "source")) {
        (Some("USER_INPUT"), Some("USER_EXPLICIT")) => events.push(Event::Text {
            role: Role::User,
            id: format!("step-{step}"),
            parts: vec![Part {
                kind: PartKind::Input,
                text: request_text(content).to_owned(),
            }],
        }),
        (Some("PLANNER_RESPONSE"), _) => planner(value, step, content, events),
        (Some("CHECKPOINT" | "SYSTEM_MESSAGE" | "USER_INPUT") | None, _) => {}
        (Some(_), Some("MODEL")) => {
            let error = matches!(str_of(value, "status"), Some("ERROR" | "CANCELED"));
            let output = str_of(value, "error").unwrap_or_else(|| output_text(content));
            events.push(Event::ToolResult {
                id: format!("step-{step}"),
                call: format!("call-{step}"),
                output: output.to_owned(),
                error,
            });
        }
        _ => {}
    }
}

fn planner(value: &Value, step: u64, content: &str, events: &mut Vec<Event>) {
    if let Some(model) = str_of(value, "model").filter(|m| !m.is_empty()) {
        events.push(Event::Model(model.to_owned()));
        let tokens = Tokens {
            input: count(value, "input_tokens"),
            output: count(value, "output_tokens"),
            cache_read: count(value, "cache_read_tokens"),
            ..Tokens::default()
        };
        if !tokens.is_zero() {
            events.push(Event::Usage(Turn {
                id: Some(format!(
                    "{}-{step}",
                    str_of(value, "created_at").unwrap_or_default()
                )),
                model: model.to_owned(),
                fast: false,
                timestamp: str_of(value, "created_at").map(str::to_owned),
                tokens,
            }));
        }
    }
    if !content.trim().is_empty() {
        events.push(Event::Text {
            role: Role::Assistant,
            id: format!("step-{step}"),
            parts: vec![Part {
                kind: PartKind::Output,
                text: content.to_owned(),
            }],
        });
    }
    let calls = value.get("tool_calls").and_then(Value::as_array);
    for (n, call) in calls.into_iter().flatten().enumerate() {
        let result = step + 1 + n as u64;
        let (name, input) = telemetry::gemini::call(
            str_of(call, "name").unwrap_or("tool"),
            call.get("args").unwrap_or(&Value::Null),
        );
        events.push(Event::ToolCall {
            id: format!("step-{step}-{n}"),
            name,
            subject: tool_subject(&input),
            input: tool_text(&input),
            call: Some(format!("call-{result}")),
        });
    }
}

pub(crate) fn conversation_of(transcript: &std::path::Path) -> Option<String> {
    let brain = transcript.ancestors().nth(3)?;
    Some(brain.file_name()?.to_str()?.to_owned())
}

pub(crate) fn has_reply(bytes: &[u8]) -> bool {
    contains(bytes, b"\"PLANNER_RESPONSE\"") && contains(bytes, b"\"content\"")
}

pub(crate) fn has_usage(bytes: &[u8]) -> bool {
    contains(bytes, b"\"PLANNER_RESPONSE\"")
}

pub(crate) fn reply_texts(parts: Vec<Part>) -> Option<Vec<String>> {
    Some(parts.into_iter().map(|p| p.text).collect())
}

pub(crate) fn drafts(bytes: &[u8]) -> Vec<Draft> {
    if !telemetry::gemini::is_checkpoint(bytes) {
        return Vec::new();
    }
    let now = telemetry::now_ms();
    let at = serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|row| str_of(&row, "created_at").and_then(telemetry::ms_of))
        .filter(|at| now - at > STARTED_AGO_MS)
        .unwrap_or(now);
    ["pre", "post"]
        .map(|phase| {
            Draft::new(
                at,
                telemetry::event::What::Compact {
                    phase: phase.to_owned(),
                    trigger: None,
                },
            )
        })
        .into()
}
