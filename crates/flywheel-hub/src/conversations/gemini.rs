use super::*;
use crate::agentlog::JsonlTail;

const MAX_HISTORY_BYTES: u64 = 16 * 1024 * 1024;

pub fn list(home: &Path, folder: &Path, limit: usize) -> Vec<Conversation> {
    let mut found: Vec<Conversation> = Vec::new();
    let Ok(file) = std::fs::File::open(home.join("history.jsonl")) else {
        return found;
    };
    for line in BufReader::new(file.take(MAX_HISTORY_BYTES)).lines() {
        let Ok(line) = line else { break };
        let Ok(row) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let text = |key: &str| row.get(key).and_then(Value::as_str);
        let (Some(id), Some(workspace)) = (text("conversationId"), text("workspace")) else {
            continue;
        };
        if Path::new(workspace) != folder || found.iter().any(|c| c.id == id) {
            continue;
        }
        let Some(prompt) = text("display").filter(|p| !p.trim_start().starts_with('/')) else {
            continue;
        };
        let Some(path) = agent::gemini::transcript(home, id) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        found.push(Conversation {
            id: id.to_owned(),
            kind: SessionKind::Gemini,
            modified: modified.into(),
            title: None,
            prompt: one_line(prompt),
            bytes: meta.len(),
        });
    }
    found.sort_by(|a, b| b.modified.cmp(&a.modified));
    found.truncate(limit);
    found
}

pub fn last_reply(path: &Path) -> Option<String> {
    let mut last = None;
    JsonlTail::new(path.to_path_buf())
        .read(None, &mut |read| {
            let agentlog::Read::Line { bytes, start } = read else {
                return;
            };
            let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
                return;
            };
            for event in agentlog::parse(Format::Gemini, &value, start).events {
                if let Event::Text { role, parts, .. } = event {
                    last = (role == Role::Assistant)
                        .then(|| parts.into_iter().map(|p| p.text).collect::<String>());
                }
            }
        })
        .ok();
    last.filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "3e7043a5-65fe-47b0-beeb-e65c36376721";

    #[test]
    fn history_lists_a_folders_conversations_once_by_their_first_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let logs = home.join(format!("brain/{ID}/.system_generated/logs"));
        std::fs::create_dir_all(&logs).unwrap();
        std::fs::copy(
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/agy/subagent-parent.full.jsonl"
            ),
            logs.join("transcript_full.jsonl"),
        )
        .unwrap();
        let row = |display: &str, workspace: &str, id: &str| {
            serde_json::json!({ "display": display, "timestamp": 1, "workspace": workspace,
                                "conversationId": id })
            .to_string()
        };
        let rows = [
            row("/mcp", "/r", ID),
            row("first ask", "/r", ID),
            row("second ask", "/r", ID),
            row("elsewhere", "/other", ID),
            row("gone", "/r", "1fe2ab24-bf1d-4bfe-87fa-f29b54d74745"),
        ];
        std::fs::write(home.join("history.jsonl"), rows.join("\n")).unwrap();
        let found = list(home, Path::new("/r"), 10);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, ID);
        assert_eq!(found[0].prompt.as_deref(), Some("first ask"));
        let path = agent::gemini::transcript(home, ID).unwrap();
        assert_eq!(last_reply(&path).as_deref(), Some("DONE"));
    }
}
