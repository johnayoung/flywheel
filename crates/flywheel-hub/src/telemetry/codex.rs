use super::claude::{self, steps};
use super::event::{AskKind, AskQuestion, Draft, Outcome, QuestionType, What};
use super::summary;
use serde_json::Value;

const MARKERS: &[&[u8]] = &[
    b"\"function_call",
    b"\"custom_tool_call",
    b"\"local_shell_call",
    b"\"task_started\"",
    b"\"task_complete\"",
    b"\"turn_aborted\"",
    b"\"token_count\"",
    b"\"session_meta\"",
    b"\"turn_context\"",
    b"\"UserMessage\"",
    b"\"user_message\"",
    b"\"CommandExecution\"",
];

pub fn relevant(bytes: &[u8]) -> bool {
    MARKERS
        .iter()
        .any(|marker| bytes.windows(marker.len()).any(|w| w == *marker))
}

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

pub const COMMAND_TOOL: &str = "Bash";

const TEAM_TOOL: &str = "collaboration";

const QUESTION_TOOL: &str = "request_user_input_async";

const MAX_QUESTIONS: usize = 8;

const COMPACTED_WITHIN_MS: i64 = 60_000;

const MAX_CHOICES: usize = 6;

pub fn from_subagent(payload: &Value) -> bool {
    str_of(payload, "agent_id").is_some()
}

pub fn hook(event: &str, payload: &Value, ts: i64) -> Vec<Draft> {
    let main_only = matches!(
        event,
        "SessionStart"
            | "UserPromptSubmit"
            | "Stop"
            | "Interrupt"
            | "SessionEnd"
            | "PreCompact"
            | "PostCompact"
    );
    if main_only && from_subagent(payload) {
        return Vec::new();
    }
    match event {
        "PermissionRequest" => return Vec::new(),
        "Interrupt" => {
            return vec![Draft::new(
                ts,
                What::TurnFinished {
                    ending: None,
                    quiet_for: None,
                },
            )];
        }
        _ => {}
    }
    let mut payload = payload.clone();
    let tool = str_of(&payload, "tool_name").map(|name| {
        name.strip_prefix(TEAM_TOOL)
            .filter(|n| !n.is_empty())
            .unwrap_or(name)
            .to_owned()
    });
    if let Some(tool) = &tool {
        payload["tool_name"] = tool.as_str().into();
    }
    if tool.as_deref() == Some("apply_patch")
        && let Some(patch) = payload.pointer("/tool_input/command").cloned()
    {
        payload["tool_input"] = serde_json::json!({ "input": patch });
    }
    if str_of(&payload, "agent_type") == Some("default") {
        payload["agent_type"] = "subagent".into();
    }
    let mut drafts = claude::hook_of("codex", event, &payload, ts);
    for draft in &mut drafts {
        if let What::ToolFinished { outcome, error, .. } = &mut draft.what
            && let Some(code) = str_of(&payload, "tool_response")
                .and_then(|r| r.strip_prefix("Exit code: "))
                .and_then(|r| r.lines().next())
                .filter(|code| *code != "0")
        {
            *outcome = Outcome::Error;
            *error = Some(format!("exit code {code}"));
        }
    }
    if event == "PreToolUse" && tool.as_deref() == Some(QUESTION_TOOL) && !from_subagent(&payload) {
        drafts.extend(asked(&payload["tool_input"]).map(|what| Draft::new(ts, what)));
    }
    drafts
}

fn asked(input: &Value) -> Option<What> {
    let questions: Vec<AskQuestion> = input
        .get("questions")
        .and_then(Value::as_array)?
        .iter()
        .take(MAX_QUESTIONS)
        .filter_map(|q| {
            let options: Vec<_> = q
                .get("options")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(super::ask::choice)
                .take(MAX_CHOICES)
                .collect();
            Some(AskQuestion {
                text: summary::capped(
                    str_of(q, "title").or_else(|| str_of(q, "question"))?,
                    summary::QUESTION_CAP,
                ),
                kind: if options.len() < 2 {
                    QuestionType::Text
                } else {
                    QuestionType::Choice
                },
                options: if options.len() < 2 {
                    Vec::new()
                } else {
                    options
                },
                ..AskQuestion::default()
            })
        })
        .collect();
    let text = match questions.as_slice() {
        [] => return None,
        [only] => only.text.clone(),
        many => format!("Codex asks {} questions", many.len()),
    };
    Some(What::Asked {
        kind: AskKind::Answer,
        text,
        command: None,
        options: Vec::new(),
        questions,
        prompt: None,
        hold: None,
        cause: None,
        recommendation: None,
        context: None,
        about: None,
        dialog: false,
        live: true,
    })
}

