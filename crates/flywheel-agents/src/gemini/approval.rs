use super::AGENT_ID;
use super::session::{tool_input, tool_name};
use crate::adapter::{ApprovalDecision, ApprovalRequest};
use crate::approvals::refuse_changed_input;
use serde_json::{Map, Value, json};

pub const REQUEST_PERMISSION: &str = "session/request_permission";

pub fn approval_request(id: &Value, params: &Map<String, Value>) -> ApprovalRequest {
    let empty = Map::new();
    let call = params
        .get("toolCall")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    ApprovalRequest {
        request_id: id.as_str().map_or_else(|| id.to_string(), str::to_string),
        tool_name: tool_name(call).unwrap_or_else(|| "unknown".into()),
        tool_input: tool_input(call),
        tool_use_id: call
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_string),
        detail: json!({"kind": call.get("kind"), "options": params.get("options")}),
    }
}

fn option_of_kind<'a>(params: &'a Map<String, Value>, kind: &str) -> Option<&'a str> {
    params
        .get("options")?
        .as_array()?
        .iter()
        .find(|option| option.get("kind").and_then(Value::as_str) == Some(kind))?
        .get("optionId")?
        .as_str()
}

pub fn enforceable(
    decision: ApprovalDecision,
    approval: &ApprovalRequest,
    params: &Map<String, Value>,
) -> ApprovalDecision {
    let decision = refuse_changed_input(
        AGENT_ID,
        &approval.tool_name,
        &approval.tool_input,
        decision,
    );
    if matches!(decision, ApprovalDecision::Allow { .. })
        && option_of_kind(params, "allow_once").is_none()
    {
        return ApprovalDecision::Deny {
            message: "agy offered no way to allow this once; denied".into(),
            interrupt: false,
        };
    }
    decision
}

pub fn response(decision: &ApprovalDecision, params: &Map<String, Value>) -> Value {
    let kind = match decision {
        ApprovalDecision::Allow { .. } => "allow_once",
        ApprovalDecision::Deny { .. } => "reject_once",
    };
    match option_of_kind(params, kind) {
        Some(option) => json!({"outcome": {"outcome": "selected", "optionId": option}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}
