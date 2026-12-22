pub mod claude;
pub mod codex;
pub mod gemini;

use crate::agent::{self, SessionKind};
use crate::agentlog::{self, Event, Format, Role};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

pub const DEFAULT_LIMIT: usize = 30;
pub const MAX_LIMIT: usize = 200;
const HEAD_BYTES: u64 = 1024 * 1024;
const MAX_TITLE_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conversation {
    pub id: String,
    pub kind: SessionKind,
    pub modified: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    pub bytes: u64,
}

fn head_lines(path: &Path) -> Vec<Value> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut reader = BufReader::new(file.take(agentlog::MAX_LINE_BYTES as u64));
    let mut lines = Vec::new();
    let mut read = 0u64;
    let mut buf = Vec::new();
    while read < HEAD_BYTES {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => read += n as u64,
        }
        if let Ok(value) = serde_json::from_slice::<Value>(&buf) {
            lines.push(value);
        }
    }
    lines
}

fn one_line(text: &str) -> Option<String> {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return None;
    }
    if flat.chars().count() <= MAX_TITLE_CHARS {
        return Some(flat);
    }
    let mut cut: String = flat.chars().take(MAX_TITLE_CHARS - 1).collect();
    cut.push('…');
    Some(cut)
}

fn typed_prompt(text: &str) -> bool {
    let text = text.trim_start();
    !text.is_empty() && !text.starts_with('<') && !text.starts_with("# AGENTS.md instructions")
}

fn first_prompt(format: Format, lines: &[Value]) -> Option<String> {
    lines.iter().enumerate().find_map(|(at, value)| {
        if value.get("isMeta").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        agentlog::parse(format, value, at as u64)
            .events
            .into_iter()
            .find_map(|event| match event {
                Event::Text {
                    role: Role::User,
                    parts,
                    ..
                } => {
                    let text: Vec<&str> = parts.iter().map(|p| p.text.as_str()).collect();
                    let text = text.join("\n");
                    typed_prompt(&text).then(|| one_line(&text)).flatten()
                }
                _ => None,
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    fn write(path: &Path, lines: &[Value], age_secs: u64) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(path, text).unwrap();
        let when = SystemTime::now() - Duration::from_secs(age_secs);
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(when)
            .unwrap();
    }

    fn claude_user(id: &str, text: &str) -> Value {
        serde_json::json!({
            "type": "user", "uuid": id, "sessionId": "s",
            "message": { "role": "user", "content": text }
        })
    }

    #[test]
    fn claude_conversations_are_listed_newest_first_with_their_title_or_prompt() {
        let config = tempfile::tempdir().unwrap();
        let folder = Path::new("/home/me/code/app");
        let dir = config
            .path()
            .join("projects")
            .join(agent::claude::project_dir_name(folder));
        let a = "11111111-1111-4111-8111-111111111111";
        let b = "22222222-2222-4222-8222-222222222222";
        let empty = "33333333-3333-4333-8333-333333333333";
        write(
            &dir.join(format!("{a}.jsonl")),
            &[
                serde_json::json!({"type": "user", "uuid": "m", "isMeta": true,
                    "message": {"role": "user", "content": "Caveat: meta"}}),
                claude_user("c", "<command-name>/clear</command-name>"),
                claude_user("u", "Fix   the\nflaky test"),
            ],
            300,
        );
        write(
            &dir.join(format!("{b}.jsonl")),
            &[
                claude_user("u", "Add a CLI"),
                serde_json::json!({"type": "ai-title", "aiTitle": "CLI work"}),
                serde_json::json!({"type": "custom-title", "customTitle": "my cli"}),
            ],
            10,
        );
        write(
            &dir.join(format!("{empty}.jsonl")),
            &[serde_json::json!({"type": "file-history-snapshot"})],
            1,
        );
        let list = claude::list(config.path(), folder, 10);
        let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, [b, a]);
        assert_eq!(list[0].title.as_deref(), Some("my cli"));
        assert_eq!(list[0].prompt.as_deref(), Some("Add a CLI"));
        assert_eq!(list[1].title, None);
        assert_eq!(list[1].prompt.as_deref(), Some("Fix the flaky test"));
        assert_eq!(claude::list(config.path(), folder, 1).len(), 1);
        assert!(claude::list(config.path(), Path::new("/elsewhere"), 10).is_empty());
    }

    #[test]
    fn codex_conversations_are_the_rollouts_of_the_folder() {
        let home = tempfile::tempdir().unwrap();
        let folder = Path::new("/home/me/code/app");
        let rollout = |day: &str, id: &str, cwd: &str, age: u64| {
            let path = home
                .path()
                .join("sessions")
                .join(day)
                .join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
            write(
                &path,
                &[
                    serde_json::json!({"type": "session_meta",
                        "payload": {"id": id, "cwd": cwd, "base_instructions": {"text": "x"}}}),
                    serde_json::json!({"type": "response_item", "payload": {"type": "message",
                        "role": "user", "content": [{"type": "input_text",
                        "text": "# AGENTS.md instructions for /home/me/code/app"}]}}),
                    serde_json::json!({"type": "response_item", "payload": {"type": "message",
                        "role": "user", "content": [{"type": "input_text",
                        "text": "<environment_context>cwd</environment_context>"}]}}),
                    serde_json::json!({"type": "response_item", "payload": {"type": "message",
                        "role": "user", "content": [{"type": "input_text",
                        "text": format!("task {id}")}]}}),
                ],
                age,
            );
        };
        let old = "0190a000-0000-7000-8000-000000000001";
        let new = "0190a000-0000-7000-8000-000000000002";
        let other = "0190a000-0000-7000-8000-000000000003";
        rollout("2026/01/01", old, "/home/me/code/app", 500);
        rollout("2026/01/02", new, "/home/me/code/app", 5);
        rollout("2026/01/02", other, "/home/me/code/other", 1);
        let list = codex::list(home.path(), folder, 10);
        let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, [new, old]);
        assert_eq!(list[0].prompt.as_deref(), Some(&*format!("task {new}")));
    }

    #[test]
    fn long_prompts_are_cut_on_one_line() {
        let long = "word ".repeat(100);
        let cut = one_line(&long).unwrap();
        assert_eq!(cut.chars().count(), MAX_TITLE_CHARS);
        assert!(cut.ends_with('…'));
        assert_eq!(one_line(" \n "), None);
    }
}
