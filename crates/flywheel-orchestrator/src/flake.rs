//! Flake detection at the landing edge (vision M5).
//!
//! A landing check (the standing `verify`, a held-out oracle) that fails is
//! rerun once on the same tree before anything parks. A check that passes
//! on the rerun is a flake; so is one whose two failing runs share no
//! failed test (each failed test passed in the other run on this exact
//! tree -- Bazel's `--flaky_test_attempts` rule, per test). Only a failure
//! the rerun confirms parks, and a confirmed failure is never re-driven
//! on an unchanged tree. Measured on this repo's own store: 19 of 42
//! no-change re-parks were standing-verify flakes that landed later on the
//! same attempt; the other 23 were confirmed oracle failures re-driven
//! three times within seconds.
//!
//! Pure: the callers run the commands, this decides and builds receipts.

use flywheel_core::events::GateGraderReceipt;
use regex::Regex;
use std::sync::OnceLock;

/// One run of a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    pub passed: bool,
    /// Its bounded output, for the receipt.
    pub excerpt: String,
    /// The tests its output named as failed ([`failing_tests`]).
    pub failures: Vec<String>,
    pub duration_ms: u64,
}

impl CheckRun {
    /// A run from its full output (failed tests are read from all of it,
    /// not only the excerpt).
    pub fn new(passed: bool, output: &str, excerpt: String, duration_ms: u64) -> Self {
        Self {
            passed,
            excerpt,
            failures: if passed {
                Vec::new()
            } else {
                failing_tests(output)
            },
            duration_ms,
        }
    }
}

/// The receipt for a check run once (`rerun: None`) or failed and rerun.
/// `passed` is the landing's verdict: true for a pass and for a flake.
pub fn receipt(
    name: Option<String>,
    first: &CheckRun,
    rerun: Option<&CheckRun>,
) -> GateGraderReceipt {
    let mut out = GateGraderReceipt {
        grader_name: name,
        passed: first.passed,
        output_excerpt: first.excerpt.clone(),
        duration_ms: Some(first.duration_ms),
        failures: first.failures.clone(),
        ..GateGraderReceipt::default()
    };
    let Some(second) = rerun.filter(|_| !first.passed) else {
        return out;
    };
    out.reran = true;
    out.duration_ms = Some(first.duration_ms + second.duration_ms);
    if second.passed {
        out.passed = true;
        out.flaky = true;
        return out;
    }
    let shared: Vec<String> = first
        .failures
        .iter()
        .filter(|t| second.failures.contains(t))
        .cloned()
        .collect();
    if !first.failures.is_empty() && !second.failures.is_empty() && shared.is_empty() {
        // Every failed test passed in the other run on this tree.
        out.passed = true;
        out.flaky = true;
        out.failures = first
            .failures
            .iter()
            .chain(&second.failures)
            .cloned()
            .collect();
        return out;
    }
    out.output_excerpt = second.excerpt.clone();
    out.failures = if shared.is_empty() {
        second.failures.clone()
    } else {
        shared
    };
    out
}

/// The verdict and receipts of a sequence of checks (a task's command
/// graders, held-out oracles) run once and, when one failed, run again on
/// the same tree: `(passed, receipts)`. The rerun decides; when it passes,
/// the check that failed first is marked a flake, keeping that failure's
/// output and failed tests. Receipts keep each check's total duration.
pub fn rerun_verdict(
    first: Vec<GateGraderReceipt>,
    first_passed: bool,
    rerun: Option<(Vec<GateGraderReceipt>, bool)>,
) -> (bool, Vec<GateGraderReceipt>) {
    let Some((mut second, second_passed)) = rerun.filter(|_| !first_passed) else {
        return (first_passed, first);
    };
    // Both runs take the checks in the same order.
    for (i, receipt) in second.iter_mut().enumerate() {
        let before = first.get(i);
        if let Some(before) = before {
            receipt.duration_ms = match (before.duration_ms, receipt.duration_ms) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            };
        }
        if !receipt.passed {
            receipt.reran = true;
        }
        if second_passed && let Some(before) = before.filter(|f| !f.passed) {
            receipt.reran = true;
            receipt.flaky = true;
            receipt.output_excerpt = before.output_excerpt.clone();
            receipt.failures = before.failures.clone();
        }
    }
    (second_passed, second)
}

