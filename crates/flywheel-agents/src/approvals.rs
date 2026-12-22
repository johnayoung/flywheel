use crate::adapter::{ApprovalDecision, ApprovalRequest, ApprovalResolver};
use crate::events::{AgentEvent, EventType};
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedApproval {
    pub decision: ApprovalDecision,
    pub resolution: &'static str,
}

pub async fn resolve_approval(
    resolver: &ApprovalResolver,
    timeout: Duration,
    approval: ApprovalRequest,
) -> ResolvedApproval {
    match tokio::time::timeout(timeout, resolver(approval)).await {
        Ok(decision) => ResolvedApproval {
            decision,
            resolution: "resolver",
        },
        Err(_) => ResolvedApproval {
            decision: ApprovalDecision::Deny {
                message: format!(
                    "approval resolver timed out after {}s; denied",
                    timeout.as_secs_f64()
                ),
                interrupt: false,
            },
            resolution: "timeout",
        },
    }
}

pub fn refuse_changed_input(
    agent: &str,
    tool_name: &str,
    tool_input: &Value,
    decision: ApprovalDecision,
) -> ApprovalDecision {
    match &decision {
        ApprovalDecision::Allow {
            updated_input: Some(updated),
        } if updated != tool_input => ApprovalDecision::Deny {
            message: format!("{agent} cannot run {tool_name} with a changed input; denied"),
            interrupt: false,
        },
        ApprovalDecision::Allow { .. } | ApprovalDecision::Deny { .. } => decision,
    }
}

pub fn requested_event(native_type: &str, approval: &ApprovalRequest) -> AgentEvent {
    AgentEvent::with_native(
        EventType::ApprovalRequested,
        native_type,
        json!({
            "request_id": approval.request_id,
            "tool_name": approval.tool_name,
            "tool_input": approval.tool_input,
            "tool_use_id": approval.tool_use_id,
            "detail": approval.detail,
        }),
    )
}

pub fn resolved_event(
    native_type: &str,
    request_id: &str,
    tool_name: &str,
    resolved: &ResolvedApproval,
) -> AgentEvent {
    let (behavior, message) = match &resolved.decision {
        ApprovalDecision::Allow { .. } => ("allow", Value::Null),
        ApprovalDecision::Deny { message, .. } => ("deny", Value::String(message.clone())),
    };
    AgentEvent::with_native(
        EventType::ApprovalResolved,
        native_type,
        json!({
            "request_id": request_id,
            "tool_name": tool_name,
            "behavior": behavior,
            "message": message,
            "resolution": resolved.resolution,
        }),
    )
}
