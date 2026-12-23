use crate::events::{AgentEvent, EventType};
use crate::models::StopReason;
use crate::pricing::{CostMeter, PriceFn};
use crate::usage::TokenCounts;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

pub const PERMISSION_DENIED: &str = "permission_denied";
pub const QUESTION_UNANSWERED: &str = "question_unanswered";
pub const EMPTY_RESPONSE: &str = "empty_response";
pub const MAX_TURNS: &str = "max_turns";

const ASK_QUESTION: &str = "ask_question";
const MCP_CALL: &str = "call_mcp_tool";
const PRESENTATION_ARGS: [&str; 3] = ["toolSummary", "toolAction", "WaitMsBeforeAsync"];
const NOTICE_PREFIX: &str = "\n\u{26a0} ";

pub type Params = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Voice {
    Text,
    Thought,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Message {
    voice: Voice,
    id: Option<String>,
    text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    Stopped {
        reason: StopReason,
        native: String,
        subtype: Option<&'static str>,
        message: Option<String>,
    },
    Failed(String),
}

#[derive(Debug, Default)]
pub struct SessionNormalizer {
    session_id: Option<String>,
    partial_messages: bool,
    max_responses: Option<u32>,
    message: Option<Message>,
    notice: Option<Message>,
    counted_message: Option<String>,
    seen_tools: HashSet<String>,
    running_tools: BTreeMap<String, String>,
    denied: Option<String>,
    spoke: bool,
    turn: TokenCounts,
    total: TokenCounts,
    responses: u32,
    over_limit: bool,
    context: Option<Value>,
    model: Option<String>,
    cost: CostMeter,
}

fn text<'a>(map: &'a Params, key: &str) -> Option<&'a str> {
    map.get(key).and_then(Value::as_str)
}

fn arguments(call: &Params) -> Option<&Params> {
    ["rawInput", "args"]
        .iter()
        .find_map(|key| call.get(*key).and_then(Value::as_object))
}

pub fn tool_name(call: &Params) -> Option<String> {
    let name = text(call, "name").or_else(|| text(call, "title"))?;
    if name == MCP_CALL
        && let Some(args) = arguments(call)
        && let (Some(server), Some(tool)) = (text(args, "ServerName"), text(args, "ToolName"))
    {
        return Some(format!("mcp:{server}.{tool}"));
    }
    Some(name.to_string())
}

pub fn tool_input(call: &Params) -> Value {
    let Some(args) = arguments(call) else {
        return json!({});
    };
    if text(call, "name") == Some(MCP_CALL)
        && let Some(Value::Object(input)) = args.get("Arguments")
    {
        return Value::Object(input.clone());
    }
    let kept = args
        .iter()
        .filter(|(key, _)| !PRESENTATION_ARGS.contains(&key.as_str()));
    Value::Object(kept.map(|(k, v)| (k.clone(), v.clone())).collect())
}

fn content_blocks(call: &Params) -> impl Iterator<Item = &Value> {
    call.get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn tool_output(call: &Params) -> Value {
    let raw = call.get("rawOutput");
    if let Some(output) = raw
        .and_then(|raw| raw.get("output").or(Some(raw)))
        .filter(|output| output.is_string())
    {
        return output.clone();
    }
    let texts: Vec<&str> = content_blocks(call)
        .filter_map(|block| block.pointer("/content/text").and_then(Value::as_str))
        .collect();
    if !texts.is_empty() {
        return json!(texts.join("\n"));
    }
    raw.filter(|raw| raw.as_object().is_none_or(|raw| !raw.is_empty()))
        .cloned()
        .unwrap_or(Value::Null)
}

fn changed_files(call: &Params) -> Vec<Value> {
    let diffs: Vec<Value> = content_blocks(call)
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("diff"))
        .map(|diff| {
            let existed = diff.get("oldText").is_some_and(|old| !old.is_null());
            json!({"path": diff.get("path"), "kind": if existed { "update" } else { "add" }})
        })
        .collect();
    if !diffs.is_empty() {
        return diffs;
    }
    call.get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|location| json!({"path": location.get("path"), "kind": "update"}))
        .collect()
}

