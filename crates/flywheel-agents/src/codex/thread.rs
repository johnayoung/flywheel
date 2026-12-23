use crate::codex::faults::{RateLimits, error_info_name, error_status, is_usage_limit};
use crate::codex::items::{ItemNormalizer, ItemPhase, exec_shaped_item};
use crate::events::{AgentEvent, EventType};
use crate::models::StopReason;
use crate::pricing::{CostMeter, PriceFn};
use crate::usage::TokenCounts;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub const MAX_TURNS_SUBTYPE: &str = "max_turns";

pub type Params = Map<String, Value>;

#[derive(Debug, Clone, Copy, Default)]
struct ThreadUsage {
    baseline: TokenCounts,
    total: TokenCounts,
}

#[derive(Debug, Default)]
pub struct ThreadNormalizer {
    thread_id: Option<String>,
    turn_id: Option<String>,
    items: ItemNormalizer,
    limits: RateLimits,
    usage: BTreeMap<String, ThreadUsage>,
    context: Option<Value>,
    responses: u32,
    max_responses: Option<u32>,
    over_limit: bool,
    partial_messages: bool,
    limit_reported: bool,
    reported_error: Option<String>,
    models: BTreeMap<String, String>,
    cost: CostMeter,
}

#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub events: Vec<AgentEvent>,
    pub finished: bool,
}

impl Outcome {
    fn events(events: Vec<AgentEvent>) -> Self {
        Self {
            events,
            finished: false,
        }
    }
}

fn text(params: &Params, key: &str) -> Option<String> {
    params.get(key).and_then(Value::as_str).map(str::to_string)
}

fn raw(method: &str, params: &Params) -> Outcome {
    Outcome::events(vec![AgentEvent::with_native(
        EventType::Raw,
        method,
        json!({"data": {"method": method, "params": params}}),
    )])
}

fn one(kind: EventType, method: &str, payload: Value) -> Outcome {
    Outcome::events(vec![AgentEvent::with_native(kind, method, payload)])
}

impl ThreadNormalizer {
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

    pub fn estimated_cost_usd(&self) -> Option<f64> {
        self.cost.estimate()
    }

    pub fn model_changed(&mut self, model: &str) {
        if let Some(thread) = self.thread_id.clone() {
            self.models.insert(thread, model.to_string());
        }
    }

    pub fn thread_opened(&mut self, thread_id: &str, model: Option<&str>) {
        self.limits.set_model(model);
        self.thread_id = Some(thread_id.to_string());
        if let Some(model) = model {
            self.model_changed(model);
        }
    }

    pub fn turn_opened(&mut self, turn_id: &str) {
        self.turn_id = Some(turn_id.to_string());
    }

    pub fn thread_id(&self) -> Option<&str> {
        self.thread_id.as_deref()
    }

    pub fn turn_id(&self) -> Option<&str> {
        self.turn_id.as_deref()
    }

    pub fn context(&self) -> Option<&Value> {
        self.context.as_ref()
    }

    pub fn over_limit(&self) -> bool {
        self.over_limit
    }

    pub fn remember_limits(&mut self, snapshot: &Value) {
        self.limits.remember(snapshot);
    }

    pub fn rate_limits(&mut self, snapshot: &Value, native_type: &str) -> Vec<AgentEvent> {
        self.limits
            .observe(snapshot, native_type)
            .into_iter()
            .collect()
    }

