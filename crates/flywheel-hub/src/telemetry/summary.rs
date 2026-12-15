use serde_json::Value;

pub const SUMMARY_CAP: usize = 200;

pub const ENDING_CAP: usize = 1500;

pub const ASK_TEXT_CAP: usize = 1000;

pub const QUESTION_CAP: usize = 400;

pub const CONTEXT_CAP: usize = 4000;

const TELLING: &[&str] = &[
    "command",
    "file_path",
    "notebook_path",
    "path",
    "pattern",
    "query",
    "url",
    "description",
    "subject",
    "skill",
    "taskId",
    "prompt",
    "name",
];

pub fn text(raw: &str) -> String {
    capped(raw, SUMMARY_CAP)
}

pub fn capped(raw: &str, cap: usize) -> String {
    let head: String = raw.chars().take(cap * 8).collect();
    let scrubbed = crate::activity::redact(&head);
    let mut out = String::with_capacity(scrubbed.len().min(cap * 4));
    let mut gap = false;
    for c in scrubbed.chars() {
        if c.is_whitespace() || c.is_control() {
            gap = !out.is_empty();
        } else {
            if gap {
                out.push(' ');
                gap = false;
            }
            out.push(c);
        }
    }
    if out.chars().count() > cap {
        let mut cut: String = out.chars().take(cap - 1).collect();
        cut.push('\u{2026}');
        return cut;
    }
    out
}

pub fn block(raw: &str, cap: usize) -> Option<String> {
    let total = raw.chars().count();
    let head: String = raw.chars().take(cap * 2).collect();
    let scrubbed = crate::activity::redact(&head);
    let mut out = String::with_capacity(scrubbed.len().min(cap * 4));
    let mut blank = 0;
    for line in scrubbed.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(line);
    }
    if out.is_empty() {
        return None;
    }
    if out.chars().count() > cap || total > cap * 2 {
        let mut cut: String = out.chars().take(cap - 1).collect();
        cut.truncate(cut.trim_end().len());
        cut.push('\u{2026}');
        return Some(cut);
    }
    Some(out)
}

pub fn ending(raw: &str) -> Option<String> {
    let total = raw.chars().count();
    let skip = total.saturating_sub(ENDING_CAP);
    let tail: String = raw.chars().skip(skip).collect();
    let scrubbed = crate::activity::redact(&tail);
    let mut out = String::with_capacity(scrubbed.len());
    let mut blank = 0;
    for line in scrubbed.lines() {
        let line = line.trim_end();
        if line.trim().is_empty() {
            blank += 1;
            continue;
        }
        if !out.is_empty() {
            out.push_str(if blank > 0 { "\n\n" } else { "\n" });
        }
        blank = 0;
        out.push_str(line);
    }
    if out.is_empty() {
        return None;
    }
    Some(if skip > 0 {
        format!("\u{2026}{out}")
    } else {
        out
    })
}

pub fn tool(name: &str, input: &Value) -> Option<String> {
    let parsed;
    let input = match input {
        Value::String(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(value @ Value::Object(_)) => {
                parsed = value;
                &parsed
            }
            _ => return some(text(first_line(raw))),
        },
        other => other,
    };
    let str_of = |key: &str| input.get(key).and_then(Value::as_str);
    let line = match name {
        "Grep" | "Glob" => match (str_of("pattern"), str_of("path")) {
            (Some(pattern), Some(path)) => format!("{pattern} in {path}"),
            (Some(pattern), None) => pattern.to_owned(),
            _ => return None,
        },
        "shell" | "local_shell" | "exec_command" | "shell_command" => match input.get("command") {
            Some(Value::Array(argv)) => argv
                .iter()
                .filter_map(Value::as_str)
                .next_back()
                .unwrap_or_default()
                .to_owned(),
            Some(Value::String(command)) => command.clone(),
            _ => str_of("cmd")?.to_owned(),
        },
        "apply_patch" => patch_files(str_of("input").or_else(|| str_of("patch"))?),
        "Bash" if input.get("run_in_background") == Some(&Value::Bool(true)) => {
            let command: String = first_line(str_of("command")?)
                .chars()
                .take(SUMMARY_CAP.saturating_sub(4))
                .collect();
            format!("{} &", command.trim_end())
        }
        _ => TELLING.iter().find_map(|key| str_of(key))?.to_owned(),
    };
    some(text(&line))
}

