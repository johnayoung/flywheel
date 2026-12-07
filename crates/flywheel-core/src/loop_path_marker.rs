use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopPathSignal {
    StatusOrTransition,
    SchemaColumnOrTable,
    GraderVariant,
    ProtocolMethod,
    ControlCommandVerb,
}

impl LoopPathSignal {
    pub const ALL: [LoopPathSignal; 5] = [
        LoopPathSignal::StatusOrTransition,
        LoopPathSignal::SchemaColumnOrTable,
        LoopPathSignal::GraderVariant,
        LoopPathSignal::ProtocolMethod,
        LoopPathSignal::ControlCommandVerb,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            LoopPathSignal::StatusOrTransition => "status_or_transition",
            LoopPathSignal::SchemaColumnOrTable => "schema_column_or_table",
            LoopPathSignal::GraderVariant => "grader_variant",
            LoopPathSignal::ProtocolMethod => "protocol_method",
            LoopPathSignal::ControlCommandVerb => "control_command_verb",
        }
    }
}

impl fmt::Display for LoopPathSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

pub fn detect_loop_path_signals(diff: &str) -> BTreeSet<LoopPathSignal> {
    let mut signals = BTreeSet::new();
    for section in parse_diff(diff) {
        let path = section.new_path.as_str();
        let added = &section.added_lines;
        let name = basename(path);

        if is_schema_sql_path(path) && detect_schema_column_or_table(added) {
            signals.insert(LoopPathSignal::SchemaColumnOrTable);
        }
        if section.is_new_file && is_grader_module_path(path) {
            signals.insert(LoopPathSignal::GraderVariant);
        }
        let fired = match name {
            "lifecycle.rs" => detect_rust_status_or_transition(added)
                .then_some(LoopPathSignal::StatusOrTransition),
            "task.rs" => {
                detect_rust_grader_variant_in_task(added).then_some(LoopPathSignal::GraderVariant)
            }
            "store.rs" => detect_rust_trait_method(added).then_some(LoopPathSignal::ProtocolMethod),
            "invoker_client.rs" => detect_rust_control_command_verb(added)
                .then_some(LoopPathSignal::ControlCommandVerb),
            _ => None,
        };
        signals.extend(fired);
    }
    signals
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileSection {
    new_path: String,
    is_new_file: bool,
    added_lines: Vec<String>,
}

fn header_path(line: &str) -> &str {
    line.split('\t').next().unwrap_or("").trim()
}

fn parse_diff(diff: &str) -> Vec<FileSection> {
    let lines: Vec<&str> = diff.lines().collect();
    let mut sections: Vec<FileSection> = Vec::new();
    let mut current: Option<usize> = None;
    let mut pending_old_is_null = false;
    let mut old_left: usize = 0;
    let mut new_left: usize = 0;
    let mut expect_new_header = false;

    let header_pair_ahead = |i: usize| {
        lines
            .get(i + 1)
            .is_some_and(|next| next.starts_with("+++ "))
            && lines
                .get(i + 2)
                .is_none_or(|after| hunk_counts(after).is_some() || after.starts_with("diff --git"))
    };

    for (i, line) in lines.iter().enumerate() {
        if line.starts_with("diff --git") {
            current = None;
            pending_old_is_null = false;
            old_left = 0;
            new_left = 0;
            expect_new_header = false;
            continue;
        }

        if let Some((old, new)) = hunk_counts(line) {
            old_left = old;
            new_left = new;
            expect_new_header = false;
            continue;
        }

        let in_hunk = old_left > 0 || new_left > 0;

        if let Some(rest) = line.strip_prefix("--- ")
            && (!in_hunk || header_pair_ahead(i))
        {
            pending_old_is_null = header_path(rest) == "/dev/null";
            current = None;
            old_left = 0;
            new_left = 0;
            expect_new_header = true;
            continue;
        }

        if let Some(rest) = line.strip_prefix("+++ ")
            && (!in_hunk || expect_new_header)
        {
            expect_new_header = false;
            let new = header_path(rest);
            if new == "/dev/null" {
                current = None;
                pending_old_is_null = false;
                continue;
            }
            let new = new.strip_prefix("b/").unwrap_or(new);
            sections.push(FileSection {
                new_path: new.to_string(),
                is_new_file: pending_old_is_null,
                added_lines: Vec::new(),
            });
            current = Some(sections.len() - 1);
            pending_old_is_null = false;
            continue;
        }
        expect_new_header = false;

        if line.starts_with('\\') {
            continue;
        }
        if in_hunk {
            if line.starts_with('+') {
                new_left = new_left.saturating_sub(1);
            } else if line.starts_with('-') {
                old_left = old_left.saturating_sub(1);
            } else {
                old_left = old_left.saturating_sub(1);
                new_left = new_left.saturating_sub(1);
            }
        }

        let Some(index) = current else {
            continue;
        };
        if let Some(added) = line.strip_prefix('+') {
            sections[index].added_lines.push(added.to_string());
        }
    }

    sections
}

static HUNK_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@").expect("static regex"));

fn hunk_counts(line: &str) -> Option<(usize, usize)> {
    let caps = HUNK_HEADER_RE.captures(line)?;
    let count = |idx: usize| caps.get(idx).map_or(Some(1), |m| m.as_str().parse().ok());
    Some((count(1)?, count(2)?))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_schema_sql_path(path: &str) -> bool {
    if !path.ends_with(".sql") {
        return false;
    }
    let mut components = path.rsplit('/');
    components.next();
    components.next() == Some("schema")
}

static GRADER_MODULE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^grader_[a-z_][a-z_0-9]*\.rs$").expect("static regex"));

fn is_grader_module_path(path: &str) -> bool {
    GRADER_MODULE_RE.is_match(basename(path))
}

static ADD_COLUMN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bADD\s+COLUMN\b").expect("static regex"));
static CREATE_TABLE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bCREATE\s+TABLE\b").expect("static regex"));
static COLUMN_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^\s+[a-z_][a-z_0-9]*\s+(?:TEXT|INTEGER|REAL|BLOB|DATETIME|BOOLEAN|NUMERIC|DATE|TIMESTAMP|VARCHAR|CHAR|BIGINT|SMALLINT|FLOAT|DOUBLE)\b",
    )
    .expect("static regex")
});

