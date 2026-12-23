use super::event::{AskKind, Draft, HoldKind, ItemStatus, Outcome, PlanStep, WaitReason, What};
use super::summary;
use serde_json::Value;

pub const EXTRA_HOOKS: &[&str] = &[
    "SubagentStart",
    "SubagentStop",
    "PermissionDenied",
    "PreCompact",
    "PostCompact",
    "TaskCreated",
    "TaskCompleted",
];

pub const STATUS_LINE_EVENT: &str = "statusline";

pub const PROGRESS_TOOL: &str = "mcp__flywheel__report_progress";

pub const ASK_TOOL: &str = "mcp__flywheel__ask_operator";

pub const HANDOFF_TOOL: &str = "mcp__flywheel__handoff";

pub const LIST_TOOL: &str = "mcp__flywheel__list_sessions";

pub const MESSAGE_TOOL: &str = "mcp__flywheel__message_session";

pub const START_TOOL: &str = "mcp__flywheel__start_session";

pub const STATUS_TOOL: &str = "mcp__flywheel__session_status";

pub const END_TOOL: &str = "mcp__flywheel__end_session";

pub const REPLACE_TOOL: &str = "mcp__flywheel__replace_session";

pub const QUEUED_TOOL: &str = "mcp__flywheel__queued_messages";

pub const CANCEL_TOOL: &str = "mcp__flywheel__cancel_message";

pub const GIVE_TOOL: &str = "mcp__flywheel__give_session";

const ASK_OPTIONS: usize = 8;

fn str_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn owned(value: &Value, key: &str) -> Option<String> {
    str_of(value, key).map(str::to_owned)
}

