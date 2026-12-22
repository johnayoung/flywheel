use crate::adapter::{ApprovalDecision, ApprovalRequest};
use serde_json::{Map, Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    Command,
    FileChange,
    Permissions,
    Elicitation,
}

impl ApprovalKind {
    pub fn of(method: &str) -> Option<Self> {
        Some(match method {
            "item/commandExecution/requestApproval" => ApprovalKind::Command,
            "item/fileChange/requestApproval" => ApprovalKind::FileChange,
            "item/permissions/requestApproval" => ApprovalKind::Permissions,
            "mcpServer/elicitation/request" => ApprovalKind::Elicitation,
            _ => return None,
        })
    }

    pub const fn tool_name(self) -> &'static str {
        match self {
            ApprovalKind::Command => "command_execution",
            ApprovalKind::FileChange => "file_change",
            ApprovalKind::Permissions => "request_permissions",
            ApprovalKind::Elicitation => "mcp_elicitation",
        }
    }

    const fn input_keys(self) -> &'static [&'static str] {
        match self {
            ApprovalKind::Command => &["command", "cwd", "reason"],
            ApprovalKind::FileChange => &["reason", "grantRoot"],
            ApprovalKind::Permissions => &["permissions", "cwd", "reason"],
            ApprovalKind::Elicitation => &["serverName", "message", "mode", "url"],
        }
    }

    pub fn request(self, id: &Value, params: &Map<String, Value>) -> ApprovalRequest {
        let input: Map<String, Value> = self
            .input_keys()
            .iter()
            .filter_map(|key| {
                let value = params.get(*key).filter(|value| !value.is_null())?;
                Some(((*key).to_string(), value.clone()))
            })
            .collect();
        ApprovalRequest {
            request_id: id.as_str().map_or_else(|| id.to_string(), str::to_string),
            tool_name: self.tool_name().into(),
            tool_input: Value::Object(input),
            tool_use_id: params
                .get("itemId")
                .and_then(Value::as_str)
                .map(str::to_string),
            detail: Value::Object(params.clone()),
        }
    }

    pub fn enforceable(self, decision: ApprovalDecision, tool_input: &Value) -> ApprovalDecision {
        match &decision {
            ApprovalDecision::Allow {
                updated_input: Some(updated),
            } if self != ApprovalKind::Elicitation && updated != tool_input => {
                ApprovalDecision::Deny {
                    message: format!(
                        "codex cannot run {} with a changed input; denied",
                        self.tool_name()
                    ),
                    interrupt: false,
                }
            }
            ApprovalDecision::Allow { .. } | ApprovalDecision::Deny { .. } => decision,
        }
    }

    pub fn response(self, decision: &ApprovalDecision, params: &Map<String, Value>) -> Value {
        match (self, decision) {
            (ApprovalKind::Command | ApprovalKind::FileChange, ApprovalDecision::Allow { .. }) => {
                json!({"decision": "accept"})
            }
            (
                ApprovalKind::Command | ApprovalKind::FileChange,
                ApprovalDecision::Deny { interrupt, .. },
            ) => json!({"decision": if *interrupt { "cancel" } else { "decline" }}),
            (ApprovalKind::Permissions, ApprovalDecision::Allow { .. }) => {
                let granted: Map<String, Value> = params
                    .get("permissions")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                    .filter(|(_, value)| !value.is_null())
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                json!({"permissions": granted, "scope": "turn"})
            }
            (ApprovalKind::Permissions, ApprovalDecision::Deny { .. }) => {
                json!({"permissions": {}, "scope": "turn"})
            }
            (ApprovalKind::Elicitation, ApprovalDecision::Allow { updated_input }) => {
                let content = updated_input.clone().unwrap_or_else(|| json!({}));
                json!({"action": "accept", "content": content, "_meta": null})
            }
            (ApprovalKind::Elicitation, ApprovalDecision::Deny { interrupt, .. }) => json!({
                "action": if *interrupt { "cancel" } else { "decline" },
                "content": null,
                "_meta": null,
            }),
        }
    }
}