    pub fn needs_limit_reset(&self, method: &str, params: &Params) -> bool {
        let thread = params.get("threadId").and_then(Value::as_str);
        if self.limit_reported || (thread.is_some() && thread != self.thread_id.as_deref()) {
            return false;
        }
        let error = match method {
            "error" if params.get("willRetry").and_then(Value::as_bool) != Some(true) => {
                params.get("error")
            }
            "turn/completed" => params.get("turn").and_then(|turn| turn.get("error")),
            _ => None,
        };
        let Some(error) = error else {
            return false;
        };
        let info = error.get("codexErrorInfo").unwrap_or(&Value::Null);
        error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|message| {
                is_usage_limit(info, message) && !self.limits.knows_reset(message)
            })
    }

    pub fn notification(&mut self, method: &str, params: &Params) -> Outcome {
        let thread = params.get("threadId").and_then(Value::as_str);
        if method == "thread/tokenUsage/updated" {
            return self.token_usage(method, params);
        }
        if thread.is_some() && thread != self.thread_id.as_deref() {
            return raw(method, params);
        }
        match method {
            "thread/started" => {
                let started = params.get("thread").unwrap_or(&Value::Null);
                let named = |key: &str| started.get(key).and_then(Value::as_str);
                if let (Some(id), Some(model)) = (named("id"), named("model")) {
                    self.models.insert(id.to_string(), model.to_string());
                }
                Outcome::default()
            }
            "turn/started" => {
                if let Some(id) = params
                    .get("turn")
                    .and_then(|turn| turn.get("id"))
                    .and_then(Value::as_str)
                {
                    self.turn_opened(id);
                }
                Outcome::default()
            }
            "turn/completed" => self.turn_completed(method, params),
            "item/started" => self.item(method, params, ItemPhase::Started),
            "item/completed" => self.item(method, params, ItemPhase::Completed),
            "turn/plan/updated" => {
                let steps = params.get("plan").and_then(Value::as_array);
                let items: Vec<Value> = steps
                    .into_iter()
                    .flatten()
                    .map(|step| {
                        json!({
                            "text": step.get("step"),
                            "completed": step.get("status").and_then(Value::as_str) == Some("completed"),
                            "status": step.get("status"),
                        })
                    })
                    .collect();
                one(EventType::PlanUpdated, method, json!({"items": items}))
            }
            "account/rateLimits/updated" => {
                let snapshot = params.get("rateLimits").cloned().unwrap_or(Value::Null);
                Outcome::events(self.rate_limits(&snapshot, method))
            }
            "error" => self.error(method, params),
            "warning" | "guardianWarning" => one(
                EventType::Warning,
                method,
                json!({"message": params.get("message")}),
            ),
            "configWarning" | "deprecationNotice" => one(
                EventType::Warning,
                method,
                json!({"message": params.get("summary"), "details": params.get("details")}),
            ),
            "model/rerouted" => {
                if let Some(model) = text(params, "toModel") {
                    self.model_changed(&model);
                }
                one(
                    EventType::Warning,
                    method,
                    json!({
                        "message": format!(
                            "codex rerouted the turn from {} to {}",
                            text(params, "fromModel").unwrap_or_default(),
                            text(params, "toModel").unwrap_or_default()
                        ),
                        "reason": params.get("reason"),
                    }),
                )
            }
            "mcpServer/startupStatus/updated"
                if params.get("status").and_then(Value::as_str) == Some("failed") =>
            {
                one(
                    EventType::Warning,
                    method,
                    json!({
                        "message": format!(
                            "MCP server {} failed to start",
                            text(params, "name").unwrap_or_default()
                        ),
                        "details": params.get("error"),
                    }),
                )
            }
            "item/agentMessage/delta" | "item/plan/delta" if self.partial_messages => one(
                EventType::AssistantDelta,
                method,
                json!({"delta_type": "text_delta", "text": params.get("delta")}),
            ),
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta"
                if self.partial_messages =>
            {
                one(
                    EventType::AssistantDelta,
                    method,
                    json!({"delta_type": "thinking_delta", "thinking": params.get("delta")}),
                )
            }
            _ => raw(method, params),
        }
    }

    fn item(&mut self, method: &str, params: &Params, phase: ItemPhase) -> Outcome {
        let Some(Value::Object(item)) = params.get("item") else {
            return raw(method, params);
        };
        let kind = item.get("type").and_then(Value::as_str).unwrap_or_default();
        if phase == ItemPhase::Started
            && matches!(kind, "agentMessage" | "reasoning" | "plan")
            && self.max_responses.is_some_and(|max| self.responses >= max)
        {
            self.over_limit = true;
        }
        let completed = phase == ItemPhase::Completed;
        match kind {
            "userMessage" | "plan" if !completed => Outcome::default(),
            "userMessage" => {
                let parts = item.get("content").and_then(Value::as_array);
                let texts: Vec<&str> = parts
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect();
                one(
                    EventType::UserMessage,
                    method,
                    json!({"text": texts.join("\n")}),
                )
            }
            "plan" => one(
                EventType::AssistantMessage,
                method,
                json!({"text": item.get("text")}),
            ),
            _ => exec_shaped_item(item)
                .and_then(|shaped| self.items.item(&shaped, phase, method))
                .map_or_else(|| raw(method, params), Outcome::events),
        }
    }

    fn token_usage(&mut self, method: &str, params: &Params) -> Outcome {
        let (Some(thread), Some(usage)) = (text(params, "threadId"), params.get("tokenUsage"))
        else {
            return raw(method, params);
        };
        let counts =
            |key: &str| TokenCounts::from_app_server(usage.get(key).unwrap_or(&Value::Null));
        let (total, last) = (counts("total"), counts("last"));
        let own = self.thread_id.as_deref() == Some(thread.as_str());
        let replayed = self.turn_id.is_none() || (own && self.turn_id != text(params, "turnId"));
        let entry = self
            .usage
            .entry(thread.clone())
            .or_insert_with(|| ThreadUsage {
                baseline: total.minus(last),
                total: total.minus(last),
            });
        let spent = total.minus(entry.total);
        entry.total = total;
        if replayed {
            entry.baseline = total;
            return Outcome::default();
        }
        let model = self
            .models
            .get(&thread)
            .or_else(|| self.models.get(self.thread_id.as_ref()?));
        self.cost.observe(model.map(String::as_str), spent);
        if !own {
            return raw(method, params);
        }
        self.responses += 1;
        if self.max_responses.is_some_and(|max| self.responses > max) {
            self.over_limit = true;
        }
        let tokens = usage.pointer("/last/totalTokens").cloned();
        let window = usage.get("modelContextWindow").cloned();
        let percentage = match (
            tokens.as_ref().and_then(Value::as_f64),
            window.as_ref().and_then(Value::as_f64),
        ) {
            (Some(tokens), Some(window)) if window > 0.0 => Some(tokens / window * 100.0),
            _ => None,
        };
        self.context = Some(json!({
            "totalTokens": tokens,
            "maxTokens": window,
            "percentage": percentage,
        }));
        one(
            EventType::ContextUsage,
            method,
            json!({"usage": last.usage()}),
        )
    }

    fn error(&mut self, method: &str, params: &Params) -> Outcome {
        let error = params.get("error").cloned().unwrap_or(Value::Null);
        let info = error.get("codexErrorInfo").cloned().unwrap_or(Value::Null);
        let retrying = params.get("willRetry").and_then(Value::as_bool) == Some(true);
        let kind = if retrying {
            EventType::Warning
        } else {
            EventType::Error
        };
        let mut events = vec![AgentEvent::with_native(
            kind,
            method,
            json!({
                "message": error.get("message"),
                "details": error.get("additionalDetails"),
                "error": info,
                "will_retry": retrying,
            }),
        )];
        if !retrying {
            self.reported_error = error
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string);
            events.extend(self.usage_rejection(method, &error));
        }
        Outcome::events(events)
    }

    fn usage_rejection(&mut self, method: &str, error: &Value) -> Option<AgentEvent> {
        let info = error.get("codexErrorInfo").unwrap_or(&Value::Null);
        let message = error.get("message").and_then(Value::as_str)?;
        if self.limit_reported || !is_usage_limit(info, message) {
            return None;
        }
        self.limit_reported = true;
        Some(self.limits.rejected(method, message))
    }

    fn turn_completed(&mut self, method: &str, params: &Params) -> Outcome {
        let turn = params.get("turn").cloned().unwrap_or(Value::Null);
        let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
        let error = turn.get("error").cloned().unwrap_or(Value::Null);
        let info = error.get("codexErrorInfo").cloned().unwrap_or(Value::Null);
        let message = error.get("message").and_then(Value::as_str);
        let info_name = error_info_name(&info);
        let (stop, native, subtype) = match status {
            "completed" => (StopReason::Completed, "turn.completed", None),
            "interrupted" if self.over_limit => (
                StopReason::MaxTurns,
                "turn.interrupted",
                Some(MAX_TURNS_SUBTYPE),
            ),
            "interrupted" => (StopReason::Cancelled, "turn.interrupted", None),
            "failed" if info_name == Some("contextWindowExceeded") => {
                (StopReason::MaxTokens, "turn.failed", info_name)
            }
            _ => (StopReason::Error, "turn.failed", info_name),
        };
        let used = self
            .usage
            .values()
            .map(|usage| usage.total.minus(usage.baseline))
            .fold(TokenCounts::default(), TokenCounts::plus);
        let mut payload = json!({
            "normalized_stop": stop.as_str(),
            "stop_reason": native,
            "subtype": subtype,
            "is_error": stop != StopReason::Completed,
            "num_turns": self.responses,
            "total_cost_usd": Value::Null,
            "result_text": Value::Null,
            "session_id": self.thread_id,
        });
        if used != TokenCounts::default() {
            payload["usage"] = json!(used.usage());
        }
        let mut events = Vec::new();
        if let Some(message) = message {
            payload["error_message"] = json!(message);
            if let Some(status) = error_status(&info, message) {
                payload["api_error_status"] = json!(status);
            }
            if stop != StopReason::Completed && self.reported_error.as_deref() != Some(message) {
                events.push(AgentEvent::with_native(
                    EventType::Error,
                    method,
                    json!({"message": message, "error": info}),
                ));
            }
            events.extend(self.usage_rejection(method, &error));
        }
        events.push(AgentEvent::with_native(
            EventType::SessionFinished,
            method,
            payload,
        ));
        Outcome {
            events,
            finished: true,
        }
    }
}