pub fn turn_counts(raw: &Value) -> TokenCounts {
    let counts = TokenCounts::read(
        raw,
        [
            "inputTokens",
            "cachedReadTokens",
            "cachedWriteTokens",
            "outputTokens",
        ],
    );
    TokenCounts {
        input: counts
            .input
            .saturating_add(counts.cached)
            .saturating_add(counts.cache_write),
        ..counts
    }
}

fn raw(params: &Params, native: &str) -> AgentEvent {
    AgentEvent::with_native(
        EventType::Raw,
        native,
        json!({"data": {"method": "session/update", "params": params}}),
    )
}

impl SessionNormalizer {
    pub fn new(max_responses: Option<u32>, partial_messages: bool) -> Self {
        Self {
            max_responses,
            partial_messages,
            ..Self::default()
        }
    }

    pub fn with_prices(mut self, prices: Option<PriceFn>) -> Self {
        self.cost = CostMeter::new(prices);
        self
    }

    pub fn set_model(&mut self, model: Option<&str>) {
        self.model = model.map(str::to_string);
    }

    pub fn estimated_cost_usd(&self) -> Option<f64> {
        self.cost.estimate()
    }

    pub fn session_opened(&mut self, session_id: &str) {
        self.session_id = Some(session_id.to_string());
    }

    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    pub fn context(&self) -> Option<&Value> {
        self.context.as_ref()
    }

    pub fn over_limit(&self) -> bool {
        self.over_limit
    }

    pub fn responses(&self) -> u32 {
        self.responses
    }

    pub fn total(&self) -> TokenCounts {
        self.total
    }

    pub fn denied(&mut self, tool_name: &str) {
        self.denied = Some(tool_name.to_string());
    }