pub fn beside_hooks(drafts: Vec<Draft>, turn_since: Option<i64>, last_ts: i64) -> Vec<Draft> {
    let mut kept: Vec<Draft> = Vec::new();
    for mut draft in drafts {
        let same = |have: &Draft| match (&have.what, &draft.what) {
            (What::RateLimit { window: a, .. }, What::RateLimit { window: b, .. }) => a == b,
            (What::Compact { .. }, _) => false,
            (a, b) => a.kind() == b.kind(),
        };
        let reading = matches!(
            draft.what,
            What::Usage { .. }
                | What::ContextUsage { .. }
                | What::RateLimit { .. }
                | What::PlanSet { .. }
                | What::SessionStarted { .. }
        );
        let failure = matches!(
            draft.what,
            What::RateLimited { .. } | What::TurnFailed { .. }
        ) && turn_since.is_some_and(|since| draft.ts >= since);
        let compaction = matches!(draft.what, What::Compact { .. })
            && super::now_ms() - draft.ts < COMPACTED_WITHIN_MS;
        if !reading && !failure && !compaction {
            continue;
        }
        kept.retain(|have| !same(have));
        draft.ts = draft.ts.max(last_ts);
        kept.push(draft);
    }
    kept
}

pub fn line(value: &Value, now: i64) -> Vec<Draft> {
    let ts = str_of(value, "timestamp")
        .and_then(super::ms_of)
        .unwrap_or(now);
    let draft = |what: What| Draft::new(ts, what);
    let payload = value.get("payload").unwrap_or(&Value::Null);
    match str_of(value, "type") {
        Some("session_meta") => vec![draft(What::SessionStarted {
            harness: "codex".to_owned(),
            conversation: str_of(payload, "id").map(str::to_owned),
            model: None,
            label: None,
            dir: None,
            links: None,
            source: None,
        })],
        Some("turn_context") => str_of(payload, "model")
            .map(|model| {
                draft(What::SessionStarted {
                    harness: "codex".to_owned(),
                    conversation: None,
                    model: Some(model.to_owned()),
                    label: None,
                    dir: None,
                    links: None,
                    source: None,
                })
            })
            .into_iter()
            .collect(),
        Some("event_msg") => event_msg(payload, ts),
        Some("response_item") => response_item(payload, ts),
        _ => response_item(value, ts),
    }
}

fn rollout_prompt(text: &str, ts: i64) -> Draft {
    let relayed = !matches!(
        crate::holds::sender_of_prompt(text, |_| false),
        crate::holds::Sender::Operator
    );
    let mut draft = Draft::new(
        ts,
        What::TurnStarted {
            title: summary::text(text),
            relayed,
            from: None,
            fyi: false,
        },
    );
    if !relayed {
        draft.operator_prompt =
            crate::holds::objective_text(text).and_then(|prompt| summary::block(prompt, 1500));
    }
    draft
}

fn event_msg(payload: &Value, ts: i64) -> Vec<Draft> {
    let draft = |what: What| Draft::new(ts, what);
    match str_of(payload, "type") {
        Some("task_started") => vec![draft(What::TurnStarted {
            title: String::new(),
            relayed: false,
            from: None,
            fyi: false,
        })],
        Some("task_complete") if payload.get("error").is_some_and(|e| !e.is_null()) => {
            failed(&payload["error"], ts)
        }
        Some("task_complete") => vec![draft(What::TurnFinished {
            ending: str_of(payload, "last_agent_message").and_then(summary::ending),
            quiet_for: None,
        })],
        Some("turn_aborted") => vec![draft(What::TurnFinished {
            ending: None,
            quiet_for: None,
        })],
        Some("user_message") => str_of(payload, "message")
            .map(|text| rollout_prompt(text, ts))
            .into_iter()
            .collect(),
        Some("item_completed") => {
            let item = payload.get("item").unwrap_or(&Value::Null);
            if str_of(item, "type") == Some("CommandExecution") {
                return str_of(item, "id")
                    .zip(str_of(item, "status"))
                    .map(|(id, status)| {
                        draft(What::BackgroundFinished {
                            task: id.to_owned(),
                            status: status.to_owned(),
                            queued: false,
                        })
                    })
                    .into_iter()
                    .collect();
            }
            if str_of(item, "type") != Some("UserMessage") {
                return Vec::new();
            }
            let text: String = item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|part| str_of(part, "text"))
                .collect::<Vec<_>>()
                .join(" ");
            vec![rollout_prompt(&text, ts)]
        }
        Some("token_count") => token_count(payload, ts),
        _ => Vec::new(),
    }
}

fn failed(error: &Value, ts: i64) -> Vec<Draft> {
    let info = error.get("codex_error_info").unwrap_or(&Value::Null);
    let name = info
        .as_str()
        .or_else(|| info.as_object()?.keys().next().map(String::as_str))
        .unwrap_or("error");
    let detail = str_of(error, "message").map(summary::text);
    let mut drafts = Vec::new();
    let limited = name == "usage_limit_exceeded";
    if limited {
        drafts.push(Draft::new(
            ts,
            What::RateLimited {
                detail: detail.clone(),
            },
        ));
    }
    drafts.push(Draft::new(
        ts,
        What::TurnFailed {
            error: if limited { "rate_limit" } else { name }.to_owned(),
            detail,
        },
    ));
    drafts
}

