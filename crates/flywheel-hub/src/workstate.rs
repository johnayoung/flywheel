//! A session's saved working state (the `save_state` tool): what only its
//! agent knows about the work (decisions taken, what is in flight, what
//! comes next), kept by the hub as one snapshot that each save replaces.
//! Notes files an agent appends to grow until they are cut on read; this
//! stays the size of the current state. The hub says it again after each
//! compaction, and a successor (handoff or replacement) inherits it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Longest saved state (characters).
pub const MAX_CHARS: usize = 6000;
/// Most past saves read back at once.
pub const HISTORY_MAX: usize = 20;

/// The snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkState {
    pub text: String,
    /// The session that saved it (its name): a successor's names its
    /// predecessor until it saves its own.
    pub by: String,
    pub at: DateTime<Utc>,
}

/// `text` as a snapshot to save, or why not.
pub fn validate(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("text is empty (no arguments reads your saved state)".into());
    }
    let chars = text.chars().count();
    if chars > MAX_CHARS {
        return Err(format!(
            "{chars} characters, at most {MAX_CHARS}: keep only the current state (decisions, \
             in flight, next), not its history; what git, the board, or your rulings hold is \
             not needed here"
        ));
    }
    Ok(text.to_owned())
}

/// How long ago `at` was, in words ("4 min ago").
pub fn ago(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - at).num_seconds().max(0);
    match secs {
        0..=59 => "just now".to_owned(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86_399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_is_trimmed_and_bounded() {
        assert_eq!(validate("  next: land M2 \n").unwrap(), "next: land M2");
        assert!(validate(" ").is_err());
        let long = "x".repeat(MAX_CHARS + 1);
        assert!(validate(&long).unwrap_err().contains("at most 6000"));
        assert!(validate(&"x".repeat(MAX_CHARS)).is_ok());
    }

    #[test]
    fn ages_read_in_words() {
        let now = Utc::now();
        assert_eq!(ago(now, now), "just now");
        assert_eq!(ago(now - chrono::Duration::minutes(4), now), "4 min ago");
        assert_eq!(ago(now - chrono::Duration::hours(3), now), "3 h ago");
        assert_eq!(ago(now - chrono::Duration::days(2), now), "2 d ago");
    }
}