    pub fn update(&mut self, params: &Params) -> Vec<AgentEvent> {
        let Some(Value::Object(update)) = params.get("update") else {
            return vec![raw(params, "session/update")];
        };
        let kind = text(update, "sessionUpdate").unwrap_or("session/update");
        if text(params, "sessionId") != self.session_id.as_deref() {
            return vec![raw(params, kind)];
        }
        match kind {
            "agent_message_chunk" => self.chunk(Voice::Text, params, update, kind),
            "agent_thought_chunk" => self.chunk(Voice::Thought, params, update, kind),
            "tool_call" | "tool_call_update" => self.tool(params, update, kind),
            "usage_update" => self.usage(update, kind),
            "plan" => {
                let items: Vec<Value> = update
                    .get("entries")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|entry| {
                        let status = entry.get("status");
                        json!({
                            "text": entry.get("content"),
                            "completed": status.and_then(Value::as_str) == Some("completed"),
                            "status": status,
                        })
                    })
                    .collect();
                vec![AgentEvent::with_native(
                    EventType::PlanUpdated,
                    kind,
                    json!({"items": items}),
                )]
            }
            "current_mode_update" => vec![AgentEvent::with_native(
                EventType::ModeChanged,
                kind,
                json!({"mode": update.get("currentModeId")}),
            )],
            "available_commands_update" | "config_option_update" | "session_info_update" => {
                Vec::new()
            }
            _ => vec![raw(params, kind)],
        }
    }

    fn chunk(
        &mut self,
        voice: Voice,
        params: &Params,
        update: &Params,
        kind: &str,
    ) -> Vec<AgentEvent> {
        let Some(said) = update
            .get("content")
            .and_then(|content| content.get("text"))
            .and_then(Value::as_str)
        else {
            return vec![raw(params, kind)];
        };
        let id = text(update, "messageId").map(str::to_string);
        let is_notice =
            voice == Voice::Text && said.starts_with(NOTICE_PREFIX) && said.ends_with('\n');
        let mut events = Vec::new();
        if let Some(notice) = self.notice.take() {
            if notice.id == id && notice.voice == voice {
                self.append(notice, &mut events);
            } else {
                events.push(retry_warning(&notice, kind));
            }
        }
        let message = Message {
            voice,
            id,
            text: said.to_string(),
        };
        if is_notice {
            self.notice = Some(message);
            return events;
        }
        if message.id.is_some()
            && message.id != self.counted_message
            && self.max_responses.is_some_and(|max| self.responses >= max)
        {
            self.over_limit = true;
        }
        if self.partial_messages {
            let payload = match voice {
                Voice::Text => json!({"delta_type": "text_delta", "text": said}),
                Voice::Thought => json!({"delta_type": "thinking_delta", "thinking": said}),
            };
            events.push(AgentEvent::with_native(
                EventType::AssistantDelta,
                kind,
                payload,
            ));
        }
        self.append(message, &mut events);
        events
    }

    fn append(&mut self, message: Message, events: &mut Vec<AgentEvent>) {
        match &mut self.message {
            Some(open) if open.voice == message.voice && open.id == message.id => {
                open.text.push_str(&message.text);
            }
            _ => {
                events.extend(self.flush());
                self.message = Some(message);
            }
        }
    }

    fn flush(&mut self) -> Option<AgentEvent> {
        let message = self.message.take()?;
        if message.text.trim().is_empty() {
            return None;
        }
        Some(match message.voice {
            Voice::Text => {
                self.spoke = true;
                self.denied = None;
                let mut payload = json!({"text": message.text});
                if !self.running_tools.is_empty() {
                    payload["interim"] = json!(true);
                }
                AgentEvent::with_native(EventType::AssistantMessage, "agent_message_chunk", payload)
            }
            Voice::Thought => AgentEvent::with_native(
                EventType::Thought,
                "agent_thought_chunk",
                json!({"thinking": message.text}),
            ),
        })
    }

    fn tool(&mut self, params: &Params, call: &Params, kind: &str) -> Vec<AgentEvent> {
        let (Some(id), Some(name)) = (text(call, "toolCallId"), tool_name(call)) else {
            return vec![raw(params, kind)];
        };
        let mut events = Vec::new();
        if let Some(notice) = self.notice.take() {
            events.push(retry_warning(&notice, kind));
        }
        events.extend(self.flush());
        if self.seen_tools.insert(id.to_string()) {
            self.running_tools.insert(id.to_string(), name.clone());
            events.push(AgentEvent::with_native(
                EventType::ToolCallStarted,
                kind,
                json!({"tool_use_id": id, "tool_name": name, "tool_input": tool_input(call)}),
            ));
        }
        let failed = match text(call, "status") {
            Some("completed") => false,
            Some("failed") => true,
            _ => return events,
        };
        if self.running_tools.remove(id).is_none() {
            return events;
        }
        let exit_code = call
            .get("rawOutput")
            .and_then(|output| output.get("exit_code"))
            .and_then(Value::as_i64);
        let is_error = failed || exit_code.is_some_and(|code| code != 0);
        events.push(AgentEvent::with_native(
            EventType::ToolCallFinished,
            kind,
            json!({"tool_use_id": id, "is_error": is_error, "content": tool_output(call)}),
        ));
        if !is_error && text(call, "kind") == Some("edit") {
            events.extend(
                changed_files(call)
                    .into_iter()
                    .map(|file| AgentEvent::with_native(EventType::FileChanged, kind, file)),
            );
        }
        events
    }

    fn usage(&mut self, update: &Params, kind: &str) -> Vec<AgentEvent> {
        let used = update.get("used").and_then(Value::as_f64);
        let size = update.get("size").and_then(Value::as_f64);
        let percentage = match (used, size) {
            (Some(used), Some(size)) if size > 0.0 => Some(used / size * 100.0),
            _ => None,
        };
        self.context = Some(json!({
            "totalTokens": update.get("used"),
            "maxTokens": update.get("size"),
            "percentage": percentage,
        }));
        let Some(turn) = update
            .get("_meta")
            .and_then(|meta| meta.pointer("/antigravity/turnUsage"))
            .map(turn_counts)
            .filter(|turn| *turn != self.turn)
        else {
            return Vec::new();
        };
        let mut events = Vec::new();
        if let Some(notice) = self.notice.take() {
            self.append(notice, &mut events);
        }
        self.counted_message = self.message.as_ref().and_then(|open| open.id.clone());
        events.extend(self.flush());
        self.responses += 1;
        if self.max_responses.is_some_and(|max| self.responses > max) {
            self.over_limit = true;
        }
        let call = turn.minus(self.turn);
        self.turn = turn;
        self.cost.observe(self.model.as_deref(), call);
        events.push(AgentEvent::with_native(
            EventType::ContextUsage,
            kind,
            json!({"usage": call.usage()}),
        ));
        events
    }

    pub fn cut_off(&mut self) -> Vec<AgentEvent> {
        let mut events: Vec<AgentEvent> = self.flush().into_iter().collect();
        if let Some(notice) = self.notice.take() {
            events.push(AgentEvent::with_native(
                EventType::Error,
                "agent_message_chunk",
                json!({"message": notice_text(&notice)}),
            ));
        }
        events
    }

    pub fn prompt_answered(&mut self, answer: Option<&Value>) -> Vec<AgentEvent> {
        let reported = answer
            .and_then(|answer| answer.get("usage"))
            .filter(|usage| usage.is_object())
            .map(turn_counts);
        let used = reported.unwrap_or(self.turn);
        self.cost
            .observe(self.model.as_deref(), used.minus(self.turn));
        self.total = self.total.plus(used);
        self.turn = TokenCounts::default();
        self.flush().into_iter().collect()
    }

    pub fn ending(&mut self, stop_reason: &str) -> Ending {
        let stopped = |reason, subtype| Ending::Stopped {
            reason,
            native: stop_reason.to_string(),
            subtype,
            message: None,
        };
        let refused = |subtype: &'static str, message: String| Ending::Stopped {
            reason: StopReason::Error,
            native: subtype.to_string(),
            subtype: Some(subtype),
            message: Some(message),
        };
        match stop_reason {
            "cancelled" if self.over_limit => stopped(StopReason::MaxTurns, Some(MAX_TURNS)),
            "cancelled" => stopped(StopReason::Cancelled, None),
            "max_tokens" => stopped(StopReason::MaxTokens, None),
            "max_turn_requests" => stopped(StopReason::MaxTurns, None),
            "end_turn" => {
                if let Some(notice) = self.notice.take() {
                    return Ending::Failed(notice_text(&notice));
                }
                if let Some(tool) = self.denied.take() {
                    return refused(
                        PERMISSION_DENIED,
                        format!("agy ended the turn because {tool} was not permitted"),
                    );
                }
                if self.running_tools.values().any(|name| name == ASK_QUESTION) {
                    return refused(
                        QUESTION_UNANSWERED,
                        "agy ended the turn to ask a question; nobody is there to answer".into(),
                    );
                }
                if !self.spoke {
                    return refused(
                        EMPTY_RESPONSE,
                        "agy ended the turn without any response".into(),
                    );
                }
                stopped(StopReason::Completed, None)
            }
            _ => stopped(StopReason::Error, None),
        }
    }
}

fn notice_text(notice: &Message) -> String {
    notice
        .text
        .trim()
        .trim_start_matches('\u{26a0}')
        .trim()
        .to_string()
}

fn retry_warning(notice: &Message, kind: &str) -> AgentEvent {
    AgentEvent::with_native(
        EventType::Warning,
        kind,
        json!({"message": notice_text(notice)}),
    )
}