fn some(line: String) -> Option<String> {
    (!line.is_empty()).then_some(line)
}

fn first_line(raw: &str) -> &str {
    raw.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
}

fn patch_files(patch: &str) -> String {
    let files: Vec<&str> = patch
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("*** ")?;
            let (verb, path) = rest.split_once(" File: ")?;
            matches!(verb, "Update" | "Add" | "Delete").then_some(path.trim())
        })
        .collect();
    if files.is_empty() {
        first_line(patch).to_owned()
    } else {
        files.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_summary_is_one_capped_line() {
        assert_eq!(text("  cargo   test\n -p hub "), "cargo test -p hub");
        let long = text(&"x".repeat(900));
        assert_eq!(long.chars().count(), SUMMARY_CAP);
        assert!(long.ends_with('\u{2026}'));
    }

    #[test]
    fn a_block_keeps_its_head_and_its_lines() {
        let markdown = "Plan:\n\n- **one**\n  - nested\n\n\n```\ncode\n```\n";
        assert_eq!(
            block(markdown, CONTEXT_CAP).as_deref(),
            Some("Plan:\n\n- **one**\n  - nested\n\n```\ncode\n```")
        );
        let long = format!("Start here.\n{}", "word ".repeat(2000));
        let cut = block(&long, CONTEXT_CAP).unwrap();
        assert!(cut.starts_with("Start here.\nword"), "{cut}");
        assert!(cut.ends_with('\u{2026}'), "{cut}");
        assert!(cut.chars().count() <= CONTEXT_CAP);
        assert_eq!(block(" \n\t\n", CONTEXT_CAP), None);
        let secret = block("Use API_KEY=hunter2hunter2 here.\nThen go.", CONTEXT_CAP).unwrap();
        assert!(!secret.contains("hunter2hunter2"), "{secret}");
        assert!(secret.ends_with("\nThen go."), "{secret}");
    }

    #[test]
    fn a_capped_line_holds_more_than_a_summary() {
        let headline = format!("{} end?", "word ".repeat(150));
        let line = capped(&headline, ASK_TEXT_CAP);
        assert!(line.ends_with("end?"), "{line}");
        assert!(!line.contains('\u{2026}'));
        assert!(capped(&"x".repeat(5000), ASK_TEXT_CAP).ends_with('\u{2026}'));
    }

    #[test]
    fn secrets_never_reach_a_summary() {
        let line = tool(
            "Bash",
            &json!({"command": "curl -H 'Authorization: Bearer sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789' https://x.test && API_KEY=hunter2hunter2 ./run"}),
        )
        .unwrap();
        assert!(!line.contains("sk-ant-api03"), "{line}");
        assert!(!line.contains("hunter2hunter2"), "{line}");
        assert!(line.contains("curl"), "{line}");
    }

    #[test]
    fn each_tool_says_what_it_acts_on() {
        assert_eq!(
            tool(
                "Read",
                &json!({"file_path": "/repo/src/main.rs", "limit": 20})
            )
            .as_deref(),
            Some("/repo/src/main.rs")
        );
        assert_eq!(
            tool("Grep", &json!({"pattern": "fn main", "path": "src"})).as_deref(),
            Some("fn main in src")
        );
        assert_eq!(
            tool(
                "Agent",
                &json!({"description": "Map the routes", "prompt": "long"})
            )
            .as_deref(),
            Some("Map the routes")
        );
        assert_eq!(
            tool("mcp__x__do", &json!({"query": "hello"})).as_deref(),
            Some("hello")
        );
        assert_eq!(tool("Odd", &json!({"count": 3})), None);
    }

    #[test]
    fn codex_calls_are_read_from_their_argument_strings() {
        let shell = tool(
            "shell",
            &Value::String(r#"{"command":["bash","-lc","cargo fmt --check"]}"#.into()),
        );
        assert_eq!(shell.as_deref(), Some("cargo fmt --check"));
        let patch = tool(
            "apply_patch",
            &json!({"input": "*** Begin Patch\n*** Update File: src/a.rs\n@@\n*** Add File: b.rs\n"}),
        );
        assert_eq!(patch.as_deref(), Some("src/a.rs, b.rs"));
    }
}