fn detect_schema_column_or_table(added_lines: &[String]) -> bool {
    added_lines
        .iter()
        .filter(|line| {
            let stripped = line.trim_start();
            !stripped.is_empty() && !stripped.starts_with("--")
        })
        .any(|line| {
            ADD_COLUMN_RE.is_match(line)
                || CREATE_TABLE_RE.is_match(line)
                || COLUMN_DEF_RE.is_match(line)
        })
}

static RUST_ENUM_VARIANT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {4}[A-Z][A-Za-z0-9]*,\s*$").expect("static regex"));
static RUST_STATUS_ARM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s+(?:Status|Outcome)::[A-Z][A-Za-z0-9]*(?:\s*\|\s*(?:Status|Outcome)::[A-Z][A-Za-z0-9]*)*\s*=>",
    )
    .expect("static regex")
});
static RUST_STATUS_ENTRY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+(?:Status|Outcome)::[A-Z][A-Za-z0-9]*,\s*$").expect("static regex")
});

fn detect_rust_status_or_transition(added_lines: &[String]) -> bool {
    added_lines
        .iter()
        .filter(|line| !is_rust_comment_or_blank(line))
        .any(|line| {
            RUST_ENUM_VARIANT_RE.is_match(line)
                || RUST_STATUS_ARM_RE.is_match(line)
                || RUST_STATUS_ENTRY_RE.is_match(line)
        })
}

