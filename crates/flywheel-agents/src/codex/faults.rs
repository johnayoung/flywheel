use crate::events::{AgentEvent, EventType};
use crate::faults::{AUTH, CONVERSATION_LOST, INFRA, QUOTA, SESSION_LIMIT};
use crate::models::{AgentFault, FaultEvidence};
use crate::patterns::static_regex;
use chrono::{DateTime, Days, Local, NaiveDateTime, NaiveTime, TimeDelta, TimeZone};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

macro_rules! pattern {
    ($name:ident, $source:expr) => {
        fn $name() -> &'static Regex {
            static RE: OnceLock<Regex> = OnceLock::new();
            static_regex(&RE, $source)
        }
    };
}

pattern!(usage_limit_re, r"(?i)usage limit");
pattern!(
    quota_re,
    r"(?i)quota exceeded|insufficient_quota|spend(ing)? limit|out of credits|credit limit"
);
pattern!(
    auth_re,
    r"(?i)not logged in|sign in again|authentication required|unauthorized|invalid api key"
);
pattern!(
    infra_re,
    r"(?i)stream disconnected|error sending request|exceeded retry limit|at capacity|connection (failed|refused|reset)"
);
pattern!(
    lost_re,
    r"(?i)no rollout found for (thread|conversation) id"
);
pattern!(status_re, r"(?i)\bstatus:?\s+(\d{3})\b");
pattern!(reset_at_re, r"(?i)try again at ([^.\n]+)");
pattern!(reset_in_re, r"(?i)try again in ([^.\n]+)");
pattern!(duration_part_re, r"(?i)(\d+)\s*(day|hour|minute|second)s?");
pattern!(ordinal_re, r"(\d)(st|nd|rd|th)\b");

pub fn error_info_name(info: &Value) -> Option<&str> {
    match info {
        Value::String(name) => Some(name),
        Value::Object(map) => map.keys().next().map(String::as_str),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => None,
    }
}

pub fn status_in_message(message: &str) -> Option<u16> {
    status_re().captures(message)?.get(1)?.as_str().parse().ok()
}

pub fn error_status(info: &Value, message: &str) -> Option<u16> {
    let explicit = info
        .as_object()
        .and_then(|map| map.values().next())
        .and_then(|detail| detail.get("httpStatusCode"))
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok());
    explicit
        .or_else(|| status_in_message(message))
        .or_else(|| match error_info_name(info)? {
            "rateLimitExceeded" => Some(429),
            "internalServerError" => Some(500),
            "serverOverloaded" | "flexUnavailable" | "policyCapacityUnavailable" => Some(503),
            "unauthorized" => Some(401),
            _ => None,
        })
}

fn kind_of(subtype: Option<&str>, status: Option<u16>, message: &str) -> Option<&'static str> {
    if quota_re().is_match(message) {
        return Some(QUOTA);
    }
    if matches!(status, Some(401 | 403)) {
        return Some(AUTH);
    }
    match subtype {
        Some("usageLimitExceeded") => return Some(SESSION_LIMIT),
        Some(
            "sessionBudgetExceeded"
            | "apiKeySpendLimitExceeded"
            | "projectSpendLimitExceeded"
            | "organizationSpendLimitExceeded"
            | "gatewaySpendLimitExceeded",
        ) => return Some(QUOTA),
        Some("unauthorized") => return Some(AUTH),
        Some(
            "rateLimitExceeded"
            | "flexUnavailable"
            | "serverOverloaded"
            | "policyCapacityUnavailable"
            | "httpConnectionFailed"
            | "responseStreamConnectionFailed"
            | "responseStreamDisconnected"
            | "responseTooManyFailedAttempts"
            | "internalServerError"
            | "sandboxError",
        ) => return Some(INFRA),
        _ => {}
    }
    if usage_limit_re().is_match(message) {
        Some(SESSION_LIMIT)
    } else if auth_re().is_match(message) {
        Some(AUTH)
    } else if status.is_some_and(|s| s == 429 || s >= 500) || infra_re().is_match(message) {
        Some(INFRA)
    } else {
        None
    }
}

