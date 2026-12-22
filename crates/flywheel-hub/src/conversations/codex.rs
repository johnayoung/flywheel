use super::*;

const MAX_ROLLOUTS_SCANNED: usize = 4000;

pub fn list(codex_home: &Path, folder: &Path, limit: usize) -> Vec<Conversation> {
    let mut found = Vec::new();
    let mut scanned = 0;
    for day in newest_days(&codex_home.join("sessions")) {
        let Ok(entries) = std::fs::read_dir(&day) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
            })
            .collect();
        files.sort_unstable_by(|a, b| b.cmp(a));
        for path in files {
            if found.len() >= limit || scanned >= MAX_ROLLOUTS_SCANNED {
                break;
            }
            scanned += 1;
            if let Some(conversation) = conversation(&path, folder) {
                found.push(conversation);
            }
        }
        if found.len() >= limit || scanned >= MAX_ROLLOUTS_SCANNED {
            break;
        }
    }
    found.sort_by(|a, b| b.modified.cmp(&a.modified));
    found
}

fn newest_days(sessions: &Path) -> Vec<PathBuf> {
    let subdirs = |dir: &Path| -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort_unstable_by(|a, b| b.cmp(a));
        dirs
    };
    subdirs(sessions)
        .into_iter()
        .flat_map(|year| subdirs(&year))
        .flat_map(|month| subdirs(&month))
        .take(agent::codex::MAX_ROLLOUT_DAYS)
        .collect()
}

fn conversation(path: &Path, folder: &Path) -> Option<Conversation> {
    let meta = std::fs::metadata(path).ok()?;
    let lines = head_lines(path);
    let session = lines
        .first()
        .filter(|v| v.get("type").and_then(Value::as_str) == Some("session_meta"))?
        .get("payload")?;
    let cwd = session.get("cwd").and_then(Value::as_str)?;
    if Path::new(cwd) != folder {
        return None;
    }
    let id = session.get("id").and_then(Value::as_str)?;
    if !agent::is_conversation_id(id) {
        return None;
    }
    let prompt = first_prompt(Format::Codex, &lines);
    prompt.as_ref()?;
    Some(Conversation {
        id: id.to_owned(),
        kind: SessionKind::Codex,
        modified: meta.modified().ok()?.into(),
        title: None,
        prompt,
        bytes: meta.len(),
    })
}
