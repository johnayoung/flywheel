use crate::config::AgentConfiguration;
use crate::errors::AgentError;
use crate::events::{AgentEvent, EventType};
use serde_json::{Value, json};

pub fn is_unset(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Bool(true) | Value::Number(_) => false,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
    }
}

pub fn refuse(agent: &str, key: &str, why: &str) -> AgentError {
    AgentError::UnsupportedCapability(format!("{agent} cannot honour {key}: {why}"))
}

pub fn non_empty(cfg: &AgentConfiguration, key: &str) -> Option<String> {
    cfg.option_str(key)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub fn warning_events(warnings: &[String]) -> Vec<AgentEvent> {
    warnings
        .iter()
        .map(|message| {
            AgentEvent::with_native(
                EventType::Warning,
                "adapter.options",
                json!({"message": message}),
            )
        })
        .collect()
}