pub fn is_usage_limit(info: &Value, message: &str) -> bool {
    kind_of(error_info_name(info), error_status(info, message), message) == Some(SESSION_LIMIT)
}

pub fn classify_codex_fault(evidence: &FaultEvidence) -> Option<AgentFault> {
    if evidence.native_stop.is_some() && !evidence.is_error {
        return None;
    }
    let message = evidence
        .error_message
        .as_deref()
        .or(evidence.stderr.as_deref())
        .unwrap_or_default();
    let stderr = evidence.stderr.as_deref().unwrap_or_default();
    let status = evidence
        .api_error_status
        .or_else(|| status_in_message(message));
    let subtype = evidence.native_subtype.as_deref();
    if evidence.native_stop.is_none()
        && let Some(message) = [message, stderr]
            .into_iter()
            .find(|m| lost_re().is_match(m))
    {
        return Some(AgentFault {
            kind: CONVERSATION_LOST.into(),
            message: format!("Codex: {}", message.trim()),
            resets_at_epoch: None,
        });
    }
    let (kind, message) = match kind_of(subtype, status, message) {
        Some(kind) => (kind, message),
        None if evidence.native_stop.is_none() => {
            (kind_of(None, status_in_message(stderr), stderr)?, stderr)
        }
        None => return None,
    };
    Some(AgentFault {
        kind: kind.into(),
        message: format!("Codex: {}", message.trim()),
        resets_at_epoch: (kind == SESSION_LIMIT)
            .then(|| {
                evidence
                    .rejected_resets_at_epoch
                    .or_else(|| reset_from_message(message, Local::now()))
            })
            .flatten(),
    })
}

pub fn reset_from_message<Tz: TimeZone>(message: &str, now: DateTime<Tz>) -> Option<f64> {
    if let Some(captures) = reset_in_re().captures(message) {
        let mut total = TimeDelta::zero();
        let mut matched = false;
        for part in duration_part_re().captures_iter(&captures[1]) {
            let count: i64 = part[1].parse().ok()?;
            total += match part[2].to_ascii_lowercase().as_str() {
                "day" => TimeDelta::try_days(count)?,
                "hour" => TimeDelta::try_hours(count)?,
                "minute" => TimeDelta::try_minutes(count)?,
                _ => TimeDelta::try_seconds(count)?,
            };
            matched = true;
        }
        return matched
            .then(|| now.checked_add_signed(total))
            .flatten()
            .map(|at| at.timestamp() as f64);
    }
    let captures = reset_at_re().captures(message)?;
    let text = ordinal_re().replace_all(captures[1].trim(), "$1");
    let zone = now.timezone();
    if let Ok(at) = NaiveDateTime::parse_from_str(&text, "%b %d, %Y %I:%M %p") {
        return Some(zone.from_local_datetime(&at).earliest()?.timestamp() as f64);
    }
    let clock = NaiveTime::parse_from_str(&text, "%I:%M %p").ok()?;
    let mut day = now.date_naive();
    if clock <= now.time() {
        day = day.checked_add_days(Days::new(1))?;
    }
    Some(
        zone.from_local_datetime(&day.and_time(clock))
            .earliest()?
            .timestamp() as f64,
    )
}

fn window_type(window: &Value) -> Option<String> {
    let minutes = window.get("windowDurationMins")?.as_u64()?;
    Some(match minutes {
        300 => "five_hour".into(),
        10_080 => "seven_day".into(),
        other => format!("{other}_minutes"),
    })
}

