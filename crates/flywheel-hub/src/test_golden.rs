use std::path::{Path, PathBuf};

pub(crate) fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

pub(crate) const TRANSCRIPTS: &[(&str, bool)] = &[
    ("claude-usage.jsonl", false),
    ("claude-tools.jsonl", false),
    ("claude-edge-cases.jsonl", false),
    ("codex-rollout.jsonl", true),
];

pub(crate) fn assert_golden(name: &str, actual: &str) {
    let path = fixture("golden").join(name);
    if std::env::var_os("FW_HUB_BLESS").is_some() {
        std::fs::write(&path, actual).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("cannot read golden {}: {e}", path.display()));
    assert!(
        actual == want,
        "{name} differs from its golden file\n--- want\n{want}\n--- got\n{actual}"
    );
}
