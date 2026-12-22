use super::*;

pub fn list(config_dir: &Path, folder: &Path, limit: usize) -> Vec<Conversation> {
    let dir = config_dir
        .join("projects")
        .join(agent::claude::project_dir_name(folder));
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<(DateTime<Utc>, u64, String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            let id = path
                .file_name()?
                .to_str()?
                .strip_suffix(".jsonl")?
                .to_owned();
            if !agent::is_conversation_id(&id) {
                return None;
            }
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((meta.modified().ok()?.into(), meta.len(), id, path))
        })
        .collect();
    files.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .filter_map(|(modified, bytes, id, path)| {
            let (title, prompt) = head(&path);
            (title.is_some() || prompt.is_some()).then_some(Conversation {
                id,
                kind: SessionKind::Claude,
                modified,
                title,
                prompt,
                bytes,
            })
        })
        .take(limit)
        .collect()
}

fn head(path: &Path) -> (Option<String>, Option<String>) {
    let lines = head_lines(path);
    let mut custom = None;
    let mut summary = None;
    for value in &lines {
        let text = |key: &str| value.get(key).and_then(Value::as_str).and_then(one_line);
        match value.get("type").and_then(Value::as_str) {
            Some("custom-title") => custom = text("customTitle").or(custom),
            Some("ai-title") => summary = text("aiTitle").or(summary),
            Some("summary") => summary = text("summary").or(summary),
            _ => {}
        }
    }
    (custom.or(summary), first_prompt(Format::Claude, &lines))
}