pub fn steps(items: Option<&Value>, titles: &[&str]) -> Vec<PlanStep> {
    items
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let title = match item {
                        Value::String(title) => title.as_str(),
                        other => titles.iter().find_map(|key| str_of(other, key))?,
                    };
                    let title = summary::text(title);
                    (!title.is_empty()).then(|| PlanStep {
                        title,
                        status: str_of(item, "status")
                            .map(ItemStatus::parse)
                            .unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn hook_of(harness: &str, event: &str, payload: &Value, ts: i64) -> Vec<Draft> {
    let mut drafts = hook(event, payload, ts);
    for draft in &mut drafts {
        if let What::SessionStarted { harness: by, .. } = &mut draft.what {
            harness.clone_into(by);
        }
    }
    drafts
}

pub fn hook(event: &str, payload: &Value, ts: i64) -> Vec<Draft> {
    let agent = owned(payload, "agent_id");
    let draft = |what: What| Draft::new(ts, what).by(agent.clone());
    let main = |what: What| Draft::new(ts, what);
    let tool_name = str_of(payload, "tool_name").unwrap_or("tool");
    let input = payload.get("tool_input").unwrap_or(&Value::Null);
    let call_id = || owned(payload, "tool_use_id").unwrap_or_else(|| format!("{tool_name}?"));
    match event {
        "SessionStart" => vec![main(What::SessionStarted {
            harness: "claude".to_owned(),
            conversation: owned(payload, "session_id"),
            model: owned(payload, "model"),
            label: None,
            dir: None,
            links: None,
            source: owned(payload, "source"),
        })],
        "SessionEnd" => vec![main(What::SessionFinished {
            reason: owned(payload, "reason"),
            by: None,
        })],
        "UserPromptSubmit" => {
            let prompt = str_of(payload, "prompt").unwrap_or_default();
            let mut drafts = vec![main(What::TurnStarted {
                title: prompt_title(prompt),
                relayed: false,
                from: None,
                fyi: false,
            })];
            drafts.extend(background_ends(prompt).into_iter().map(|(task, status)| {
                main(What::BackgroundFinished {
                    task,
                    status,
                    queued: false,
                })
            }));
            drafts
        }
        "Stop" => vec![main(What::TurnFinished {
            ending: str_of(payload, "last_assistant_message").and_then(summary::ending),
            quiet_for: None,
        })],
        "StopFailure" => {
            let error = owned(payload, "error").unwrap_or_else(|| "error".to_owned());
            let detail = str_of(payload, "error_details").map(summary::text);
            let mut drafts = Vec::new();
            if error == "rate_limit" {
                drafts.push(main(What::RateLimited {
                    detail: detail.clone(),
                }));
            }
            drafts.push(main(What::TurnFailed { error, detail }));
            drafts
        }
        "PreToolUse" => {
            let mut drafts = vec![draft(What::ToolStarted {
                id: call_id(),
                name: tool_name.to_owned(),
                summary: summary::tool(tool_name, input),
                subagent: owned(input, "subagent_type"),
            })];
            drafts.extend(declared(tool_name, input).map(draft));
            drafts
        }
        "PostToolUse" => {
            let mut drafts = vec![draft(What::ToolFinished {
                summary: None,
                id: call_id(),
                name: tool_name.to_owned(),
                outcome: Outcome::Ok,
                duration_ms: payload.get("duration_ms").and_then(Value::as_u64),
                error: None,
                tokens: payload
                    .get("tool_response")
                    .and_then(|r| r.get("totalTokens"))
                    .and_then(Value::as_u64),
            })];
            let response = payload.get("tool_response").unwrap_or(&Value::Null);
            if let Some(started) = background_started(tool_name, input, response) {
                drafts.push(draft(started));
            }
            if tool_name == "TaskStop"
                && let Some(id) = owned(input, "task_id")
            {
                drafts.push(main(What::BackgroundFinished {
                    task: id.clone(),
                    status: "stopped".to_owned(),
                    queued: false,
                }));
                drafts.push(main(What::SubagentFinished { id, stopped: true }));
            }
            if tool_name == "KillShell"
                && let Some(task) = owned(input, "shell_id")
            {
                drafts.push(main(What::BackgroundFinished {
                    task,
                    status: "stopped".to_owned(),
                    queued: false,
                }));
            }
            drafts
        }
        "PostToolUseFailure" => {
            let interrupted = payload.get("is_interrupt").and_then(Value::as_bool) == Some(true);
            vec![draft(What::ToolFinished {
                summary: None,
                id: call_id(),
                name: tool_name.to_owned(),
                outcome: if interrupted {
                    Outcome::Interrupted
                } else {
                    Outcome::Error
                },
                duration_ms: payload.get("duration_ms").and_then(Value::as_u64),
                error: str_of(payload, "error").map(summary::text),
                tokens: None,
            })]
        }
        "PermissionDenied" => vec![draft(What::ToolFinished {
            summary: None,
            id: call_id(),
            name: tool_name.to_owned(),
            outcome: Outcome::Denied,
            duration_ms: None,
            error: str_of(payload, "reason").map(summary::text),
            tokens: None,
        })],
        "PermissionRequest" => vec![draft(What::WaitStarted {
            reason: if tool_name == "AskUserQuestion" {
                WaitReason::Question
            } else {
                WaitReason::Permission
            },
            tool: Some(tool_name.to_owned()),
        })],
        "Notification" => match str_of(payload, "notification_type") {
            Some("permission_prompt") => vec![draft(What::WaitStarted {
                reason: WaitReason::Permission,
                tool: None,
            })],
            Some("elicitation_dialog" | "elicitation_url_dialog" | "agent_needs_input") => {
                vec![draft(What::WaitStarted {
                    reason: WaitReason::Question,
                    tool: None,
                })]
            }
            _ => Vec::new(),
        },
        "SubagentStart" => agent
            .clone()
            .map(|id| {
                main(What::SubagentStarted {
                    id,
                    kind: owned(payload, "agent_type"),
                })
            })
            .into_iter()
            .collect(),
        "SubagentStop" => agent
            .clone()
            .map(|id| main(What::SubagentFinished { id, stopped: false }))
            .into_iter()
            .collect(),
        "PreCompact" | "PostCompact" => vec![main(What::Compact {
            phase: if event == "PreCompact" { "pre" } else { "post" }.to_owned(),
            trigger: owned(payload, "trigger"),
        })],
        "TaskCreated" | "TaskCompleted" => owned(payload, "task_id")
            .map(|id| {
                draft(What::PlanItem {
                    source: "task".to_owned(),
                    id,
                    title: str_of(payload, "task_subject").map(summary::text),
                    status: Some(if event == "TaskCompleted" {
                        ItemStatus::Done
                    } else {
                        ItemStatus::Pending
                    }),
                })
            })
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

fn background_started(tool: &str, input: &Value, response: &Value) -> Option<What> {
    let (task, timeout_ms) = match owned(response, "backgroundTaskId") {
        Some(task) => (task, None),
        None if tool == "Monitor" => (
            owned(response, "taskId")?,
            response
                .get("timeoutMs")
                .and_then(Value::as_u64)
                .filter(|_| response.get("persistent").and_then(Value::as_bool) != Some(true)),
        ),
        None => return None,
    };
    Some(What::BackgroundStarted {
        task,
        tool: tool.to_owned(),
        summary: summary::tool(tool, input),
        timeout_ms,
    })
}

const BACKGROUND_ENDS: &[&str] = &["completed", "failed", "killed", "stopped"];

pub fn background_ends(text: &str) -> Vec<(String, String)> {
    let tag = |block: &str, name: &str| {
        let open = format!("<{name}>");
        let close = format!("</{name}>");
        let from = block.find(&open)? + open.len();
        let to = block[from..].find(&close)? + from;
        Some(block[from..to].trim().to_owned()).filter(|v| !v.is_empty())
    };
    text.split("<task-notification>")
        .skip(1)
        .filter_map(|block| {
            let block = block.split("</task-notification>").next()?;
            let status = tag(block, "status")?;
            BACKGROUND_ENDS
                .contains(&status.as_str())
                .then_some((tag(block, "task-id")?, status))
        })
        .collect()
}

pub fn queued_background_ends(line: &Value, now: i64) -> Vec<Draft> {
    if str_of(line, "type") != Some("queue-operation")
        || str_of(line, "operation") != Some("enqueue")
    {
        return Vec::new();
    }
    let ts = str_of(line, "timestamp")
        .and_then(super::ms_of)
        .unwrap_or(now);
    background_ends(str_of(line, "content").unwrap_or_default())
        .into_iter()
        .map(|(task, status)| {
            Draft::new(
                ts,
                What::BackgroundFinished {
                    task,
                    status,
                    queued: true,
                },
            )
        })
        .collect()
}

fn prompt_title(prompt: &str) -> String {
    let prompt = prompt.trim_start();
    if prompt.starts_with("<task-notification>") {
        return "(a background task finished)".to_owned();
    }
    summary::text(prompt)
}

fn declared(tool: &str, input: &Value) -> Option<What> {
    match tool {
        ASK_TOOL if super::ask::ask_problem(input).is_some() => None,
        ASK_TOOL => Some(What::Asked {
            kind: AskKind::parse(str_of(input, "kind").unwrap_or("answer")),
            text: summary::capped(
                str_of(input, "text").or_else(|| str_of(input, "question"))?,
                summary::ASK_TEXT_CAP,
            ),
            command: str_of(input, "command").and_then(summary::ending),
            options: input
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(Value::as_str)
                        .map(summary::text)
                        .filter(|o| !o.is_empty())
                        .take(ASK_OPTIONS)
                        .collect()
                })
                .unwrap_or_default(),
            questions: super::ask::questions(input),
            prompt: None,
            hold: str_of(input, "hold").and_then(HoldKind::parse),
            cause: str_of(input, "cause")
                .map(summary::text)
                .filter(|c| !c.is_empty()),
            recommendation: str_of(input, "recommendation")
                .map(|r| summary::capped(r, summary::ASK_TEXT_CAP))
                .filter(|r| !r.is_empty()),
            context: str_of(input, "context").and_then(|c| summary::block(c, summary::CONTEXT_CAP)),
            about: str_of(input, "about")
                .map(summary::text)
                .filter(|a| !a.is_empty()),
            dialog: false,
            live: false,
        }),
        "TodoWrite" => Some(What::PlanSet {
            source: "todo".to_owned(),
            items: steps(input.get("todos"), &["content", "title"]),
            note: None,
        }),
        PROGRESS_TOOL => Some(What::PlanSet {
            source: "declared".to_owned(),
            items: steps(input.get("items"), &["title", "content", "step"]),
            note: str_of(input, "note").map(summary::text),
        }),
        "TaskUpdate" => Some(What::PlanItem {
            source: "task".to_owned(),
            id: owned(input, "taskId")?,
            title: str_of(input, "subject").map(summary::text),
            status: str_of(input, "status").map(ItemStatus::parse),
        }),
        _ => None,
    }
}

pub fn status_line(payload: &Value, ts: i64) -> Vec<Draft> {
    let mut drafts = Vec::new();
    let num = |value: &Value, key: &str| value.get(key).and_then(Value::as_f64);
    if let Some(model) = payload.get("model").and_then(|m| owned(m, "id")) {
        drafts.push(Draft::new(
            ts,
            What::SessionStarted {
                harness: "claude".to_owned(),
                conversation: owned(payload, "session_id"),
                model: Some(model),
                label: None,
                dir: None,
                links: None,
                source: None,
            },
        ));
    }
    let window = payload.get("context_window").unwrap_or(&Value::Null);
    if let (Some(pct), Some(size)) = (
        num(window, "used_percentage"),
        num(window, "context_window_size").filter(|s| *s > 0.0),
    ) {
        drafts.push(Draft::new(
            ts,
            What::ContextUsage {
                used: (pct.clamp(0.0, 100.0) / 100.0 * size).round() as u64,
                window: size as u64,
                exact: true,
            },
        ));
    }
    let cost = payload
        .get("cost")
        .and_then(|c| num(c, "total_cost_usd"))
        .filter(|c| c.is_finite() && *c >= 0.0);
    let input = num(window, "total_input_tokens");
    let output = num(window, "total_output_tokens");
    let any = [cost, input, output]
        .iter()
        .any(|n| n.is_some_and(|n| n > 0.0));
    if any {
        drafts.push(Draft::new(
            ts,
            What::Usage {
                input: input.unwrap_or(0.0) as u64,
                output: output.unwrap_or(0.0) as u64,
                cache_read: 0,
                cache_write: 0,
                cost_usd: cost,
            },
        ));
    }
    if let Some(Value::Object(limits)) = payload.get("rate_limits") {
        for (name, reading) in limits {
            let Some(used_pct) = num(reading, "used_percentage").filter(|p| p.is_finite()) else {
                continue;
            };
            drafts.push(Draft::new(
                ts,
                What::RateLimit {
                    window: summary::text(name),
                    used_pct,
                    resets_at: reading.get("resets_at").and_then(Value::as_i64),
                },
            ));
        }
    }
    drafts
}

pub fn default_line(payload: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(name) = payload
        .get("model")
        .and_then(|m| str_of(m, "display_name").or_else(|| str_of(m, "id")))
    {
        parts.push(name.to_owned());
    }
    if let Some(pct) = payload
        .get("context_window")
        .and_then(|w| w.get("used_percentage"))
        .and_then(Value::as_f64)
    {
        parts.push(format!("ctx {pct:.0}%"));
    }
    if let Some(cost) = payload
        .get("cost")
        .and_then(|c| c.get("total_cost_usd"))
        .and_then(Value::as_f64)
    {
        parts.push(format!("${cost:.2}"));
    }
    parts.join(" \u{b7} ")
}
