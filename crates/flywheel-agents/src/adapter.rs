use crate::BoxFuture;
use crate::config::PermissionPolicy;
use crate::errors::AgentError;
use crate::events::{AgentEvent, RunRecorder};
use crate::hosts::ExecutionHost;
use crate::models::{
    AgentDescriptor, AgentExit, AgentFault, AgentProbeResult, FaultEvidence, RunRequest,
};
use crate::pricing::PriceFn;
use crate::setup::SetupGuide;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

pub const COMMIT_INSTRUCTIONS: &str = "You are working unattended in your own git worktree. Only \
committed work counts: uncommitted changes are never landed. When the work is done and before your \
final reply, commit it on the current branch with `git add` for the files you meant to change and \
`git commit`, following the repository's commit message rules, then check that `git status --short` \
shows nothing of yours left over. Do not push, merge, or switch branches. If the task asks for no \
file changes, do not commit.";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryContext {
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningOption {
    pub id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelOption {
    pub id: String,
    pub display_name: String,
    #[serde(default)]
    pub reasoning_options: Vec<ReasoningOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModeOption {
    pub id: String,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub is_default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOptions {
    #[serde(default)]
    pub models: Vec<ModelOption>,
    #[serde(default)]
    pub modes: Vec<AgentModeOption>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub tool_name: String,
    pub tool_input: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    pub detail: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "behavior", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Allow {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        updated_input: Option<Value>,
    },
    Deny {
        message: String,
        #[serde(default)]
        interrupt: bool,
    },
}

pub type ApprovalResolver =
    Arc<dyn Fn(ApprovalRequest) -> BoxFuture<'static, ApprovalDecision> + Send + Sync>;

pub fn deny_all_resolver() -> ApprovalResolver {
    Arc::new(|request: ApprovalRequest| {
        Box::pin(async move {
            ApprovalDecision::Deny {
                message: format!(
                    "flywheel runs unattended; {} was not pre-approved by the permission policy",
                    request.tool_name
                ),
                interrupt: false,
            }
        })
    })
}

#[derive(Clone)]
pub struct AdapterServices {
    pub host: Arc<dyn ExecutionHost>,
    pub recorder: Arc<RunRecorder>,
    pub approval_resolver: ApprovalResolver,
    pub prices: Option<PriceFn>,
}

impl AdapterServices {
    pub fn new(host: Arc<dyn ExecutionHost>, recorder: Arc<RunRecorder>) -> Self {
        Self {
            host,
            recorder,
            approval_resolver: deny_all_resolver(),
            prices: None,
        }
    }

    pub fn with_prices(mut self, prices: Option<PriceFn>) -> Self {
        self.prices = prices;
        self
    }

    pub fn with_approval_resolver(mut self, resolver: ApprovalResolver) -> Self {
        self.approval_resolver = resolver;
        self
    }
}

pub trait AgentControl: Send + Sync {
    fn interrupt(&self) -> BoxFuture<'_, Result<(), AgentError>>;
    fn set_model(&self, model: Option<String>) -> BoxFuture<'_, Result<(), AgentError>>;
    fn set_permission_policy(
        &self,
        policy: PermissionPolicy,
    ) -> BoxFuture<'_, Result<(), AgentError>>;
    fn inject_message(&self, text: String) -> BoxFuture<'_, Result<(), AgentError>>;
    fn context_usage(&self) -> BoxFuture<'_, Result<Value, AgentError>>;
}

pub trait RunningAgent: Send {
    fn native_session_id(&self) -> Option<String>;

    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<AgentEvent>, AgentError>>;

    fn control(&self) -> Option<Arc<dyn AgentControl>>;

    fn cancel(&mut self) -> BoxFuture<'_, ()>;

    fn wait(&mut self) -> BoxFuture<'_, AgentExit>;

    fn estimated_cost_usd(&self) -> Option<f64> {
        None
    }
}

pub trait AgentAdapter: Send + Sync {
    fn descriptor(&self) -> &AgentDescriptor;

    fn probe(&self) -> BoxFuture<'_, AgentProbeResult>;

    fn discover_options(&self, context: DiscoveryContext) -> BoxFuture<'_, AgentOptions>;

    fn start(
        &self,
        request: RunRequest,
        services: AdapterServices,
    ) -> BoxFuture<'_, Result<Box<dyn RunningAgent>, AgentError>>;

    fn reports_every_turn_end(&self) -> bool {
        false
    }

    fn worker_instructions(&self) -> Option<&'static str> {
        None
    }

    fn setup_guide(&self) -> SetupGuide {
        SetupGuide::default()
    }

    fn classify_fault(&self, _evidence: &FaultEvidence) -> Option<AgentFault> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginLoadFailure {
    pub name: String,
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn deny_all_resolver_denies_with_tool_name() {
        let resolver = deny_all_resolver();
        let decision = resolver(ApprovalRequest {
            request_id: "r".into(),
            tool_name: "Bash".into(),
            tool_input: json!({}),
            tool_use_id: None,
            detail: json!({}),
        })
        .await;
        match decision {
            ApprovalDecision::Deny { message, interrupt } => {
                assert!(message.contains("Bash"));
                assert!(!interrupt);
            }
            ApprovalDecision::Allow { .. } => panic!("expected deny"),
        }
    }

    #[test]
    fn approval_decision_serializes_with_behavior_tag() {
        let allow = ApprovalDecision::Allow {
            updated_input: None,
        };
        assert_eq!(
            serde_json::to_value(&allow).unwrap(),
            json!({"behavior": "allow"})
        );
        let deny = ApprovalDecision::Deny {
            message: "no".into(),
            interrupt: true,
        };
        assert_eq!(
            serde_json::to_value(&deny).unwrap(),
            json!({"behavior": "deny", "message": "no", "interrupt": true})
        );
    }

    #[test]
    fn only_agents_that_need_telling_are_told_to_commit() {
        let registry = crate::default_registry();
        for (agent_id, told) in [("claude-code", false), ("codex", true), ("gemini", true)] {
            let adapter = registry.get(agent_id).unwrap();
            assert_eq!(adapter.worker_instructions().is_some(), told, "{agent_id}");
            let capabilities = adapter.descriptor().capabilities;
            assert_eq!(capabilities.continues_conversations, told, "{agent_id}");
        }
    }
}