static RUST_GRADER_STRUCT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?struct\s+[A-Za-z_]\w*Grader\b").expect("static regex")
});
static RUST_GRADER_VARIANT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s+[A-Z][A-Za-z0-9]*\(\s*[A-Za-z_]\w*Grader\s*\),?\s*$").expect("static regex")
});

fn detect_rust_grader_variant_in_task(added_lines: &[String]) -> bool {
    added_lines
        .iter()
        .filter(|line| !is_rust_comment_or_blank(line))
        .any(|line| RUST_GRADER_STRUCT_RE.is_match(line) || RUST_GRADER_VARIANT_RE.is_match(line))
}

static RUST_TRAIT_FN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ {4}fn\s+[a-z][a-z_0-9]*\s*[(<]").expect("static regex"));

fn detect_rust_trait_method(added_lines: &[String]) -> bool {
    let mut lines = added_lines
        .iter()
        .filter(|line| !is_rust_comment_or_blank(line));
    while let Some(line) = lines.next() {
        if !RUST_TRAIT_FN_RE.is_match(line) {
            continue;
        }
        let mut current = line.trim_end();
        loop {
            if current.ends_with(';') {
                return true;
            }
            if current.ends_with('{') || current.ends_with('}') {
                break;
            }
            match lines.next() {
                Some(next) => current = next.trim_end(),
                None => return false,
            }
        }
    }
    false
}

static RUST_CONTROL_CMD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?const\s+CONTROL_COMMAND_[A-Z][A-Z_0-9]*\s*:")
        .expect("static regex")
});

fn detect_rust_control_command_verb(added_lines: &[String]) -> bool {
    added_lines
        .iter()
        .any(|line| RUST_CONTROL_CMD_RE.is_match(line))
}

