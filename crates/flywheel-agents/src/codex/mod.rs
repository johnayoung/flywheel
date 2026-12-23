pub mod app_server;
pub mod approval;
pub mod cli;
pub mod commit_access;
pub mod faults;
pub mod items;
pub mod options;
pub mod probe;
pub mod thread;

pub use app_server::{CodexControl, build_app_server_plan, start_app_server_agent};
pub use cli::{CodexStreamNormalizer, build_cli_plan, start_cli_agent};
pub use faults::classify_codex_fault;
pub use options::{CodexOptions, Transport};
pub use probe::{probe_codex, probe_codex_in};

use crate::BoxFuture;
use crate::adapter::{
    AdapterServices, AgentAdapter, AgentOptions, COMMIT_INSTRUCTIONS, DiscoveryContext,
    RunningAgent,
};
use crate::capabilities::AgentCapabilities;
use crate::errors::AgentError;
use crate::hosts::LocalHost;
use crate::models::{
    AdapterCompatibility, AgentDescriptor, AgentFault, AgentProbeResult, FaultEvidence, RunRequest,
};
use crate::setup::SetupGuide;

pub const AGENT_ID: &str = "codex";

fn capabilities() -> AgentCapabilities {
    AgentCapabilities {
        native_resume: true,
        native_fork: true,
        continues_conversations: true,
        cancellation: true,
        mid_turn_interrupt: true,
        mid_turn_model_change: true,
        mid_turn_prompt_injection: true,
        approvals: true,
        model_selection: true,
        model_discovery: true,
        reasoning_selection: true,
        structured_tool_calls: true,
        tool_result_errors: true,
        thought_events: true,
        context_usage: true,
        rate_limit_events: true,
        mcp_configuration: true,
        account_login_detection: true,
        api_key_detection: true,
        ..AgentCapabilities::default()
    }
}

const MINIMUM_VERSION: &str = "0.151.0";

#[derive(Debug, Clone)]
pub struct CodexAdapter {
    descriptor: AgentDescriptor,
    command: Vec<String>,
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self {
            descriptor: AgentDescriptor {
                id: AGENT_ID.into(),
                display_name: "Codex".into(),
                adapter_version: "0.2.0".into(),
                vendor: Some("OpenAI".into()),
                executable_names: vec![probe::EXECUTABLE.into()],
                capabilities: capabilities(),
                compatibility: AdapterCompatibility {
                    minimum_version: Some(MINIMUM_VERSION.into()),
                    ..AdapterCompatibility::default()
                },
            },
            command: vec![probe::EXECUTABLE.into()],
        }
    }

    pub fn with_command(mut self, command: Vec<String>) -> Self {
        self.command = command;
        self
    }
}

impl AgentAdapter for CodexAdapter {
    fn descriptor(&self) -> &AgentDescriptor {
        &self.descriptor
    }

    fn probe(&self) -> BoxFuture<'_, AgentProbeResult> {
        Box::pin(probe_codex())
    }

    fn discover_options(&self, context: DiscoveryContext) -> BoxFuture<'_, AgentOptions> {
        Box::pin(async move {
            app_server::discover_models(&LocalHost, self.command.clone(), context.working_directory)
                .await
        })
    }

    fn start(
        &self,
        request: RunRequest,
        services: AdapterServices,
    ) -> BoxFuture<'_, Result<Box<dyn RunningAgent>, AgentError>> {
        Box::pin(async move {
            match Transport::from_configuration(&request.configuration)? {
                Transport::AppServer => start_app_server_agent(&request, &services).await,
                Transport::Exec => start_cli_agent(&request, &services).await,
            }
        })
    }

    fn reports_every_turn_end(&self) -> bool {
        true
    }

    fn worker_instructions(&self) -> Option<&'static str> {
        Some(COMMIT_INSTRUCTIONS)
    }

    fn setup_guide(&self) -> SetupGuide {
        SetupGuide {
            install: "npm install -g @openai/codex",
            update: "npm install -g @openai/codex@latest",
            sign_in: "codex login, or for an API key: printenv OPENAI_API_KEY | codex login --with-api-key",
            sign_in_check: &["login", "status"],
            sign_in_check_since: None,
            reads_shared_skills: true,
        }
    }

    fn classify_fault(&self, evidence: &FaultEvidence) -> Option<AgentFault> {
        classify_codex_fault(evidence)
    }
}