fn token_count(payload: &Value, ts: i64) -> Vec<Draft> {
    let mut drafts = Vec::new();
    let info = payload.get("info").unwrap_or(&Value::Null);
    if let Some(total) = info.get("total_token_usage").filter(|t| t.is_object()) {
        let cached = count(total, "cached_input_tokens");
        drafts.push(Draft::new(
            ts,
            What::Usage {
                input: count(total, "input_tokens")
                    .saturating_sub(cached)
                    .saturating_sub(count(total, "cache_write_input_tokens")),
                output: count(total, "output_tokens"),
                cache_read: cached,
                cache_write: count(total, "cache_write_input_tokens"),
                cost_usd: None,
            },
        ));
    }
    let window = count(info, "model_context_window");
    if let Some(last) = info.get("last_token_usage").filter(|_| window > 0) {
        drafts.push(Draft::new(
            ts,
            What::ContextUsage {
                used: count(last, "total_tokens").max(count(last, "input_tokens")),
                window,
                exact: true,
            },
        ));
    }
    let limits = payload.get("rate_limits").unwrap_or(&Value::Null);
    for slot in ["primary", "secondary"] {
        let Some(reading) = limits.get(slot).filter(|r| r.is_object()) else {
            continue;
        };
        let Some(used_pct) = reading.get("used_percent").and_then(Value::as_f64) else {
            continue;
        };
        let window = match count(reading, "window_minutes") {
            300 => "five_hour".to_owned(),
            10080 => "seven_day".to_owned(),
            0 => slot.to_owned(),
            minutes => format!("{minutes}m"),
        };
        drafts.push(Draft::new(
            ts,
            What::RateLimit {
                window,
                used_pct,
                resets_at: reading.get("resets_at").and_then(Value::as_i64),
            },
        ));
    }
    if str_of(limits, "rate_limit_reached_type").is_some() {
        drafts.push(Draft::new(
            ts,
            What::RateLimited {
                detail: str_of(limits, "rate_limit_reached_type").map(summary::text),
            },
        ));
    }
    drafts
}

fn response_item(item: &Value, ts: i64) -> Vec<Draft> {
    let draft = |what: What| Draft::new(ts, what);
    let Some(call_id) = str_of(item, "call_id") else {
        return Vec::new();
    };
    match str_of(item, "type") {
        Some("function_call") => {
            let name = str_of(item, "name").unwrap_or("tool");
            let arguments = item.get("arguments").unwrap_or(&Value::Null);
            let mut drafts = vec![draft(What::ToolStarted {
                id: call_id.to_owned(),
                name: name.to_owned(),
                summary: summary::tool(name, arguments),
                subagent: None,
            })];
            if name == "update_plan" {
                let parsed = match arguments {
                    Value::String(raw) => serde_json::from_str(raw).unwrap_or(Value::Null),
                    other => other.clone(),
                };
                drafts.push(draft(What::PlanSet {
                    source: "codex".to_owned(),
                    items: steps(parsed.get("plan"), &["step", "title"]),
                    note: str_of(&parsed, "explanation").map(summary::text),
                }));
            }
            drafts
        }
        Some("custom_tool_call") => {
            let name = str_of(item, "name").unwrap_or("tool");
            let input = item.get("input").unwrap_or(&Value::Null);
            let summary = match (name, input) {
                ("apply_patch", Value::String(patch)) => {
                    summary::tool(name, &serde_json::json!({ "input": patch }))
                }
                (_, Value::String(text)) => Some(summary::text(text)).filter(|s| !s.is_empty()),
                (_, other) => summary::tool(name, other),
            };
            vec![draft(What::ToolStarted {
                id: call_id.to_owned(),
                name: name.to_owned(),
                summary,
                subagent: None,
            })]
        }
        Some("local_shell_call") => vec![draft(What::ToolStarted {
            id: call_id.to_owned(),
            name: "shell".to_owned(),
            summary: item
                .get("action")
                .and_then(|action| summary::tool("shell", action)),
            subagent: None,
        })],
        Some("function_call_output" | "custom_tool_call_output" | "local_shell_call_output") => {
            let failed =
                exit_code(item.get("output").unwrap_or(&Value::Null)).is_some_and(|code| code != 0);
            vec![draft(What::ToolFinished {
                summary: None,
                id: call_id.to_owned(),
                name: String::new(),
                outcome: if failed { Outcome::Error } else { Outcome::Ok },
                duration_ms: None,
                error: failed.then(|| "exit code not 0".to_owned()),
                tokens: None,
            })]
        }
        _ => Vec::new(),
    }
}

fn exit_code(output: &Value) -> Option<i64> {
    fn in_text(text: &str) -> Option<i64> {
        let at = text.find("exit_code")?;
        let rest = text[at + "exit_code".len()..].trim_start_matches(['\\', '"', ':', ' ']);
        let digits: String = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        digits.parse().ok()
    }
    match output {
        Value::String(text) => in_text(text),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| str_of(part, "text"))
            .find_map(in_text),
        other => other
            .get("metadata")
            .and_then(|m| m.get("exit_code"))
            .and_then(Value::as_i64),
    }
}

#[cfg(test)]
mod tests;
