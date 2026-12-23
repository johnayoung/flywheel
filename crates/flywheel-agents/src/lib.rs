use std::future::Future;
use std::pin::Pin;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub mod adapter;
pub mod approvals;
pub mod capabilities;
pub mod claude_code;
pub mod codex;
pub mod config;
pub mod errors;
pub mod events;
pub mod faults;
pub mod fold;
pub mod gemini;
pub mod hosts;
pub mod jsonl;
pub mod jsonrpc;
pub mod mcp;
pub mod models;
mod options;
mod patterns;
pub mod pricing;
pub mod probe;
pub mod process_groups;
pub mod registry;
pub mod runtime;
pub mod setup;
pub mod usage;

pub use adapter::{
    AdapterServices, AgentAdapter, AgentControl, AgentModeOption, AgentOptions, ApprovalDecision,
    ApprovalRequest, ApprovalResolver, COMMIT_INSTRUCTIONS, DiscoveryContext, ModelOption,
    PluginLoadFailure, ReasoningOption, RunningAgent, deny_all_resolver,
};
pub use capabilities::AgentCapabilities;
pub use config::{AdapterOptions, AgentConfiguration, AuthenticationPolicy, PermissionPolicy};
pub use errors::AgentError;
pub use events::{
    AgentEvent, EventSink, EventType, MemorySink, NullSink, Payload, RawAgentEvent, RunRecorder,
};
pub use fold::EventFolder;
pub use hosts::{
    DockerExecHost, ExecutionHost, LocalHost, ProcessPlan, RunningProcess, StdinPlan, StdinWriter,
};
pub use models::{
    AdapterCompatibility, AgentDescriptor, AgentExit, AgentFault, AgentProbeResult, AssuranceLevel,
    AuthenticationKind, CompletedRun, FaultEvidence, PermissionDenial, RateLimitInfo, RunFailure,
    RunRequest, StopInfo, StopReason, ToolInteraction, ToolResult, Usage,
};
pub use pricing::{CostMeter, PriceFn, install_prices};
pub use probe::{ProbeEnvironment, find_executable};
pub use process_groups::GroupRegistration;
pub use registry::{AdapterRegistry, default_registry};
pub use runtime::{ActiveRun, AgentRuntime, CancelHandle, RunOptions};
pub use setup::{SetupGuide, SetupReport, check_setup};
