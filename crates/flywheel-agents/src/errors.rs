#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("{0}")]
    UnknownAgent(String),
    #[error("{0}")]
    AdapterAlreadyRegistered(String),
    #[error("{0}")]
    AgentNotInstalled(String),
    #[error("{0}")]
    AgentAuthentication(String),
    #[error("{0}")]
    AuthenticationPolicy(String),
    #[error("{0}")]
    UnsupportedCapability(String),
    #[error("{0}")]
    AgentStartup(String),
    #[error("{0}")]
    AgentProtocol(String),
    #[error("{0}")]
    AgentProcessExited(String),
    #[error("{0}")]
    ApprovalTimeout(String),
    #[error("{0}")]
    ControlRequest(String),
}

impl AgentError {
    pub const fn code(&self) -> &'static str {
        match self {
            AgentError::UnknownAgent(_) => "unknown_agent",
            AgentError::AdapterAlreadyRegistered(_) => "adapter_already_registered",
            AgentError::AgentNotInstalled(_) => "agent_not_installed",
            AgentError::AgentAuthentication(_) => "agent_authentication_required",
            AgentError::AuthenticationPolicy(_) => "authentication_policy_violation",
            AgentError::UnsupportedCapability(_) => "unsupported_capability",
            AgentError::AgentStartup(_) => "agent_startup_failed",
            AgentError::AgentProtocol(_) => "agent_protocol_error",
            AgentError::AgentProcessExited(_) => "agent_process_exited",
            AgentError::ApprovalTimeout(_) => "approval_timeout",
            AgentError::ControlRequest(_) => "control_request_failed",
        }
    }

    pub const fn retryable(&self) -> bool {
        matches!(
            self,
            AgentError::AgentAuthentication(_)
                | AgentError::AgentStartup(_)
                | AgentError::AgentProcessExited(_)
                | AgentError::ApprovalTimeout(_)
                | AgentError::ControlRequest(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_and_retryability_are_pinned() {
        assert_eq!(AgentError::UnknownAgent("x".into()).code(), "unknown_agent");
        assert!(!AgentError::UnknownAgent("x".into()).retryable());
        assert_eq!(
            AgentError::AgentAuthentication("x".into()).code(),
            "agent_authentication_required"
        );
        assert!(AgentError::AgentAuthentication("x".into()).retryable());
        assert!(AgentError::AgentStartup("x".into()).retryable());
        assert!(AgentError::AgentProcessExited("x".into()).retryable());
        assert!(AgentError::ApprovalTimeout("x".into()).retryable());
        assert!(!AgentError::AgentProtocol("x".into()).retryable());
        assert!(!AgentError::UnsupportedCapability("x".into()).retryable());
        assert_eq!(AgentError::AgentProtocol("boom".into()).to_string(), "boom");
    }
}