fn used_percent(window: &Value) -> f64 {
    window
        .get("usedPercent")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

const WARNING_PERCENT: f64 = 80.0;
const EXHAUSTED_PERCENT: f64 = 100.0;

const MAIN_LIMIT: &str = "codex";

#[derive(Debug, Default)]
pub struct RateLimits {
    model: Option<String>,
    snapshots: Vec<(String, Value)>,
    last_emitted: Option<Value>,
}

fn limit_id(snapshot: &Value) -> String {
    snapshot
        .get("limitId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn same_name(a: &str, b: &str) -> bool {
    let plain = |name: &str| -> String {
        name.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    plain(a) == plain(b)
}

fn reached(snapshot: &Value) -> bool {
    snapshot
        .get("rateLimitReachedType")
        .is_some_and(|kind| !kind.is_null())
}

fn window_reached(snapshot: &Value) -> bool {
    snapshot.get("rateLimitReachedType").and_then(Value::as_str) == Some("rate_limit_reached")
}

fn exhausted(window: &Value) -> bool {
    used_percent(window) >= EXHAUSTED_PERCENT
}

fn binding_window(snapshot: &Value) -> Option<&Value> {
    let windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| snapshot.get(key).filter(|window| window.is_object()));
    windows.max_by(|a, b| {
        let rank = |w: &Value| {
            let used = used_percent(w);
            let resets = w.get("resetsAt").and_then(Value::as_f64).unwrap_or(0.0);
            if exhausted(w) {
                (EXHAUSTED_PERCENT, resets)
            } else {
                (used, 0.0)
            }
        };
        let (a, b) = (rank(a), rank(b));
        a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
    })
}

impl RateLimits {
    pub fn set_model(&mut self, model: Option<&str>) {
        self.model = model.map(str::to_string);
    }

    pub fn remember(&mut self, snapshot: &Value) {
        if !snapshot.is_object() {
            return;
        }
        let id = limit_id(snapshot);
        self.snapshots.retain(|(known, _)| *known != id);
        self.snapshots.push((id, snapshot.clone()));
    }

    fn binding(&self) -> Option<&Value> {
        let named = |name: &str| {
            self.snapshots.iter().map(|(_, s)| s).find(|snapshot| {
                ["limitName", "limitId"].iter().any(|key| {
                    snapshot
                        .get(key)
                        .and_then(Value::as_str)
                        .is_some_and(|known| same_name(known, name))
                })
            })
        };
        let only = || match self.snapshots.as_slice() {
            [(_, snapshot)] => Some(snapshot),
            _ => None,
        };
        self.model
            .as_deref()
            .and_then(named)
            .or_else(|| named(MAIN_LIMIT))
            .or_else(only)
    }

    pub fn observe(&mut self, snapshot: &Value, native_type: &str) -> Option<AgentEvent> {
        if !snapshot.is_object() {
            return None;
        }
        self.remember(snapshot);
        let window = binding_window(snapshot);
        let status =
            if reached(snapshot) || window.is_some_and(|w| used_percent(w) >= WARNING_PERCENT) {
                "allowed_warning"
            } else {
                "allowed"
            };
        let key = json!([
            limit_id(snapshot),
            status,
            reached(snapshot),
            window.and_then(window_type),
            window.map(|w| used_percent(w).floor()),
        ]);
        if self.last_emitted.as_ref() == Some(&key) {
            return None;
        }
        self.last_emitted = Some(key);
        Some(rate_event(native_type, status, snapshot, window, None))
    }

    pub fn knows_reset(&self, message: &str) -> bool {
        self.rejected("", message)
            .payload
            .get("resets_at_epoch")
            .is_some_and(|reset| !reset.is_null())
    }

    pub fn rejected(&self, native_type: &str, message: &str) -> AgentEvent {
        let snapshot = self
            .binding()
            .filter(|s| reached(s) || binding_window(s).is_some_and(exhausted))
            .unwrap_or(&Value::Null);
        let from_text = reset_from_message(message, Local::now());
        rate_event(
            native_type,
            "rejected",
            snapshot,
            binding_window(snapshot).filter(|w| exhausted(w) || window_reached(snapshot)),
            from_text,
        )
    }
}

fn rate_event(
    native_type: &str,
    status: &str,
    snapshot: &Value,
    window: Option<&Value>,
    fallback_reset: Option<f64>,
) -> AgentEvent {
    AgentEvent::with_native(
        EventType::RateLimited,
        native_type,
        json!({
            "resets_at_epoch": window
                .filter(|w| exhausted(w) || status == "rejected")
                .and_then(|w| w.get("resetsAt"))
                .and_then(Value::as_f64)
                .or(fallback_reset),
            "status": status,
            "limit_type": window.and_then(window_type),
            "detail": snapshot,
        }),
    )
}

pub fn text_only_rejection(native_type: &str, message: &str) -> Option<AgentEvent> {
    is_usage_limit(&Value::Null, message)
        .then(|| RateLimits::default().rejected(native_type, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn failed(subtype: Option<&str>, status: Option<u16>, message: &str) -> FaultEvidence {
        FaultEvidence {
            native_stop: Some("turn.failed".into()),
            native_subtype: subtype.map(str::to_string),
            is_error: true,
            error_message: Some(message.into()),
            api_error_status: status,
            ..FaultEvidence::default()
        }
    }

    fn kind(evidence: &FaultEvidence) -> Option<String> {
        classify_codex_fault(evidence).map(|fault| fault.kind)
    }

    #[test]
    fn structured_errors_map_to_the_taxonomy() {
        for (subtype, status, expected) in [
            ("usageLimitExceeded", None, Some(SESSION_LIMIT)),
            ("projectSpendLimitExceeded", None, Some(QUOTA)),
            ("unauthorized", None, Some(AUTH)),
            ("responseStreamDisconnected", Some(401), Some(AUTH)),
            ("responseStreamDisconnected", None, Some(INFRA)),
            ("serverOverloaded", None, Some(INFRA)),
            ("modelNotFound", None, None),
            ("badRequest", Some(400), None),
        ] {
            assert_eq!(
                kind(&failed(Some(subtype), status, "it broke")).as_deref(),
                expected,
                "{subtype}"
            );
        }
    }

    #[test]
    fn exec_messages_classify_without_structure() {
        for (message, expected) in [
            (
                "You've hit your usage limit. Try again at 3:05 PM.",
                Some(SESSION_LIMIT),
            ),
            (
                "Quota exceeded. Check your plan and billing details.",
                Some(QUOTA),
            ),
            ("Your workspace is out of credits.", Some(QUOTA)),
            (
                "unexpected status 401 Unauthorized: Missing bearer",
                Some(AUTH),
            ),
            ("Please log out and sign in again.", Some(AUTH)),
            (
                "exceeded retry limit, last status: 429 Too Many Requests",
                Some(INFRA),
            ),
            ("stream disconnected before completion", Some(INFRA)),
            ("The 'x' model is not supported", None),
        ] {
            assert_eq!(
                kind(&failed(None, None, message)).as_deref(),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn a_clean_run_that_talks_about_limits_is_not_a_fault() {
        let evidence = FaultEvidence {
            final_text: "I fixed the usage limit reached banner".into(),
            stderr: Some("status 401".into()),
            native_stop: Some("turn.completed".into()),
            ..FaultEvidence::default()
        };
        assert_eq!(classify_codex_fault(&evidence), None);
    }

    #[test]
    fn a_crash_classifies_from_stderr() {
        let evidence = FaultEvidence {
            stderr: Some("Not logged in".into()),
            error_message: Some("agent exited 1".into()),
            ..FaultEvidence::default()
        };
        assert_eq!(kind(&evidence).as_deref(), Some(AUTH));
    }

    #[test]
    fn usage_limit_prefers_the_reported_reset() {
        let mut evidence = failed(
            Some("usageLimitExceeded"),
            None,
            "limit, try again in 2 hours",
        );
        evidence.rejected_resets_at_epoch = Some(1_800_000_000.0);
        assert_eq!(
            classify_codex_fault(&evidence).unwrap().resets_at_epoch,
            Some(1_800_000_000.0)
        );
    }

    #[test]
    fn reset_text_formats_parse() {
        let now = Utc.with_ymd_and_hms(2026, 12, 22, 14, 0, 0).unwrap();
        let at = |d, h, m| {
            Utc.with_ymd_and_hms(2026, 12, d, h, m, 0)
                .unwrap()
                .timestamp() as f64
        };
        for (text, expected) in [
            ("or try again at 3:05 PM.", Some(at(22, 15, 5))),
            ("or try again at 9:00 AM.", Some(at(23, 9, 0))),
            ("try again at Dec 25th, 2026 3:05 PM.", Some(at(25, 15, 5))),
            ("try again in 1 day 2 hours 5 minutes.", Some(at(23, 16, 5))),
            ("try again later", None),
        ] {
            assert_eq!(reset_from_message(text, now), expected, "{text}");
        }
    }

    #[test]
    fn a_snapshot_reports_the_binding_window_once_and_never_rejects() {
        let snapshot = |primary: u64, reached: Value| {
            json!({
                "limitId": "codex",
                "primary": {"usedPercent": primary, "windowDurationMins": 300, "resetsAt": 111},
                "secondary": {"usedPercent": 100, "windowDurationMins": 10080, "resetsAt": 999},
                "rateLimitReachedType": reached,
            })
        };
        let mut limits = RateLimits::default();
        let event = limits.observe(&snapshot(100, Value::Null), "n").unwrap();
        assert_eq!(event.str_field("status"), Some("allowed_warning"));
        assert!(limits.observe(&snapshot(100, Value::Null), "n").is_none());
        let event = limits
            .observe(&snapshot(100, json!("rate_limit_reached")), "n")
            .unwrap();
        assert_eq!(event.str_field("status"), Some("allowed_warning"));
        let event = limits.rejected("error", "You've hit your usage limit.");
        assert_eq!(event.str_field("status"), Some("rejected"));
        assert_eq!(event.payload["resets_at_epoch"], json!(999.0));
        assert_eq!(event.str_field("limit_type"), Some("seven_day"));
    }

    #[test]
    fn a_limit_reached_with_open_windows_takes_its_reset_from_the_message() {
        let mut limits = RateLimits::default();
        let seen = limits
            .observe(
                &json!({
                    "limitId": "codex",
                    "primary": {"usedPercent": 30, "windowDurationMins": 300, "resetsAt": 111},
                    "secondary": {"usedPercent": 10, "windowDurationMins": 10080, "resetsAt": 999},
                    "rateLimitReachedType": "workspace_member_credits_depleted",
                }),
                "account/rateLimits/read",
            )
            .unwrap();
        assert_eq!(seen.str_field("status"), Some("allowed_warning"));
        assert_eq!(seen.payload["resets_at_epoch"], Value::Null);
        let before = Local::now().timestamp() as f64;
        let event = limits.rejected("error", "usage limit, try again in 2 hours");
        let wait = event.payload["resets_at_epoch"].as_f64().unwrap() - before;
        assert!((7200.0..7300.0).contains(&wait), "{wait}");
        assert_eq!(event.payload["limit_type"], Value::Null);
        let event = limits.rejected("error", "You've hit your usage limit.");
        assert_eq!(event.payload["resets_at_epoch"], Value::Null);
    }

    #[test]
    fn a_rejection_without_an_exhausted_window_does_not_invent_a_reset() {
        let mut limits = RateLimits::default();
        limits.observe(
            &json!({"limitId": "codex", "primary": {"usedPercent": 30, "resetsAt": 5}}),
            "n",
        );
        let event = limits.rejected("error", "You've hit your usage limit.");
        assert_eq!(event.payload["resets_at_epoch"], Value::Null);
    }
}