/// The tests `output` names as failed, in order, each once: cargo test
/// (`test x ... FAILED`), cargo nextest (`FAIL [ 0.7s] (3/9) bin x`),
/// pytest (`FAILED path::test`), go test (`--- FAIL: TestX`), and jest /
/// vitest (`FAIL path`). ANSI colour is ignored.
pub fn failing_tests(output: &str) -> Vec<String> {
    static PATTERNS: OnceLock<(Regex, Vec<Regex>)> = OnceLock::new();
    let (ansi, patterns) = PATTERNS.get_or_init(|| {
        let p = |s: &str| Regex::new(s).expect("a valid pattern");
        (
            p(r"\x1b\[[0-9;]*[A-Za-z]"),
            vec![
                p(r"^test (\S+) \.\.\. FAILED\s*$"),
                p(r"^\s*(?:FAIL|SIGSEGV|SIGABRT|SIGKILL|TIMEOUT|LEAK-FAIL) \[\s*[\d.]+s\]\s+(?:\(\s*\d+/\d+\)\s+)?(\S+\s+\S+)\s*$"),
                p(r"^FAILED (\S+)"),
                p(r"^\s*--- FAIL: (\S+)"),
                p(r"^\s*FAIL\s+([^\s\[]\S*)\s*$"),
            ],
        )
    });
    let mut out: Vec<String> = Vec::new();
    for line in output.lines() {
        let line = ansi.replace_all(line, "");
        for pattern in patterns {
            if let Some(name) = pattern.captures(&line).and_then(|c| c.get(1)) {
                let name = name
                    .as_str()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !out.contains(&name) {
                    out.push(name);
                }
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(passed: bool, output: &str, ms: u64) -> CheckRun {
        CheckRun::new(passed, output, output.to_owned(), ms)
    }

    fn rec(name: &str, passed: bool, excerpt: &str, ms: u64) -> GateGraderReceipt {
        GateGraderReceipt {
            grader_name: Some(name.into()),
            passed,
            output_excerpt: excerpt.into(),
            duration_ms: Some(ms),
            failures: if passed {
                vec![]
            } else {
                failing_tests(excerpt)
            },
            ..GateGraderReceipt::default()
        }
    }

    #[test]
    fn a_gate_rerun_decides_and_marks_the_check_that_failed_first() {
        let first = vec![
            rec("a", true, "", 5),
            rec("b", false, "test t::x ... FAILED", 7),
        ];
        let (passed, receipts) = rerun_verdict(
            first.clone(),
            false,
            Some((vec![rec("a", true, "", 4), rec("b", true, "", 6)], true)),
        );
        assert!(passed);
        assert!(!receipts[0].flaky && receipts[0].duration_ms == Some(9));
        assert!(receipts[1].flaky && receipts[1].reran && receipts[1].passed);
        assert_eq!(receipts[1].failures, ["t::x"]);
        assert_eq!(receipts[1].duration_ms, Some(13));

        let (passed, receipts) = rerun_verdict(
            first.clone(),
            false,
            Some((
                vec![rec("a", true, "", 4), rec("b", false, "again", 6)],
                false,
            )),
        );
        assert!(!passed);
        assert!(receipts[1].reran && !receipts[1].flaky && receipts[1].output_excerpt == "again");

        let (passed, receipts) = rerun_verdict(first.clone(), true, None);
        assert!(passed && receipts == first);
    }

    #[test]
    fn failed_tests_are_read_from_the_common_runners() {
        let output = "\
running 3 tests
test a::ok ... ok
test a::broken ... FAILED
        FAIL [   0.755s] (1583/1639) flywheel::it hub_lifecycle::restore
     \x1b[31mFAIL\x1b[0m [   1.2s] flywheel-hub::it status::claude
FAILED tests/test_x.py::test_y - AssertionError
    --- FAIL: TestParse (0.00s)
FAIL src/x.test.ts
        FAIL [   0.755s] (1583/1639) flywheel::it hub_lifecycle::restore
test result: FAILED. 2 passed; 1 failed
";
        assert_eq!(
            failing_tests(output),
            [
                "a::broken",
                "flywheel::it hub_lifecycle::restore",
                "flywheel-hub::it status::claude",
                "tests/test_x.py::test_y",
                "TestParse",
                "src/x.test.ts",
            ]
        );
        assert!(failing_tests("test result: ok. 3 passed").is_empty());
    }

    #[test]
    fn a_failure_the_rerun_passes_or_never_repeats_is_a_flake_and_one_it_repeats_is_not() {
        let pass = run(true, "ok", 10);
        let once = receipt(Some("v".into()), &pass, None);
        assert!(once.passed && !once.reran && !once.flaky);
        assert_eq!(once.duration_ms, Some(10));

        let a = run(false, "test x::a ... FAILED", 100);
        let flaky = receipt(None, &a, Some(&pass));
        assert!(flaky.passed && flaky.reran && flaky.flaky);
        assert_eq!(flaky.duration_ms, Some(110));
        assert_eq!(flaky.failures, ["x::a"]);
        assert_eq!(
            flaky.output_excerpt, "test x::a ... FAILED",
            "the failing run's"
        );

        // Different tests failed each time: each passed once on this tree.
        let b = run(false, "test x::b ... FAILED", 90);
        let disjoint = receipt(None, &a, Some(&b));
        assert!(disjoint.passed && disjoint.flaky);
        assert_eq!(disjoint.failures, ["x::a", "x::b"]);

        // One failed both times: confirmed, whatever else flaked.
        let ab = run(false, "test x::a ... FAILED\ntest x::b ... FAILED", 95);
        let confirmed = receipt(None, &ab, Some(&a));
        assert!(!confirmed.passed && confirmed.reran && !confirmed.flaky);
        assert_eq!(confirmed.failures, ["x::a"]);

        // No test names to compare: two failures confirm.
        let opaque = run(false, "build failed", 5);
        let both = receipt(None, &opaque, Some(&opaque));
        assert!(!both.passed && both.reran && !both.flaky);
        assert!(!receipt(None, &opaque, Some(&a)).passed, "one side unnamed");
    }
}