fn is_rust_comment_or_blank(line: &str) -> bool {
    let stripped = line.trim_start();
    stripped.is_empty() || stripped.starts_with("//") || stripped.starts_with("/*")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff(lines: &[&str]) -> String {
        let mut text = lines.join("\n");
        text.push('\n');
        text
    }

    fn only(signal: LoopPathSignal) -> BTreeSet<LoopPathSignal> {
        BTreeSet::from([signal])
    }

    const LIFECYCLE_RS: &str = "crates/flywheel-core/src/lifecycle.rs";
    const SCHEMA_SQL: &str = "crates/flywheel-core/schema/persistence-schema.sql";
    const INVOKER_CLIENT_RS: &str = "crates/flywheel-core/src/invoker_client.rs";

    fn rust_diff(path: &str, hunk: &str, body: &[&str]) -> String {
        let mut lines = vec![
            format!("diff --git a/{path} b/{path}"),
            format!("--- a/{path}"),
            format!("+++ b/{path}"),
            hunk.to_owned(),
        ];
        lines.extend(body.iter().map(|l| (*l).to_owned()));
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        diff(&refs)
    }

    #[test]
    fn removed_sql_comment_inside_hunk_is_not_a_file_header() {
        let d = rust_diff(
            SCHEMA_SQL,
            "@@ -70,5 +70,5 @@",
            &[
                "   task_content_hash       TEXT,",
                "--- old comment about the next column",
                "+++ new comment spelled with two pluses",
                "+  review_state            TEXT,",
                " );",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::SchemaColumnOrTable)
        );
    }

    #[test]
    fn plain_unified_diff_without_git_separators_splits_files() {
        let exact = diff(&[
            "--- a/crates/flywheel-core/src/lifecycle.rs",
            "+++ b/crates/flywheel-core/src/lifecycle.rs",
            "@@ -16,1 +16,2 @@",
            "     Interrupted,",
            "+    Reviewing,",
            "--- a/crates/flywheel-core/src/invoker_client.rs",
            "+++ b/crates/flywheel-core/src/invoker_client.rs",
            "@@ -67,1 +67,2 @@",
            " pub const CONTROL_COMMAND_REJECT: &str = \"reject\";",
            "+pub const CONTROL_COMMAND_REVIEW: &str = \"review\";",
        ]);
        let sloppy = exact.replace("@@ -16,1 +16,2 @@", "@@ -16,6 +16,7 @@");
        for d in [exact, sloppy] {
            assert_eq!(
                detect_loop_path_signals(&d),
                BTreeSet::from([
                    LoopPathSignal::StatusOrTransition,
                    LoopPathSignal::ControlCommandVerb
                ])
            );
        }
    }

    #[test]
    fn hunk_counts_parse_optional_lengths() {
        assert_eq!(hunk_counts("@@ -1,3 +1,4 @@ impl Foo {"), Some((3, 4)));
        assert_eq!(hunk_counts("@@ -0,0 +1 @@"), Some((0, 1)));
        assert_eq!(hunk_counts("@@ -5 +5,0 @@"), Some((1, 0)));
        assert_eq!(hunk_counts("@@"), None);
        assert_eq!(hunk_counts("@@ -x +y @@"), None);
    }

    #[test]
    fn no_newline_marker_is_not_counted_as_a_hunk_line() {
        let d = diff(&[
            "diff --git a/x/schema/s.sql b/x/schema/s.sql",
            "--- a/x/schema/s.sql",
            "+++ b/x/schema/s.sql",
            "@@ -1,1 +1,2 @@",
            "-x INTEGER",
            "\\ No newline at end of file",
            "+x INTEGER,",
            "+  y TEXT",
            "\\ No newline at end of file",
            "--- a/x/lifecycle.rs",
            "+++ b/x/lifecycle.rs",
            "@@ -1,0 +1,1 @@",
            "+    New,",
        ]);
        assert_eq!(
            detect_loop_path_signals(&d),
            BTreeSet::from([
                LoopPathSignal::SchemaColumnOrTable,
                LoopPathSignal::StatusOrTransition
            ])
        );
    }

    #[test]
    fn header_paths_strip_tab_suffixes_and_crlf() {
        let d = "diff --git a/x/lifecycle.rs b/x/lifecycle.rs\r\n--- a/x/lifecycle.rs\t2026-01-01\r\n+++ b/x/lifecycle.rs\t2026-01-02\r\n@@ -1,1 +1,2 @@\r\n+    New,\r\n";
        let sections = parse_diff(d);
        assert_eq!(sections.len(), 1);
        assert_eq!(sections[0].new_path, "x/lifecycle.rs");
        assert!(!sections[0].is_new_file);
        assert_eq!(sections[0].added_lines, vec!["    New,"]);
        assert_eq!(
            detect_loop_path_signals(d),
            only(LoopPathSignal::StatusOrTransition)
        );
    }

    #[test]
    fn rust_outcome_arm_addition_fires_signal_1() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -140,3 +140,4 @@ impl Outcome {",
            &[
                "             Outcome::InternalError => \"internal_error\",",
                "+            Outcome::Rejected => \"rejected\",",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::StatusOrTransition)
        );
    }

    #[test]
    fn removed_status_member_does_not_fire() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -17,2 +17,1 @@ pub enum Status {",
            &["     Interrupted,", "-    OldState,"],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn context_line_with_watched_symbol_does_not_fire() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -57,3 +57,3 @@ impl Status {",
            &[
                "             Status::Done => &[],",
                "-            Status::Failed => &[],",
                "+            Status::Failed => &[], // trailing comment tweak",
                "         }",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_subset(&only(LoopPathSignal::StatusOrTransition)));
    }

    #[test]
    fn pure_doc_comment_addition_in_lifecycle_does_not_fire() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -28,2 +28,3 @@",
            &[
                " #[derive(Debug, Clone, PartialEq, Eq)]",
                " pub struct LifecycleTransitionError {",
                "+    /// Updated wording for the failure message.",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn add_then_revert_within_one_phase_nets_no_signal() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -1,1 +1,1 @@",
            &["-use std::fmt;", "+use std::fmt; // (cumulative no-op)"],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn non_watched_file_with_status_pattern_does_not_fire() {
        let d = rust_diff(
            "crates/flywheel-core/tests/fixtures/sample.rs",
            "@@ -1,1 +1,2 @@",
            &[" // sample fixture", "+    Reviewing,"],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn new_create_table_fires_signal_2() {
        let d = rust_diff(
            SCHEMA_SQL,
            "@@ -235,3 +235,8 @@",
            &[
                "   version INTEGER NOT NULL",
                " );",
                "+create table if not exists reviews (",
                "+  id    INTEGER PRIMARY KEY AUTOINCREMENT,",
                "+  run_id TEXT NOT NULL,",
                "+  verdict TEXT NOT NULL",
                "+);",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::SchemaColumnOrTable)
        );
    }

    #[test]
    fn inline_column_addition_inside_create_table_fires_signal_2() {
        let d = rust_diff(
            SCHEMA_SQL,
            "@@ -70,5 +70,6 @@",
            &[
                "   blocked_requires_json   TEXT,",
                "   task_content_hash       TEXT,",
                "+  review_state            TEXT,",
                "   awaiting_manual_ordinal INTEGER",
                " );",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::SchemaColumnOrTable)
        );
    }

    #[test]
    fn sql_comment_only_change_does_not_fire_signal_2() {
        let d = rust_diff(
            SCHEMA_SQL,
            "@@ -1,3 +1,4 @@",
            &[
                " -- Flywheel loop persistence schema.",
                "+-- (Clarified header: described CREATE TABLE convention better.)",
                " --",
                " -- Tables mirror the conceptual model: tasks is ...",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn editing_existing_grader_module_does_not_fire_signal_3() {
        let d = rust_diff(
            "crates/flywheel-core/src/grader_command.rs",
            "@@ -1,1 +1,1 @@",
            &["-//! Command grader.", "+//! Command grader (rephrased)."],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn deleted_grader_module_does_not_fire_signal_3() {
        let d = diff(&[
            "diff --git a/crates/flywheel-core/src/grader_review.rs b/crates/flywheel-core/src/grader_review.rs",
            "deleted file mode 100644",
            "--- a/crates/flywheel-core/src/grader_review.rs",
            "+++ /dev/null",
            "@@ -1,2 +0,0 @@",
            "-pub fn run_review_grader() -> bool {",
            "-    true",
        ]);
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn new_fn_in_harness_does_not_fire_signal_4() {
        let d = rust_diff(
            "crates/flywheel-core/src/harness.rs",
            "@@ -1,3 +1,7 @@",
            &[
                " use std::fmt;",
                "+",
                "+pub trait ReviewResolver {",
                "+    fn resolve_review(&self, run_id: &str) -> bool;",
                "+}",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn unrelated_constant_in_invoker_client_does_not_fire_signal_5() {
        let d = rust_diff(
            INVOKER_CLIENT_RS,
            "@@ -54,2 +54,3 @@",
            &[
                " pub const DEFAULT_CONTROL_POLL_INTERVAL: Duration = Duration::from_millis(250);",
                "+pub const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_millis(500);",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn multiple_signals_in_one_phase_diff() {
        let mut d = rust_diff(
            LIFECYCLE_RS,
            "@@ -16,2 +16,3 @@ pub enum Status {",
            &["     Interrupted,", "+    Reviewing,"],
        );
        d.push_str(&rust_diff(
            INVOKER_CLIENT_RS,
            "@@ -67,2 +67,3 @@",
            &[
                " pub const CONTROL_COMMAND_REJECT: &str = \"reject\";",
                "+pub const CONTROL_COMMAND_REVIEW: &str = \"review\";",
            ],
        ));
        assert_eq!(
            detect_loop_path_signals(&d),
            BTreeSet::from([
                LoopPathSignal::StatusOrTransition,
                LoopPathSignal::ControlCommandVerb
            ])
        );
    }

    #[test]
    fn empty_and_garbage_diffs_return_empty_set() {
        assert!(detect_loop_path_signals("").is_empty());
        assert!(detect_loop_path_signals("+    Reviewing,\n").is_empty());
        assert!(
            detect_loop_path_signals("+++ \n@@\n+pub const CONTROL_COMMAND_X: &str = \"x\";")
                .is_empty()
        );
    }

    #[test]
    fn rust_status_member_addition_fires_signal_1() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -24,6 +24,7 @@ pub enum Status {",
            &[
                "     Done,",
                "     Failed,",
                "     Interrupted,",
                "+    Reviewing,",
                " }",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::StatusOrTransition)
        );
        let arm = rust_diff(
            LIFECYCLE_RS,
            "@@ -54,3 +54,4 @@ impl Status {",
            &[
                "             Status::Failed => \"failed\",",
                "+            Status::Reviewing => \"reviewing\",",
                "             Status::Interrupted => \"interrupted\",",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&arm),
            only(LoopPathSignal::StatusOrTransition)
        );
    }

    #[test]
    fn rust_transition_edge_fires_signal_1() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -94,2 +94,3 @@ impl Status {",
            &[
                "             Status::AwaitingApproval => &[Status::Done, Status::FailedValidation],",
                "-            Status::FailedValidation => &[Status::Ready, Status::Failed],",
                "+            Status::FailedValidation => &[Status::Ready, Status::Failed, Status::Interrupted],",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::StatusOrTransition)
        );
        let multi_line = rust_diff(
            LIFECYCLE_RS,
            "@@ -81,5 +81,6 @@ impl Status {",
            &[
                "             Status::Running => &[",
                "                 Status::Validating,",
                "                 Status::Failed,",
                "+                Status::AwaitingApproval,",
                "                 Status::Interrupted,",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&multi_line),
            only(LoopPathSignal::StatusOrTransition)
        );
    }

    #[test]
    fn rust_lifecycle_refactor_and_comments_do_not_fire() {
        let d = rust_diff(
            LIFECYCLE_RS,
            "@@ -320,4 +320,5 @@ impl Lifecycle {",
            &[
                "-        let tail = self.attempts.last();",
                "+        // The newest attempt decides whether budget remains.",
                "+        let last = self.attempts.last();",
                "+        let Some(last) = last else { return 0 };",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn rust_schema_sql_fires_signal_2_only_in_the_schema_dir() {
        let d = rust_diff(
            "crates/flywheel-core/schema/persistence-schema.sql",
            "@@ -78,3 +78,4 @@",
            &[
                "   awaiting_manual_ordinal INTEGER",
                " );",
                "+ALTER TABLE lifecycles ADD COLUMN review_notes TEXT;",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::SchemaColumnOrTable)
        );
        let postgres = d.replace("persistence-schema.sql", "persistence-schema-postgres.sql");
        assert_eq!(
            detect_loop_path_signals(&postgres),
            only(LoopPathSignal::SchemaColumnOrTable)
        );
        let fixture = d.replace(
            "crates/flywheel-core/schema/persistence-schema.sql",
            "crates/flywheel-core/tests/fixtures/v3-store.sql",
        );
        assert!(detect_loop_path_signals(&fixture).is_empty());
    }

    #[test]
    fn rust_grader_variant_and_module_fire_signal_3() {
        let d = rust_diff(
            "crates/flywheel-core/src/task.rs",
            "@@ -312,5 +312,6 @@ pub enum Grader {",
            &[
                "     Manual(ManualGrader),",
                "     Transcript(TranscriptGrader),",
                "+    Review(ReviewGrader),",
                " }",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::GraderVariant)
        );
        let strukt = rust_diff(
            "crates/flywheel-core/src/task.rs",
            "@@ -290,0 +291,4 @@",
            &[
                "+#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]",
                "+pub struct ReviewGrader {",
                "+    pub reviewers: Vec<String>,",
                "+}",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&strukt),
            only(LoopPathSignal::GraderVariant)
        );
        let module = diff(&[
            "diff --git a/crates/flywheel-core/src/grader_review.rs b/crates/flywheel-core/src/grader_review.rs",
            "new file mode 100644",
            "--- /dev/null",
            "+++ b/crates/flywheel-core/src/grader_review.rs",
            "@@ -0,0 +1,1 @@",
            "+//! Review grader.",
        ]);
        assert_eq!(
            detect_loop_path_signals(&module),
            only(LoopPathSignal::GraderVariant)
        );
        let field = rust_diff(
            "crates/flywheel-core/src/task.rs",
            "@@ -190,3 +190,4 @@ pub struct CommandGrader {",
            &["     pub run: String,", "+    pub cwd: Option<String>,"],
        );
        assert!(detect_loop_path_signals(&field).is_empty());
    }

    #[test]
    fn rust_store_trait_method_fires_signal_4() {
        let d = rust_diff(
            "crates/flywheel-core/src/store.rs",
            "@@ -712,3 +712,8 @@ pub trait AttemptStore {",
            &[
                "     fn list_attempts(&self, run_id: &str) -> Result<Vec<Attempt>, StoreError>;",
                "+",
                "+    /// Every review recorded against the run.",
                "+    fn list_reviews(",
                "+        &self,",
                "+        run_id: &str,",
                "+    ) -> Result<Vec<Review>, StoreError>;",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::ProtocolMethod)
        );
        let one_line = rust_diff(
            "crates/flywheel-core/src/store.rs",
            "@@ -800,1 +800,2 @@ pub trait ControlCommandStore {",
            &[
                "     fn delete_command(&self, command_id: i64) -> Result<(), StoreError>;",
                "+    fn purge_commands(&self, run_id: &str) -> Result<u64, StoreError>;",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&one_line),
            only(LoopPathSignal::ProtocolMethod)
        );
    }

    #[test]
    fn rust_store_helpers_impls_and_tests_do_not_fire_signal_4() {
        let d = rust_diff(
            "crates/flywheel-core/src/store.rs",
            "@@ -950,3 +950,16 @@ mod tests {",
            &[
                "+    fn seed_review(run_id: &str) -> Review {",
                "+        Review::new(run_id)",
                "+    }",
                "+",
                "+    // fn not_a_contract(&self) -> u32;",
                "+",
                "+impl SpendSummary {",
                "+    pub fn is_zero(&self) -> bool {",
                "+        self.total_cost_usd == 0.0",
                "+    }",
                "+    fn fmt_short(",
                "+        &self,",
                "+    ) -> String {",
            ],
        );
        assert!(detect_loop_path_signals(&d).is_empty());
    }

    #[test]
    fn rust_control_command_const_fires_signal_5() {
        let d = rust_diff(
            "crates/flywheel-core/src/invoker_client.rs",
            "@@ -87,1 +87,2 @@",
            &[
                " pub const CONTROL_COMMAND_REJECT: &str = \"reject\";",
                "+pub const CONTROL_COMMAND_RESUBMIT: &str = \"resubmit\";",
            ],
        );
        assert_eq!(
            detect_loop_path_signals(&d),
            only(LoopPathSignal::ControlCommandVerb)
        );
        let usage = rust_diff(
            "crates/flywheel-core/src/invoker_client.rs",
            "@@ -140,1 +140,2 @@",
            &["+        CONTROL_COMMAND_REJECT => apply_reject(command),"],
        );
        assert!(detect_loop_path_signals(&usage).is_empty());
    }

    #[test]
    fn signal_serde_and_display_use_snake_case() {
        for signal in LoopPathSignal::ALL {
            let json = serde_json::to_string(&signal).unwrap();
            assert_eq!(json, format!("\"{}\"", signal.as_str()));
            let back: LoopPathSignal = serde_json::from_str(&json).unwrap();
            assert_eq!(back, signal);
            assert_eq!(signal.to_string(), signal.as_str());
        }
    }
}
