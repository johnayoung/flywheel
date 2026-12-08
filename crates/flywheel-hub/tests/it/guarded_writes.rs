use std::path::{Path, PathBuf};

const LIFECYCLE_TABLES: [&str; 3] = ["specs", "spec_tasks", "spec_reviews"];
const GUARDS: [&str; 5] = ["state", "session_id", "head", "start_id", "reviewer_id"];

struct Update {
    at: String,
    sql: String,
}

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && path.file_name().is_some_and(|n| n != "tests.rs")
        {
            out.push(path);
        }
    }
}

fn literal_from(text: &str, start: usize) -> String {
    let mut out = String::new();
    let mut chars = text[start..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => break,
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(if next == '\n' { ' ' } else { next });
                }
            }
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn updates(root: &Path) -> Vec<Update> {
    let mut files = Vec::new();
    sources(root, &mut files);
    let mut out = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (at, _) in text.match_indices("\"UPDATE ") {
            let sql = literal_from(&text, at + 1);
            let table = sql.split_whitespace().nth(1).unwrap_or_default();
            if !LIFECYCLE_TABLES.contains(&table) {
                continue;
            }
            let line = text[..at].matches('\n').count() + 1;
            let shown = file
                .strip_prefix(root)
                .unwrap_or(&file)
                .display()
                .to_string();
            out.push(Update {
                at: format!("src/{shown}:{line}"),
                sql,
            });
        }
    }
    out
}

fn guarded(sql: &str) -> bool {
    let Some((_, filter)) = sql.split_once(" WHERE ") else {
        return false;
    };
    filter
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .any(|word| GUARDS.contains(&word))
}

#[test]
fn every_spec_lifecycle_write_is_guarded_by_what_its_caller_saw() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let found = updates(&root);
    assert!(
        found.len() >= 25,
        "found only {} UPDATE statements on {LIFECYCLE_TABLES:?} under {}: the scan no longer \
         sees them, fix the scan before trusting it",
        found.len(),
        root.display()
    );
    let unguarded: Vec<String> = found
        .iter()
        .filter(|u| !guarded(&u.sql))
        .map(|u| format!("{}: {}", u.at, u.sql))
        .collect();
    assert!(
        unguarded.is_empty(),
        "these UPDATEs on {LIFECYCLE_TABLES:?} write by key alone:\n  {}\n\nThe row may have \
         moved on since its caller read it (stale read-then-write was the most common class of \
         review finding in the spec flow). Put what the caller saw into the WHERE, as one of \
         {GUARDS:?} (for example `AND state = ?n AND session_id = ?m`), return whether a row \
         changed, and make the caller act on false the way move_task and move_checked callers \
         do.",
        unguarded.join("\n  ")
    );
}

#[test]
fn the_guard_scan_sees_through_continuations_and_rejects_key_only_writes() {
    let text = "c.execute(\"UPDATE spec_tasks SET a = ?3 \\\n    WHERE spec_id = ?1 AND task_id = ?2\", p)";
    let at = text.find("\"UPDATE").unwrap();
    let sql = literal_from(text, at + 1);
    assert_eq!(
        sql,
        "UPDATE spec_tasks SET a = ?3 WHERE spec_id = ?1 AND task_id = ?2"
    );
    assert!(!guarded(&sql));
    assert!(guarded(&format!("{sql} AND state = ?4")));
    assert!(!guarded("UPDATE specs SET state = ?2"));
    assert!(!guarded(
        "UPDATE specs SET x = 1 WHERE id = ?1 AND version = 2"
    ));
    assert!(guarded(
        "UPDATE specs SET x = 1 WHERE id = ?1 AND session_id IS ?2"
    ));
}
