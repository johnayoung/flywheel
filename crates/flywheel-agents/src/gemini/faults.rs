use super::session::{EMPTY_RESPONSE, MAX_TURNS, PERMISSION_DENIED, QUESTION_UNANSWERED};
use crate::faults::{AUTH, CONVERSATION_LOST, INFRA, QUOTA, SESSION_LIMIT};
use crate::models::{AgentFault, FaultEvidence};
use crate::patterns::static_regex;
use regex::Regex;
use std::sync::OnceLock;

pub const USAGE_LIMIT: &str = "usage_limit";
pub const RATE_LIMITED: &str = "rate_limited";
pub const NO_MODELS: &str = "agy could not load its model list";

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            static_regex(&RE, $source)
        }
    };
}

pattern!(
    status_name_re,
    r"\b(RESOURCE_EXHAUSTED|UNAUTHENTICATED|PERMISSION_DENIED|UNAVAILABLE|DEADLINE_EXCEEDED|INTERNAL)\b"
);
pattern!(
    status_code_re,
    r"(?i)(?:code|status|http|error)\W{1,4}(\d{3})\b"
);
pattern!(lost_re, r"^gemini session failed: Session not found\b");
pattern!(credits_re, r"(?i)out of (ai )?credits|billing");
pattern!(
    limit_re,
    r"(?i)quota|usage limit|rate limit|too many requests"
);
pattern!(
    auth_re,
    r"(?i)authentication required|not (signed|logged) in|sign in again|invalid api key|unauthorized"
);
pattern!(
    infra_re,
    r"(?i)network issue|connection (failed|refused|reset|closed)|no such host|timed out|overloaded|model list"
);

pub fn error_status(text: &str) -> Option<u16> {
    if let Some(name) = status_name_re().captures(text) {
        return Some(match &name[1] {
            "RESOURCE_EXHAUSTED" => 429,
            "UNAUTHENTICATED" => 401,
            "PERMISSION_DENIED" => 403,
            "UNAVAILABLE" => 503,
            "DEADLINE_EXCEEDED" => 504,
            _ => 500,
        });
    }
    status_code_re().captures(text)?[1]
        .parse()
        .ok()
        .filter(|status| (400..600).contains(status))
}

pub fn fault_kind(text: &str) -> Option<&'static str> {
    if credits_re().is_match(text) {
        return Some(QUOTA);
    }
    match error_status(text) {
        Some(429) => return Some(SESSION_LIMIT),
        Some(401 | 403) => return Some(AUTH),
        Some(500..) => return Some(INFRA),
        _ => {}
    }
    if limit_re().is_match(text) {
        Some(SESSION_LIMIT)
    } else if auth_re().is_match(text) {
        Some(AUTH)
    } else if infra_re().is_match(text) {
        Some(INFRA)
    } else {
        None
    }
}

pub fn classify_gemini_fault(evidence: &FaultEvidence) -> Option<AgentFault> {
    if evidence.native_stop.is_some() && !evidence.is_error {
        return None;
    }
    let subtype = evidence.native_subtype.as_deref();
    if matches!(
        subtype,
        Some(PERMISSION_DENIED | QUESTION_UNANSWERED | EMPTY_RESPONSE | MAX_TURNS)
    ) {
        return None;
    }
    let message = evidence.error_message.as_deref().unwrap_or_default();
    let stderr = evidence.stderr.as_deref().unwrap_or_default();
    let (kind, message) = if subtype == Some(USAGE_LIMIT) {
        (SESSION_LIMIT, message)
    } else if subtype == Some(RATE_LIMITED) {
        (INFRA, message)
    } else if evidence.native_stop.is_none() && lost_re().is_match(message) {
        (CONVERSATION_LOST, message)
    } else if let Some(kind) = fault_kind(message) {
        (kind, message)
    } else if evidence.native_stop.is_none() {
        (fault_kind(stderr)?, stderr)
    } else {
        return None;
    };
    Some(AgentFault {
        kind: kind.into(),
        message: format!("Gemini: {}", message.trim()),
        resets_at_epoch: evidence
            .rejected_resets_at_epoch
            .filter(|_| kind == SESSION_LIMIT),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(evidence: &FaultEvidence) -> Option<String> {
        classify_gemini_fault(evidence).map(|fault| fault.kind)
    }

    fn failed(message: &str) -> FaultEvidence {
        FaultEvidence {
            native_stop: Some("turn_failed".into()),
            is_error: true,
            error_message: Some(message.into()),
            ..FaultEvidence::default()
        }
    }

    #[test]
    fn messages_map_to_the_taxonomy() {
        for (message, expected) in [
            (
                r#"boom {"status":"RESOURCE_EXHAUSTED"}"#,
                Some(SESSION_LIMIT),
            ),
            (r#"boom {"error_code":429}"#, Some(SESSION_LIMIT)),
            ("Model quota reached", Some(SESSION_LIMIT)),
            ("You are out of AI credits", Some(QUOTA)),
            (
                "gemini session/new failed: Authentication required",
                Some(AUTH),
            ),
            ("rpc error: UNAUTHENTICATED", Some(AUTH)),
            (
                "There was a network issue connecting to the server, please try again.",
                Some(INFRA),
            ),
            ("rpc error: UNAVAILABLE", Some(INFRA)),
            (NO_MODELS, Some(INFRA)),
            ("Unknown model ID: no-such-model", None),
            ("Failed to read session 429", None),
        ] {
            assert_eq!(kind(&failed(message)).as_deref(), expected, "{message}");
        }
    }

    #[test]
    fn a_print_mode_error_line_classifies_by_status_not_by_exit_code() {
        let evidence = |stderr: &str| FaultEvidence {
            stderr: Some(stderr.into()),
            error_message: Some("agent exited 3".into()),
            ..FaultEvidence::default()
        };
        let line = r#"AGY_ERROR: {"short_error":"x","status":"RESOURCE_EXHAUSTED","error_code":429,"retryable":false}"#;
        assert_eq!(kind(&evidence(line)).as_deref(), Some(SESSION_LIMIT));
        let timeout = r#"AGY_ERROR: {"short_error":"x","status":"DEADLINE_EXCEEDED","reason":"print_timeout"}"#;
        assert_eq!(kind(&evidence(timeout)).as_deref(), Some(INFRA));
        assert_eq!(kind(&evidence("")), None);
    }

    #[test]
    fn adapter_verdicts_and_clean_runs_are_not_faults() {
        let mut denied = failed("agy ended the turn because quota_tool was not permitted");
        denied.native_subtype = Some(PERMISSION_DENIED.into());
        assert_eq!(kind(&denied), None);
        let clean = FaultEvidence {
            final_text: "RESOURCE_EXHAUSTED handling added".into(),
            stderr: Some("status 429".into()),
            native_stop: Some("end_turn".into()),
            ..FaultEvidence::default()
        };
        assert_eq!(kind(&clean), None);
    }
}
