use crate::hub::{Hub, HubError};
use crate::velocity::{Velocity, local_date, local_midnight, monday};
use chrono::NaiveDate;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

pub const SCORE_DAYS: i64 = 7;
pub const REGRESS_BY: f64 = 0.10;
const DAY_MS: i64 = 86_400_000;
const GATE_LEASE: &str = "cpu:test-suite";
pub const MIN_SAMPLE: usize = 3;
pub const SPEND_RULE: &str = "spend = rises above a session's highest cumulative cost (a fall below half starts a new baseline); verifying = reviewer sessions plus spend after a test, clippy, check.sh, e2e, or review call until the next call or turn, each rise split evenly over the calls and turns since the previous reading; blind: subagents, unpriced sessions, unequal calls within a reading, verifying by reading, checks under other names";
const VERIFY_SCRIPTS: &[&str] = &[
    "check.sh",
    "check-slot.sh",
    "remote-check.sh",
    "hub-e2e.sh",
    "guard-test.sh",
    "run_tests.py",
];
const VERIFY_PROGRAMS: &[&str] = &["pytest", "shellcheck", "unittest", "playwright"];
const TEST_VERB: &[&str] = &[
    "go", "npm", "pnpm", "yarn", "bun", "make", "just", "deno", "node",
];
const RUNNERS: &[&str] = &[
    "run_silent.sh",
    "fw",
    "flywheel",
    "flock",
    "xargs",
    "python",
    "python3",
    "uv",
    "npx",
];
const SHELL_PROGRAMS: &[&str] = &["bash", "sh", "zsh", "dash"];
const WRAPPERS: &[&str] = &["timeout", "time", "env", "nice", "nohup", "exec", "command"];
const REVIEW_TOOLS: &[&str] = &[
    "request_review",
    "record_review",
    "check_reviewed",
    "spec_review",
];

