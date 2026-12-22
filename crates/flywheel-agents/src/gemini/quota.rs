use super::options::{agy_plan, read_output};
use crate::errors::AgentError;
use crate::events::{AgentEvent, EventType};
use crate::hosts::ExecutionHost;
use crate::models::RunRequest;
use chrono::DateTime;
use serde_json::{Value, json};
use std::time::Duration;

const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
pub const NEARLY_EMPTY: f64 = 0.01;

pub async fn read_usage(
    host: &dyn ExecutionHost,
    request: &RunRequest,
) -> Result<Value, AgentError> {
    let plan = agy_plan(
        &request.configuration,
        request.working_directory.clone(),
        &["usage", "--json"],
    );
    let lines = read_output(host, plan, USAGE_TIMEOUT).await?;
    lines
        .iter()
        .find_map(|line| serde_json::from_str::<Value>(line).ok())
        .ok_or_else(|| AgentError::AgentProtocol("agy usage printed no JSON".into()))
}

fn resets_at(bucket: &Value) -> Option<f64> {
    let text = bucket.get("reset_time")?.as_str()?;
    let at = DateTime::parse_from_rfc3339(text).ok()?;
    Some(at.timestamp() as f64)
}

pub fn exhausted_bucket<'a>(
    usage: &'a Value,
    model: Option<&str>,
    at_most: f64,
) -> Option<&'a Value> {
    let prefix = if model.is_none_or(|model| model.starts_with("gemini")) {
        "gemini-"
    } else {
        "3p-"
    };
    usage
        .pointer("/command/data/groups")?
        .as_array()?
        .iter()
        .filter_map(|group| group.get("buckets")?.as_array())
        .flatten()
        .filter(|bucket| {
            let id = bucket.get("id").and_then(Value::as_str);
            let left = bucket.get("remaining_fraction").and_then(Value::as_f64);
            id.is_some_and(|id| id.starts_with(prefix)) && left.is_some_and(|left| left <= at_most)
        })
        .max_by(|a, b| {
            let reset = |bucket| resets_at(bucket).unwrap_or(0.0);
            reset(a).total_cmp(&reset(b))
        })
}

pub fn rejected_event(bucket: Option<&Value>, message: &str) -> AgentEvent {
    let limit_type = bucket
        .and_then(|bucket| bucket.get("window"))
        .and_then(Value::as_str)
        .map(|window| match window {
            "5h" => "five_hour",
            "weekly" => "seven_day",
            other => other,
        });
    AgentEvent::with_native(
        EventType::RateLimited,
        "agy usage",
        json!({
            "resets_at_epoch": bucket.and_then(resets_at),
            "status": "rejected",
            "limit_type": limit_type,
            "detail": {"bucket": bucket, "message": message},
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(five_hour: f64, weekly: f64, third_party: f64) -> Value {
        let bucket = |id: &str, window: &str, left: f64, reset: &str| json!({"id": id, "window": window, "remaining_fraction": left, "reset_time": reset});
        json!({"command": {"data": {"groups": [
            {"buckets": [
                bucket("gemini-weekly", "weekly", weekly, "2026-12-29T20:14:01Z"),
                bucket("gemini-5h", "5h", five_hour, "2026-12-23T01:14:01Z"),
            ]},
            {"buckets": [
                bucket("3p-5h", "5h", third_party, "2026-12-23T02:00:00Z"),
                {"id": "3p-weekly", "window": "weekly"},
            ]},
        ]}}})
    }

    fn found(usage: &Value, model: &str) -> Option<String> {
        exhausted_bucket(usage, Some(model), 0.0)
            .and_then(|bucket| bucket["id"].as_str().map(str::to_string))
    }

    #[test]
    fn the_latest_empty_bucket_of_the_models_group_binds() {
        let gemini = "gemini-4-hydrogen-low";
        assert_eq!(
            found(&usage(0.0, 0.5, 1.0), gemini).as_deref(),
            Some("gemini-5h")
        );
        assert_eq!(
            found(&usage(0.0, 0.0, 1.0), gemini).as_deref(),
            Some("gemini-weekly")
        );
        assert_eq!(found(&usage(0.2, 0.5, 0.0), gemini), None);
        let claude = "claude-sonnet-5-5-low";
        assert_eq!(
            found(&usage(0.0, 0.0, 0.0), claude).as_deref(),
            Some("3p-5h")
        );
        assert_eq!(found(&json!({"command": null}), gemini), None);
    }

    #[test]
    fn the_event_carries_the_reset_or_admits_there_is_none() {
        let usage = usage(0.0, 0.5, 1.0);
        let event = rejected_event(exhausted_bucket(&usage, None, 0.0), "quota");
        assert_eq!(event.payload["resets_at_epoch"], json!(1_797_988_441.0));
        assert_eq!(event.payload["limit_type"], "five_hour");
        let event = rejected_event(None, "quota");
        assert_eq!(event.payload["resets_at_epoch"], Value::Null);
        assert_eq!(event.payload["status"], "rejected");
    }
}
