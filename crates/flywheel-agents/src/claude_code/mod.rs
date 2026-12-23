pub mod cli;
pub mod common;
pub mod control;
pub mod faults;
pub mod probe;

pub use cli::{ClaudeStreamNormalizer, InputMode, build_cli_plan, start_cli_agent};
pub use control::ClaudeControl;
pub use faults::classify_claude_fault;
pub use probe::{probe_claude_code, probe_claude_code_in};

use crate::BoxFuture;
use crate::adapter::{AdapterServices, AgentAdapter, AgentOptions, DiscoveryContext, RunningAgent};
use crate::capabilities::AgentCapabilities;
use crate::errors::AgentError;
use crate::models::{
    AdapterCompatibility, AgentDescriptor, AgentFault, AgentProbeResult, FaultEvidence, RunRequest,
};
use crate::setup::SetupGuide;

const MINIMUM_VERSION: &str = "2.1.101";
const SIGN_IN_CHECK_SINCE: &str = "2.1.317";
pub const AGENT_ID: &str = "claude-code";

fn capabilities() -> AgentCapabilities {
    AgentCapabilities {
        native_resume: true,
        native_fork: true,
        continues_conversations: false,
        cancellation: true,
        mid_turn_interrupt: true,
        mid_turn_model_change: true,
        mid_turn_prompt_injection: true,
        approvals: true,
        model_selection: true,
        model_discovery: false,
        mode_selection: false,
        reasoning_selection: true,
        structured_tool_calls: true,
        tool_result_errors: true,
        thought_events: true,
        context_usage: true,
        rate_limit_events: true,
        hook_events: false,
        subagents: true,
        mcp_configuration: true,
        slash_commands: false,
        account_login_detection: true,
        api_key_detection: true,
    }
}

#[derive(Debug, Clone)]
pub struct ClaudeCodeAdapter {
    descriptor: AgentDescriptor,
}

impl Default for ClaudeCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCodeAdapter {
    pub fn new() -> Self {
        Self {
            descriptor: AgentDescriptor {
                id: AGENT_ID.into(),
                display_name: "Claude Code".into(),
                adapter_version: "0.2.0".into(),
                vendor: Some("Anthropic".into()),
                executable_names: vec![probe::EXECUTABLE.into()],
                capabilities: capabilities(),
                compatibility: AdapterCompatibility {
                    minimum_version: Some(MINIMUM_VERSION.into()),
                    ..AdapterCompatibility::default()
                },
            },
        }
    }
}

impl AgentAdapter for ClaudeCodeAdapter {
    fn descriptor(&self) -> &AgentDescriptor {
        &self.descriptor
    }

    fn probe(&self) -> BoxFuture<'_, AgentProbeResult> {
        Box::pin(probe_claude_code())
    }

    fn discover_options(&self, _context: DiscoveryContext) -> BoxFuture<'_, AgentOptions> {
        Box::pin(async {
            AgentOptions {
                warnings: vec![
                    "model discovery not implemented; model_id passes through to the claude CLI unvalidated".into(),
                ],
                ..AgentOptions::default()
            }
        })
    }

    fn start(
        &self,
        request: RunRequest,
        services: AdapterServices,
    ) -> BoxFuture<'_, Result<Box<dyn RunningAgent>, AgentError>> {
        Box::pin(async move {
            match request
                .configuration
                .option_str("transport")
                .unwrap_or("cli")
            {
                "cli" => start_cli_agent(&request, &services).await,
                other => Err(AgentError::UnsupportedCapability(format!(
                    "unknown claude-code transport {other:?} (expected cli)"
                ))),
            }
        })
    }

    fn setup_guide(&self) -> SetupGuide {
        SetupGuide {
            install: "npm install -g @anthropic-ai/claude-code",
            update: "claude update",
            sign_in: "claude, then /login",
            sign_in_check: &["auth", "status"],
            sign_in_check_since: Some(SIGN_IN_CHECK_SINCE),
            reads_shared_skills: false,
        }
    }

    fn classify_fault(&self, evidence: &FaultEvidence) -> Option<AgentFault> {
        classify_claude_fault(evidence)
    }
}
