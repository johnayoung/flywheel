use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RECEIPT_KEY: &str = "triage_receipt";

pub const SPEC_FENCE_OPEN: &str = "```flywheel";
pub const SPEC_FENCE_CLOSE: &str = "```";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageReceipt {
    pub command: String,
    pub exit_code: i64,
    pub base_sha: String,
    pub content_hash: String,
}

pub fn py_splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !is_break {
            continue;
        }
        lines.push(&text[start..idx]);
        let mut next = idx + ch.len_utf8();
        if ch == '\r'
            && let Some(&(nidx, '\n')) = chars.peek()
        {
            chars.next();
            next = nidx + 1;
        }
        start = next;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub fn strip_spec_block(body: &str) -> String {
    let lines = py_splitlines(body);
    let Some(open_idx) = lines.iter().position(|l| l.trim() == SPEC_FENCE_OPEN) else {
        return body.trim().to_string();
    };
    let close_idx = lines
        .iter()
        .skip(open_idx + 1)
        .position(|l| l.trim() == SPEC_FENCE_CLOSE)
        .map(|offset| open_idx + 1 + offset);
    let remaining: Vec<&str> = match close_idx {
        Some(close) => lines[..open_idx]
            .iter()
            .chain(lines[close + 1..].iter())
            .copied()
            .collect(),
        None => lines[..open_idx].to_vec(),
    };
    remaining.join("\n").trim().to_string()
}

pub fn content_hash(title: &str, body: &str) -> String {
    let human = strip_spec_block(body);
    let material = format!("{}\n{}", title.trim(), py_splitlines(&human).join("\n"));
    hex::encode(Sha256::digest(material.as_bytes()))
}

fn non_empty_str(value: &Value, key: &str) -> Option<String> {
    let text = value.get(key)?.as_str()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(text.to_string())
}

pub fn parse_receipt(value: &Value) -> Option<TriageReceipt> {
    if !value.is_object() {
        return None;
    }
    let command = non_empty_str(value, "command")?;
    let exit_code = value.get("exit_code")?.as_i64()?;
    let base_sha = non_empty_str(value, "base_sha")?;
    let content_hash = non_empty_str(value, "content_hash")?;
    Some(TriageReceipt {
        command,
        exit_code,
        base_sha,
        content_hash,
    })
}

pub fn is_fail_first(receipt: &TriageReceipt) -> bool {
    receipt.exit_code != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sha256_hex(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }

    #[test]
    fn splitlines_matches_python_boundaries() {
        assert_eq!(py_splitlines("a\nb\r\nc\rd"), ["a", "b", "c", "d"]);
        assert_eq!(py_splitlines("a\n"), ["a"]);
        assert_eq!(py_splitlines("a\n\n"), ["a", ""]);
        assert_eq!(py_splitlines(""), Vec::<&str>::new());
        assert_eq!(py_splitlines("x\u{2028}y\u{85}z"), ["x", "y", "z"]);
    }

    #[test]
    fn strip_removes_block_and_normalizes_boundaries() {
        let body = "Prose here.\n\n```flywheel\n{\"goal\": \"x\"}\n```\n\nAfter.\n";
        assert_eq!(strip_spec_block(body), "Prose here.\n\n\nAfter.");
        assert_eq!(strip_spec_block("  no block \n"), "no block");
        assert_eq!(
            strip_spec_block("Prose.\n\n```flywheel\n{\"goal\": \"x\"}"),
            "Prose."
        );
        assert_eq!(strip_spec_block("P\n  ```flywheel  \n{}\n ``` \nQ"), "P\nQ");
    }

    #[test]
    fn content_hash_is_stable_across_block_embedding() {
        let title = "Fix the widget";
        let prose = "Widget drops retries.";
        let embedded = format!("{prose}\n\n```flywheel\n{{\"triage_receipt\": {{}}}}\n```");
        assert_eq!(content_hash(title, prose), content_hash(title, &embedded));
        assert_eq!(
            content_hash(title, prose),
            sha256_hex("Fix the widget\nWidget drops retries.")
        );
        assert_ne!(content_hash("Other", prose), content_hash(title, prose));
        assert_eq!(content_hash("  t  ", "  b  "), sha256_hex("t\nb"));
    }

    #[test]
    fn parse_receipt_requires_all_four_well_typed_fields() {
        let good = json!({
            "command": "uv run pytest",
            "exit_code": 1,
            "base_sha": "abc123",
            "content_hash": "deadbeef",
        });
        let receipt = parse_receipt(&good).expect("well-formed");
        assert_eq!(receipt.command, "uv run pytest");
        assert_eq!(receipt.exit_code, 1);
        assert_eq!(receipt.base_sha, "abc123");
        assert_eq!(receipt.content_hash, "deadbeef");
        assert!(is_fail_first(&receipt));

        let mut passing = good.clone();
        passing["exit_code"] = json!(0);
        assert!(!is_fail_first(&parse_receipt(&passing).unwrap()));

        for (key, bad) in [
            ("command", json!("")),
            ("command", json!(3)),
            ("exit_code", json!("nonzero")),
            ("exit_code", json!(true)),
            ("exit_code", json!(1.5)),
            ("base_sha", json!("   ")),
            ("content_hash", json!(null)),
        ] {
            let mut broken = good.clone();
            broken[key] = bad;
            assert!(parse_receipt(&broken).is_none(), "{key} must reject");
        }
        let mut missing = good.clone();
        missing.as_object_mut().unwrap().remove("base_sha");
        assert!(parse_receipt(&missing).is_none());
        assert!(parse_receipt(&json!("not an object")).is_none());
        assert!(parse_receipt(&json!([1])).is_none());
    }
}