#[derive(Debug, Clone, PartialEq)]
pub enum SpendKind {
    Turn,
    Tool { name: String, summary: String },
    Cost(f64),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpendEvent {
    pub session: String,
    pub ts: i64,
    pub kind: SpendKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Spent {
    pub session: String,
    pub at: i64,
    pub usd: f64,
    pub verifying_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpendShare {
    pub from: String,
    pub total_usd: f64,
    pub verifying_usd: f64,
    pub reviewer_sessions: usize,
    pub sessions: usize,
    pub rule: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Better {
    Lower,
    Higher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Regressed,
    Improved,
    Flat,
}

#[derive(Debug, Clone, Serialize)]
pub struct Score {
    pub key: &'static str,
    pub label: &'static str,
    pub unit: &'static str,
    pub better: Better,
    pub now: Option<f64>,
    pub before: Option<f64>,
    pub n_now: Option<usize>,
    pub n_before: Option<usize>,
    pub change: Option<f64>,
    pub verdict: Option<Verdict>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Scorecard {
    pub days: i64,
    pub regressed: usize,
    pub rows: Vec<Score>,
}

fn verify_at(words: &[&str], at: usize) -> bool {
    let Some(word) = words.get(at) else {
        return false;
    };
    let program = word.rsplit('/').next().unwrap_or(word);
    if VERIFY_SCRIPTS.contains(&program)
        || VERIFY_PROGRAMS.contains(&program)
        || (program.starts_with("test_") && program.ends_with(".py"))
    {
        return true;
    }
    let verb = words[at + 1..]
        .iter()
        .find(|w| !w.starts_with('-') && !w.starts_with('+'))
        .copied();
    match program {
        "cargo" => matches!(verb, Some("test" | "clippy" | "nextest")),
        p if TEST_VERB.contains(&p) => verb == Some("test") || words.get(at + 1) == Some(&"--test"),
        _ => false,
    }
}

fn command_verifies(words: &[&str]) -> bool {
    let mut at = 0;
    while at < words.len() {
        let word = words[at];
        let assignment = word.contains('=') && !word.starts_with('-');
        let duration = at > 0
            && word
                .trim_end_matches(['s', 'm'])
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'.');
        if assignment || duration || WRAPPERS.contains(&word) || word.starts_with('-') {
            at += 1;
        } else {
            break;
        }
    }
    let Some(first) = words.get(at) else {
        return false;
    };
    let program = first.rsplit('/').next().unwrap_or(first);
    if SHELL_PROGRAMS.contains(&program) {
        let rest = words[at + 1..]
            .iter()
            .position(|w| !w.starts_with('-'))
            .map_or(words.len(), |i| at + 1 + i);
        return command_verifies(&words[rest..]);
    }
    verify_at(words, at)
        || (RUNNERS.contains(&program) && (at + 1..words.len()).any(|j| verify_at(words, j)))
}

pub fn verifying_call(tool: &str, summary: &str) -> bool {
    if tool.starts_with("mcp__")
        && tool
            .rsplit("__")
            .next()
            .is_some_and(|name| REVIEW_TOOLS.contains(&name))
    {
        return true;
    }
    if !crate::telemetry::shape::is_shell(tool) {
        return false;
    }
    summary
        .split([';', '|', '&', '\n', '(', ')', '`'])
        .any(|segment| {
            let words: Vec<&str> = segment
                .split_whitespace()
                .map(|w| w.trim_matches(['"', '\'']))
                .filter(|w| !w.is_empty())
                .collect();
            command_verifies(&words)
        })
}

pub fn spent(events: &[SpendEvent], reviewers: &HashSet<String>) -> Vec<Spent> {
    let mut out = Vec::new();
    let mut session: Option<&str> = None;
    let mut last: Option<f64> = None;
    let mut carried = false;
    let (mut calls, mut verifying_calls) = (0usize, 0usize);
    for event in events {
        if session != Some(event.session.as_str()) {
            session = Some(event.session.as_str());
            last = None;
            carried = false;
            (calls, verifying_calls) = (0, 0);
        }
        match &event.kind {
            SpendKind::Turn => {
                carried = false;
                calls += 1;
            }
            SpendKind::Tool { name, summary } => {
                carried = verifying_call(name, summary);
                calls += 1;
                verifying_calls += usize::from(carried);
            }
            SpendKind::Cost(cost) => {
                let Some(prev) = last.filter(|mark| *cost >= mark / 2.0) else {
                    last = Some(*cost);
                    (calls, verifying_calls) = (0, 0);
                    continue;
                };
                if *cost <= prev {
                    continue;
                }
                let usd = cost - prev;
                let share = if reviewers.contains(&event.session) {
                    1.0
                } else if calls == 0 {
                    f64::from(u8::from(carried))
                } else {
                    verifying_calls as f64 / calls as f64
                };
                out.push(Spent {
                    session: event.session.clone(),
                    at: event.ts,
                    usd,
                    verifying_usd: usd * share,
                });
                last = Some(*cost);
                (calls, verifying_calls) = (0, 0);
            }
        }
    }
    out
}

pub fn judge(
    now: Option<f64>,
    before: Option<f64>,
    better: Better,
) -> (Option<f64>, Option<Verdict>) {
    let (Some(now), Some(before)) = (now, before) else {
        return (None, None);
    };
    let change = (before != 0.0).then(|| (now - before) / before);
    let worse = match better {
        Better::Lower => now - before,
        Better::Higher => before - now,
    };
    let verdict = match change {
        Some(c) if c.abs() < REGRESS_BY => Verdict::Flat,
        _ if worse > 0.0 => Verdict::Regressed,
        _ if worse < 0.0 => Verdict::Improved,
        _ => Verdict::Flat,
    };
    (change, Some(verdict))
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    Some(if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    })
}

pub struct Periods {
    pub now_from: i64,
    pub before_from: i64,
}

impl Periods {
    pub fn ending(now_ms: i64) -> Self {
        Periods {
            now_from: now_ms - SCORE_DAYS * DAY_MS,
            before_from: now_ms - 2 * SCORE_DAYS * DAY_MS,
        }
    }

    fn split<T>(&self, items: impl IntoIterator<Item = (i64, T)>) -> (Vec<T>, Vec<T>) {
        let (mut now, mut before) = (Vec::new(), Vec::new());
        for (at, item) in items {
            if at >= self.now_from {
                now.push(item);
            } else if at >= self.before_from && at < self.now_from {
                before.push(item);
            }
        }
        (now, before)
    }
}

pub struct ScoreInput<'a> {
    pub periods: Periods,
    pub git_covers: bool,
    pub escapes_cover: bool,
    pub landed_ms: &'a [i64],
    pub escapes_ms: &'a [i64],
    pub gates: &'a [(i64, f64, f64)],
    pub reviews: &'a [(i64, bool)],
    pub spent: &'a [Spent],
}

fn row(
    key: &'static str,
    label: &'static str,
    unit: &'static str,
    better: Better,
    (now, before): (Option<f64>, Option<f64>),
    samples: Option<(usize, usize)>,
) -> Score {
    let (change, verdict) = judge(now, before, better);
    let enough = match samples {
        Some((n_now, n_before)) => n_now >= MIN_SAMPLE && n_before >= MIN_SAMPLE,
        None => now
            .into_iter()
            .chain(before)
            .any(|n| n >= MIN_SAMPLE as f64),
    };
    Score {
        key,
        label,
        unit,
        better,
        now,
        before,
        n_now: samples.map(|s| s.0),
        n_before: samples.map(|s| s.1),
        change,
        verdict: verdict.filter(|_| enough),
    }
}

pub fn scorecard(input: &ScoreInput) -> Scorecard {
    let p = &input.periods;
    let count = |times: &[i64], covers: bool| {
        let (now, before) = p.split(times.iter().map(|t| (*t, ())));
        if covers {
            (Some(now.len() as f64), Some(before.len() as f64))
        } else {
            (None, None)
        }
    };
    let (landed_now, landed_before) = count(input.landed_ms, input.git_covers);
    let (escaped_now, escaped_before) = count(input.escapes_ms, input.escapes_cover);
    let (gate_now, gate_before) = p.split(
        input
            .gates
            .iter()
            .map(|(at, held, _)| (*at, *held / 60_000.0)),
    );
    let (wait_now, wait_before) = p.split(
        input
            .gates
            .iter()
            .map(|(at, _, wait)| (*at, *wait / 1000.0)),
    );
    let (pass_now, pass_before) = p.split(input.reviews.iter().map(|(at, pass)| (*at, *pass)));
    let rate = |passes: &[bool]| {
        (!passes.is_empty())
            .then(|| 100.0 * passes.iter().filter(|p| **p).count() as f64 / passes.len() as f64)
    };
    let (usd_now, usd_before) = p.split(input.spent.iter().map(|s| (s.at, s.usd)));
    let per_landing = |usd: &[f64], landed: Option<f64>| {
        landed
            .filter(|n| *n > 0.0 && !usd.is_empty())
            .map(|n| usd.iter().sum::<f64>() / n)
    };
    let landings = |n: Option<f64>| n.unwrap_or(0.0) as usize;
    let rows = vec![
        row(
            "landings",
            "landings",
            "",
            Better::Higher,
            (landed_now, landed_before),
            None,
        ),
        row(
            "escaped",
            "escaped fixes",
            "",
            Better::Lower,
            (escaped_now, escaped_before),
            None,
        ),
        row(
            "gate",
            "gate median",
            "min",
            Better::Lower,
            (median(gate_now.clone()), median(gate_before.clone())),
            Some((gate_now.len(), gate_before.len())),
        ),
        row(
            "gate_wait",
            "wait median",
            "s",
            Better::Lower,
            (median(wait_now), median(wait_before)),
            Some((gate_now.len(), gate_before.len())),
        ),
        row(
            "review_pass",
            "review pass",
            "%",
            Better::Higher,
            (rate(&pass_now), rate(&pass_before)),
            Some((pass_now.len(), pass_before.len())),
        ),
        row(
            "cost_per_landing",
            "cost/landing",
            "$",
            Better::Lower,
            (
                per_landing(&usd_now, landed_now),
                per_landing(&usd_before, landed_before),
            ),
            landed_now.map(|_| (landings(landed_now), landings(landed_before))),
        ),
    ];
    Scorecard {
        days: SCORE_DAYS,
        regressed: rows
            .iter()
            .filter(|r| r.verdict == Some(Verdict::Regressed))
            .count(),
        rows,
    }
}

fn same_repo(body: &serde_json::Value, repo: &Path) -> bool {
    body.get("repo")
        .and_then(serde_json::Value::as_str)
        .map(Path::new)
        .is_some_and(|r| r == repo || r == repo.join(".git"))
}

fn in_repo(dir: &Path, repo: &Path) -> bool {
    let sibling = repo.file_name().map(|name| {
        let mut name = name.to_os_string();
        name.push(".worktrees");
        repo.with_file_name(name)
    });
    dir.starts_with(repo) || sibling.is_some_and(|s| dir.starts_with(s))
}

fn str_at<'a>(body: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    path.iter()
        .try_fold(body, |v, key| v.get(key))
        .and_then(serde_json::Value::as_str)
}

impl Hub {
    pub(crate) fn add_perf(
        &self,
        workspace: &str,
        folders: usize,
        page: &mut Velocity,
        now: i64,
    ) -> Result<(), HubError> {
        let now_ms = now * 1000;
        let since = NaiveDate::parse_from_str(&page.since, "%Y-%m-%d").unwrap_or_default();
        let since_ms = local_midnight(since) * 1000;
        let floor_ms = now_ms - crate::telemetry::RETENTION_DAYS * DAY_MS;
        let periods = Periods::ending(now_ms);
        let telemetry = self.telemetry();
        let events = telemetry.kind_events(
            &[
                "session.created",
                "session.started",
                "verdict.recorded",
                "spec.reviewed",
                "lease.released",
            ],
            0,
        )?;
        let repo = Path::new(&page.repo);
        let mut in_space = HashSet::new();
        let mut dirs: HashMap<String, bool> = HashMap::new();
        let mut saw = |id: &str, dir: &Path| {
            *dirs.entry(id.to_owned()).or_default() |= in_repo(dir, repo);
        };
        for record in self.store().sessions() {
            if record.workspace_id == workspace {
                in_space.insert(record.id.clone());
                saw(&record.id, &record.cwd);
                if let Some(tree) = &record.worktree {
                    saw(&record.id, &tree.repo);
                }
            }
        }
        for event in &events {
            match event.kind.as_str() {
                "session.created"
                    if str_at(&event.body, &["session", "workspace_id"]) == Some(workspace) =>
                {
                    if let Some(id) = str_at(&event.body, &["session", "id"]) {
                        in_space.insert(id.to_owned());
                    }
                }
                "session.started" => {
                    if let Some(dir) = str_at(&event.body, &["dir"]) {
                        saw(&event.session, Path::new(dir));
                    }
                }
                _ => {}
            }
        }
        let sessions: HashSet<String> = in_space
            .into_iter()
            .filter(|id| dirs.get(id).copied().unwrap_or(folders == 1))
            .collect();
        let mut reviewers = HashSet::new();
        let mut reviews = Vec::new();
        let mut gates = Vec::new();
        for event in &events {
            match event.kind.as_str() {
                "verdict.recorded" if same_repo(&event.body, repo) => {
                    reviewers.insert(
                        str_at(&event.body, &["reviewer"])
                            .unwrap_or(&event.session)
                            .to_owned(),
                    );
                    if event.body.get("round").and_then(serde_json::Value::as_u64) == Some(1) {
                        reviews.push((
                            event.ts,
                            event
                                .body
                                .get("passes")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true),
                        ));
                    }
                }
                "spec.reviewed" if sessions.contains(&event.session) => {
                    reviewers.insert(event.session.clone());
                }
                "lease.released"
                    if str_at(&event.body, &["resource"]) == Some(GATE_LEASE)
                        && str_at(&event.body, &["holder", "session"])
                            .is_some_and(|s| sessions.contains(s)) =>
                {
                    let granted = event
                        .body
                        .get("granted_at")
                        .and_then(serde_json::Value::as_i64);
                    let waited = event
                        .body
                        .get("waited_ms")
                        .and_then(serde_json::Value::as_i64)
                        .unwrap_or(0);
                    if let Some(granted) = granted.filter(|g| *g <= event.ts) {
                        gates.push((event.ts, (event.ts - granted) as f64, waited.max(0) as f64));
                    }
                }
                _ => {}
            }
        }
        let query_from = since_ms.min(periods.before_from).max(floor_ms);
        let ids: Vec<&str> = sessions.iter().map(String::as_str).collect();
        let spend_events = telemetry.spend_events(&ids, query_from)?;
        let spent = spent(&spend_events, &reviewers);
        let in_window: Vec<&Spent> = spent.iter().filter(|s| s.at >= since_ms).collect();
        let mut by_week: HashMap<String, (f64, f64)> = HashMap::new();
        for s in &in_window {
            let week = monday(local_date(s.at / 1000))
                .format("%Y-%m-%d")
                .to_string();
            let entry = by_week.entry(week).or_default();
            entry.0 += s.usd;
            entry.1 += s.verifying_usd;
        }
        for week in &mut page.weeks {
            let end = NaiveDate::parse_from_str(&week.start, "%Y-%m-%d")
                .map(|d| local_midnight(d + chrono::Days::new(7)) * 1000)
                .unwrap_or_default();
            if end > floor_ms {
                let (total, verifying) = by_week.get(&week.start).copied().unwrap_or_default();
                week.spend_usd = Some(total);
                week.verify_usd = Some(verifying);
            }
        }
        page.spend = Some(SpendShare {
            from: local_date(since_ms.max(floor_ms) / 1000)
                .format("%Y-%m-%d")
                .to_string(),
            total_usd: in_window.iter().map(|s| s.usd).sum(),
            verifying_usd: in_window.iter().map(|s| s.verifying_usd).sum(),
            reviewer_sessions: reviewers.iter().filter(|r| sessions.contains(*r)).count(),
            sessions: sessions.len(),
            rule: SPEND_RULE,
        });
        let landed_ms: Vec<i64> = page.landed.iter().map(|t| t * 1000).collect();
        let escapes_ms: Vec<i64> = page.escapes.iter().map(|t| t * 1000).collect();
        page.scorecard = Some(scorecard(&ScoreInput {
            git_covers: since_ms <= periods.before_from,
            escapes_cover: since_ms <= periods.before_from - 14 * DAY_MS,
            periods,
            landed_ms: &landed_ms,
            escapes_ms: &escapes_ms,
            gates: &gates,
            reviews: &reviews,
            spent: &spent,
        }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(session: &str, ts: i64, name: &str, summary: &str) -> SpendEvent {
        SpendEvent {
            session: session.into(),
            ts,
            kind: SpendKind::Tool {
                name: name.into(),
                summary: summary.into(),
            },
        }
    }

    fn cost(session: &str, ts: i64, usd: f64) -> SpendEvent {
        SpendEvent {
            session: session.into(),
            ts,
            kind: SpendKind::Cost(usd),
        }
    }

    fn turn(session: &str, ts: i64) -> SpendEvent {
        SpendEvent {
            session: session.into(),
            ts,
            kind: SpendKind::Turn,
        }
    }

    fn cents(spent: Vec<Spent>) -> Vec<(i64, i64)> {
        spent
            .into_iter()
            .map(|s| {
                (
                    (s.usd * 100.0).round() as i64,
                    (s.verifying_usd * 100.0).round() as i64,
                )
            })
            .collect()
    }

    #[test]
    fn verification_calls_are_tests_lints_gates_and_review_tools() {
        for (tool, summary) in [
            ("Bash", "cd /w && cargo test -p flywheel-hub velocity"),
            (
                "Bash",
                "cargo clippy -p flywheel-hub --all-targets -- -D warnings",
            ),
            ("Bash", "scripts/check.sh"),
            ("Bash", "bash scripts/check.sh"),
            ("Bash", "sh -x scripts/check.sh"),
            ("Bash", "bash -c 'cargo test -p x'"),
            ("Bash", "bash -lc \"cd /w && cargo test\""),
            ("Bash", "HUB_E2E=1 scripts/hub-e2e.sh inbox"),
            ("Bash", "scripts/run_silent.sh \"tests\" cargo test -p x"),
            ("Bash", "timeout 600 cargo +stable nextest run"),
            ("Bash", "python3 -m pytest tests"),
            ("Bash", "python -m unittest discover"),
            ("Bash", "npm test"),
            (
                "Bash",
                "fw hub lease run cpu:test-suite -- scripts/check.sh",
            ),
            ("exec_command", "go test ./..."),
            ("mcp__flywheel__request_review", ""),
            ("mcp__flywheel__spec_review", ""),
        ] {
            assert!(verifying_call(tool, summary), "{tool} {summary}");
        }
        for (tool, summary) in [
            ("Bash", "cargo check -p flywheel-hub"),
            ("Bash", "cargo fmt"),
            ("Bash", "grep -n \"cargo test\" docs/cli.md"),
            ("Bash", "bash -c \"grep 'cargo test' docs/cli.md\""),
            ("Bash", "sh -c 'cat scripts/check.sh'"),
            ("Bash", "sed -n 1,40p scripts/check.sh"),
            ("Edit", "/w/tests/test_ship.py"),
            ("Write", "/w/scripts/check.sh"),
            ("mcp__flywheel__report_progress", ""),
            ("Read", "/w/scripts/hub-e2e.sh"),
        ] {
            assert!(!verifying_call(tool, summary), "{tool} {summary}");
        }
    }

    #[test]
    fn spend_after_a_verification_call_counts_until_the_next_call_or_turn() {
        let events = vec![
            cost("a", 1, 1.00),
            tool("a", 2, "Edit", "/w/src/lib.rs"),
            cost("a", 3, 1.50),
            tool("a", 4, "Bash", "cargo test -p x"),
            cost("a", 5, 1.90),
            cost("a", 6, 2.00),
            turn("a", 7),
            cost("a", 8, 2.30),
        ];
        assert_eq!(
            cents(spent(&events, &HashSet::new())),
            [(50, 0), (40, 40), (10, 10), (30, 0)]
        );
    }

    #[test]
    fn a_reading_splits_its_rise_evenly_over_the_calls_since_the_last_one() {
        let events = vec![
            cost("a", 1, 1.00),
            tool("a", 2, "Bash", "cargo test -p x"),
            tool("a", 3, "Bash", "cargo test -p y"),
            tool("a", 4, "Bash", "cat out.log"),
            tool("a", 5, "Edit", "/w/src/lib.rs"),
            cost("a", 6, 2.00),
        ];
        assert_eq!(cents(spent(&events, &HashSet::new())), [(100, 50)]);
    }

    #[test]
    fn a_cost_drop_starts_a_new_baseline_and_adds_nothing() {
        let events = vec![
            cost("a", 1, 3.00),
            cost("a", 2, 3.40),
            cost("a", 3, 0.20),
            cost("a", 4, 0.20),
            cost("a", 5, 0.50),
        ];
        assert_eq!(cents(spent(&events, &HashSet::new())), [(40, 0), (30, 0)]);
    }

    #[test]
    fn a_brief_cost_dip_adds_nothing_until_the_high_water_mark_is_passed() {
        let events = vec![
            cost("a", 1, 3.000),
            cost("a", 2, 3.729),
            cost("a", 3, 3.691),
            cost("a", 549, 3.729),
            cost("a", 600, 3.829),
            cost("a", 700, 1.000),
            cost("a", 800, 1.250),
        ];
        assert_eq!(
            cents(spent(&events, &HashSet::new())),
            [(73, 0), (10, 0), (25, 0)]
        );
    }

    #[test]
    fn a_reviewer_sessions_spend_all_verifies_and_sessions_do_not_share_counters() {
        let events = vec![
            cost("a", 1, 1.00),
            cost("a", 2, 1.60),
            cost("r", 1, 10.00),
            tool("r", 2, "Bash", "git diff"),
            cost("r", 3, 13.00),
        ];
        let reviewers = HashSet::from(["r".to_owned()]);
        let got: Vec<(String, i64, i64)> = spent(&events, &reviewers)
            .into_iter()
            .map(|s| {
                (
                    s.session,
                    (s.usd * 100.0).round() as i64,
                    (s.verifying_usd * 100.0).round() as i64,
                )
            })
            .collect();
        assert_eq!(got, [("a".into(), 60, 0), ("r".into(), 300, 300)]);
    }

    #[test]
    fn sessions_belong_to_the_repo_their_dir_or_sibling_worktree_sits_in() {
        let repo = Path::new("/c/flywheel");
        assert!(in_repo(Path::new("/c/flywheel"), repo));
        assert!(in_repo(Path::new("/c/flywheel/crates"), repo));
        assert!(in_repo(Path::new("/c/flywheel.worktrees/fix-a"), repo));
        assert!(in_repo(Path::new("/c/flywheel/.git"), repo));
        assert!(!in_repo(Path::new("/c/flywheel-site"), repo));
        assert!(!in_repo(Path::new("/c/infrared.worktrees/x"), repo));
        assert!(!in_repo(Path::new("/home/u"), repo));
    }

    #[test]
    fn a_metric_regresses_when_it_moves_ten_percent_the_wrong_way() {
        assert_eq!(
            judge(Some(12.0), Some(10.0), Better::Lower).1,
            Some(Verdict::Regressed)
        );
        assert_eq!(
            judge(Some(8.0), Some(10.0), Better::Lower).1,
            Some(Verdict::Improved)
        );
        assert_eq!(
            judge(Some(8.0), Some(10.0), Better::Higher).1,
            Some(Verdict::Regressed)
        );
        assert_eq!(
            judge(Some(10.5), Some(10.0), Better::Lower).1,
            Some(Verdict::Flat)
        );
        assert_eq!(
            judge(Some(2.0), Some(0.0), Better::Lower),
            (None, Some(Verdict::Regressed))
        );
        assert_eq!(
            judge(Some(0.0), Some(0.0), Better::Lower),
            (None, Some(Verdict::Flat))
        );
        assert_eq!(judge(None, Some(1.0), Better::Lower), (None, None));
        let (change, _) = judge(Some(15.0), Some(10.0), Better::Higher);
        assert!((change.unwrap() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn the_scorecard_compares_the_last_seven_days_with_the_seven_before() {
        let now = 100 * DAY_MS;
        let periods = Periods::ending(now);
        let recent = now - DAY_MS;
        let older = now - 10 * DAY_MS;
        let spend = |at: i64, usd: f64| Spent {
            session: "a".into(),
            at,
            usd,
            verifying_usd: 0.0,
        };
        let card = scorecard(&ScoreInput {
            periods,
            git_covers: true,
            escapes_cover: false,
            landed_ms: &[
                recent,
                recent,
                recent,
                older,
                older,
                older,
                older,
                now - 20 * DAY_MS,
            ],
            escapes_ms: &[recent],
            gates: &[
                (recent, 600_000.0, 0.0),
                (recent, 600_000.0, 0.0),
                (recent, 900_000.0, 0.0),
                (older, 300_000.0, 2000.0),
                (older, 300_000.0, 2000.0),
                (older, 300_000.0, 2000.0),
            ],
            reviews: &[(recent, true), (recent, false), (older, true)],
            spent: &[
                spend(recent, 5.5),
                spend(now + 500, 0.5),
                spend(older, 20.0),
            ],
        });
        let by: HashMap<&str, &Score> = card.rows.iter().map(|r| (r.key, r)).collect();
        assert_eq!(
            (by["landings"].now, by["landings"].before),
            (Some(3.0), Some(4.0))
        );
        assert_eq!(by["landings"].verdict, Some(Verdict::Regressed));
        assert_eq!((by["escaped"].now, by["escaped"].verdict), (None, None));
        assert_eq!((by["gate"].now, by["gate"].before), (Some(10.0), Some(5.0)));
        assert_eq!((by["gate"].n_now, by["gate"].n_before), (Some(3), Some(3)));
        assert_eq!(by["gate"].verdict, Some(Verdict::Regressed));
        assert_eq!(by["gate_wait"].verdict, Some(Verdict::Improved));
        assert_eq!(
            (by["review_pass"].now, by["review_pass"].before),
            (Some(50.0), Some(100.0))
        );
        assert_eq!(
            (by["review_pass"].n_now, by["review_pass"].verdict),
            (Some(2), None)
        );
        assert_eq!(by["cost_per_landing"].now, Some(2.0));
        assert_eq!(by["cost_per_landing"].before, Some(5.0));
        assert_eq!(by["cost_per_landing"].verdict, Some(Verdict::Improved));
        assert_eq!(card.regressed, 2);
    }

    #[test]
    fn a_verdict_needs_three_in_each_sample_or_a_count_of_three() {
        let now = 100 * DAY_MS;
        let card = scorecard(&ScoreInput {
            periods: Periods::ending(now),
            git_covers: true,
            escapes_cover: true,
            landed_ms: &[now - DAY_MS],
            escapes_ms: &[now - DAY_MS, now - DAY_MS, now - DAY_MS],
            gates: &[
                (now - DAY_MS, 600_000.0, 0.0),
                (now - 9 * DAY_MS, 60_000.0, 0.0),
            ],
            reviews: &[(now - DAY_MS, false), (now - 9 * DAY_MS, true)],
            spent: &[],
        });
        let by: HashMap<&str, &Score> = card.rows.iter().map(|r| (r.key, r)).collect();
        assert_eq!(
            (by["landings"].change, by["landings"].verdict),
            (None, None)
        );
        assert_eq!(by["escaped"].verdict, Some(Verdict::Regressed));
        assert_eq!((by["gate"].n_now, by["gate"].verdict), (Some(1), None));
        assert_eq!(by["cost_per_landing"].now, None);
        assert_eq!(by["review_pass"].verdict, None);
        assert_eq!(card.regressed, 1);
    }
}
