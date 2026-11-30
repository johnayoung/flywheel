//! Loops (vision M7): a goal pursued in iterations that the hub drives,
//! judged by an oracle no iteration can see all of or change.
//!
//! The hub owns the loop, not an agent: it starts each iteration as a
//! fresh agent session (in the loop's own worktree when its folder is a
//! git repo), waits for the turn to end, ends the session, commits what it
//! left, and runs the oracle itself. The oracle is a list of shell checks
//! kept in the hub's state (never in the tree the agent edits); some are
//! **held out** (counted, never shown to the agent), and a **deliverable**
//! check counts toward done while a **form** check only shows. An
//! iteration is **kept** when more deliverables pass than ever before, a
//! **negative** result when no more do (logged, its tree reverted), and
//! **reverted** when fewer do or it changed a file a check names. The
//! **stops** are enforced by the hub: every deliverable passes (done), the
//! iteration cap, the share of the weekly quota the loop may spend, or
//! `stall` iterations in a row with nothing kept. Each iteration keeps
//! **receipts**: the oracle's output and what its session did (pages
//! fetched, files edited, commands run), read from the hub's telemetry.
//!
//! This module is the model and its file (`loops.json` in the state dir);
//! the driver is `hub/loops.rs`.

use crate::agent::{AgentLaunch, SessionKind};
use crate::git::WorktreeRef;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The file loops live in (the state dir).
pub const FILE: &str = "loops.json";
/// Loops on one hub.
pub const MAX_LOOPS: usize = 100;
/// Checks in one oracle.
pub const MAX_CHECKS: usize = 20;
/// The longest goal, note, and check command.
pub const MAX_GOAL_BYTES: usize = 4000;
pub const MAX_NOTE_BYTES: usize = 2000;
pub const MAX_COMMAND_BYTES: usize = 2000;
/// The most iterations a loop may be given.
pub const MAX_ITERATIONS: u32 = 100;
/// Receipts kept per kind per iteration.
pub const MAX_RECEIPTS: usize = 60;
/// Output kept per check run (its tail).
pub const CHECK_TAIL_BYTES: usize = 1500;

/// Default stops.
pub const DEFAULT_ITERATIONS: u32 = 12;
pub const DEFAULT_QUOTA_PCT: f64 = 25.0;
pub const DEFAULT_STALL: u32 = 3;
pub const DEFAULT_MINUTES: u32 = 60;
pub const DEFAULT_CHECK_SECS: u32 = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckKind {
    /// Counts toward done.
    #[default]
    Deliverable,
    /// Shown apart; never counts toward done.
    Form,
}

impl CheckKind {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "" | "deliverable" | "d" => Ok(Self::Deliverable),
            "form" | "f" => Ok(Self::Form),
            other => Err(format!("check kind {other:?}: deliverable or form")),
        }
    }
}

/// One check of an oracle: a shell command that passes when it exits 0,
/// run in the loop's directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleCheck {
    pub id: String,
    #[serde(default)]
    pub kind: CheckKind,
    pub command: String,
    /// Run and counted, never shown to the agent.
    #[serde(default)]
    pub held_out: bool,
}

/// A loop's oracle: changed only by the operator, each change a new
/// version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Oracle {
    pub version: u32,
    pub checks: Vec<OracleCheck>,
}

impl Oracle {
    /// Validated checks (ids unique, `[A-Za-z0-9_-]`, at least one
    /// deliverable).
    pub fn new(version: u32, checks: Vec<OracleCheck>) -> Result<Self, String> {
        if checks.is_empty() || checks.len() > MAX_CHECKS {
            return Err(format!("an oracle has 1-{MAX_CHECKS} checks"));
        }
        let mut seen = Vec::new();
        for check in &checks {
            if check.id.is_empty()
                || check.id.len() > 32
                || !check
                    .id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!(
                    "check id {:?}: 1-32 letters, digits, - or _",
                    check.id
                ));
            }
            if seen.contains(&check.id) {
                return Err(format!("check id {:?} is used twice", check.id));
            }
            seen.push(check.id.clone());
            let command = check.command.trim();
            if command.is_empty() || command.len() > MAX_COMMAND_BYTES {
                return Err(format!(
                    "check {}: its command is 1-{MAX_COMMAND_BYTES} bytes",
                    check.id
                ));
            }
        }
        if !checks.iter().any(|c| c.kind == CheckKind::Deliverable) {
            return Err(
                "an oracle needs a deliverable check: one that says the goal is met".into(),
            );
        }
        Ok(Self { version, checks })
    }

    /// Deliverable checks: what done is.
    pub fn deliverables(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| c.kind == CheckKind::Deliverable)
            .count()
    }

    /// Parse `ID=COMMAND` (the CLI's `--check`).
    pub fn parse_check(raw: &str, kind: CheckKind, held_out: bool) -> Result<OracleCheck, String> {
        let (id, command) = raw
            .split_once('=')
            .ok_or_else(|| format!("check {raw:?}: ID=COMMAND"))?;
        Ok(OracleCheck {
            id: id.trim().to_owned(),
            kind,
            command: command.trim().to_owned(),
            held_out,
        })
    }
}

/// When the hub stops a loop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stops {
    pub iterations: u32,
    /// Percentage points of the weekly quota the loop may use.
    pub quota_pct: f64,
    /// Iterations in a row with nothing kept.
    pub stall: u32,
    /// How long one iteration's session may work.
    pub minutes: u32,
    /// How long one check may run.
    #[serde(default = "default_check_secs")]
    pub check_secs: u32,
}

fn default_check_secs() -> u32 {
    DEFAULT_CHECK_SECS
}

impl Default for Stops {
    fn default() -> Self {
        Self {
            iterations: DEFAULT_ITERATIONS,
            quota_pct: DEFAULT_QUOTA_PCT,
            stall: DEFAULT_STALL,
            minutes: DEFAULT_MINUTES,
            check_secs: DEFAULT_CHECK_SECS,
        }
    }
}

impl Stops {
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=MAX_ITERATIONS).contains(&self.iterations) {
            return Err(format!("iterations: 1-{MAX_ITERATIONS}"));
        }
        if !(self.quota_pct > 0.0 && self.quota_pct <= 100.0) {
            return Err("quota: more than 0 and at most 100 (percent of the weekly quota)".into());
        }
        if self.stall == 0 {
            return Err("stall: at least 1".into());
        }
        if !(1..=24 * 60).contains(&self.minutes) {
            return Err("minutes per iteration: 1-1440".into());
        }
        if !(1..=3600).contains(&self.check_secs) {
            return Err("seconds per check: 1-3600".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoopState {
    /// Saved, not started.
    Draft,
    Running,
    /// Started, held after the current iteration.
    Paused,
    /// Stopped by a stop or the operator before every deliverable passed.
    Stopped,
    /// Every deliverable passed.
    Done,
}

impl LoopState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Done => "done",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// More deliverables pass than ever before: its tree is kept.
    Kept,
    /// No more pass: logged, its tree reverted (a result, not a waste).
    Negative,
    /// Fewer pass, or it changed a file a check names: reverted.
    Reverted,
    /// The iteration did not run to a result (its session did not start,
    /// or the operator stopped it). A timed-out one is still judged.
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Negative => "negative",
            Self::Reverted => "reverted",
            Self::Failed => "failed",
        }
    }
}

/// One check's result in one iteration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub id: String,
    pub passed: bool,
    /// `exit 1`, `timed out after 600s`.
    pub status: String,
    /// The tail of its output.
    pub output: String,
    pub took_ms: u64,
}

/// What an iteration's session did, from the hub's telemetry (not the
/// agent's account of it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipts {
    pub calls: u32,
    /// Pages fetched and searches run (their targets).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fetched: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edited: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}

/// A finished iteration: one row of the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Iteration {
    pub n: u32,
    pub session: String,
    pub session_name: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub outcome: Outcome,
    /// Why, in a line.
    pub why: String,
    pub oracle_version: u32,
    pub results: Vec<CheckResult>,
    /// Deliverable checks that passed.
    pub delivered: u32,
    /// The commit its tree was kept at (a kept iteration in a git loop).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Files it changed (git loops).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// The weekly quota used (percent) when it ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_pct: Option<f64>,
    pub receipts: Receipts,
    /// The operator's note it ran under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The end of its closing message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Its session works.
    Working,
    /// The hub runs the oracle on what it left.
    Checking,
}

/// The iteration under way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Current {
    pub n: u32,
    pub session: String,
    pub session_name: String,
    pub phase: Phase,
    pub started_at: DateTime<Utc>,
    /// The commit it started from (git loops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Why its session's work ended early (timed out, its process died).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cut: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Loop {
    pub id: String,
    pub name: String,
    pub goal: String,
    pub workspace_id: String,
    /// The workspace folder it works in.
    pub folder: PathBuf,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "AgentLaunch::is_empty")]
    pub launch: AgentLaunch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Its own worktree (a git folder), cut when it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    pub oracle: Oracle,
    pub stops: Stops,
    pub state: LoopState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    /// The weekly quota used (percent) when it started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_base: Option<f64>,
    /// The operator's note for the next iteration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The most deliverables any iteration passed.
    #[serde(default)]
    pub best: u32,
    /// Iterations in a row with nothing kept.
    #[serde(default)]
    pub stall: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<Current>,
    #[serde(default)]
    pub iterations: Vec<Iteration>,
}

impl Loop {
    /// Where its iterations work.
    pub fn dir(&self) -> &Path {
        self.worktree.as_ref().map_or(&self.folder, |w| &w.path)
    }

    /// The next iteration's number.
    pub fn next_n(&self) -> u32 {
        self.iterations.last().map_or(1, |i| i.n + 1)
    }

    /// Weekly quota the loop has used (percentage points), as of `now_pct`.
    pub fn quota_used(&self, now_pct: Option<f64>) -> Option<f64> {
        Some((now_pct? - self.quota_base?).max(0.0))
    }

    /// Why it must stop now (between iterations), if it must: every
    /// deliverable passed, the iteration cap, the stall cap, the quota.
    pub fn due_stop(&self, quota_now: Option<f64>) -> Option<(LoopState, String)> {
        let total = u32::try_from(self.oracle.deliverables()).unwrap_or(u32::MAX);
        if self.best >= total && !self.iterations.is_empty() {
            return Some((
                LoopState::Done,
                format!("all {total} deliverable check(s) pass"),
            ));
        }
        let ran = u32::try_from(self.iterations.len()).unwrap_or(u32::MAX);
        if ran >= self.stops.iterations {
            return Some((
                LoopState::Stopped,
                format!("iteration cap ({} iterations)", self.stops.iterations),
            ));
        }
        if self.stall >= self.stops.stall {
            return Some((
                LoopState::Stopped,
                format!(
                    "stall: {} iterations in a row with nothing kept",
                    self.stall
                ),
            ));
        }
        if let Some(used) = self.quota_used(quota_now)
            && used >= self.stops.quota_pct
        {
            return Some((
                LoopState::Stopped,
                format!(
                    "quota: used {used:.1}% of the weekly quota (stop at {:.1}%)",
                    self.stops.quota_pct
                ),
            ));
        }
        None
    }
}

/// Deliverable checks among `results` that passed.
pub fn delivered(oracle: &Oracle, results: &[CheckResult]) -> u32 {
    let n = oracle
        .checks
        .iter()
        .filter(|c| c.kind == CheckKind::Deliverable)
        .filter(|c| results.iter().any(|r| r.id == c.id && r.passed))
        .count();
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// The verdict on an iteration: its outcome and why. `touched`: a file a
/// check names that it changed. `revertible`: its tree can be put back
/// (a git loop).
pub fn judge(
    best: u32,
    delivered: u32,
    total: u32,
    touched: Option<&str>,
    revertible: bool,
) -> (Outcome, String) {
    if let Some(path) = touched {
        return (
            Outcome::Reverted,
            format!("it changed {path}, which the oracle runs: its work is not counted"),
        );
    }
    if delivered > best {
        return (
            Outcome::Kept,
            format!("{delivered} of {total} deliverables pass (was {best})"),
        );
    }
    if delivered < best && revertible {
        return (
            Outcome::Reverted,
            format!("{delivered} of {total} deliverables pass, fewer than the {best} kept"),
        );
    }
    (
        Outcome::Negative,
        format!(
            "{delivered} of {total} deliverables pass, no more than the {best} kept{}",
            if revertible {
                ""
            } else {
                " (not a git folder: its changes stay)"
            }
        ),
    )
}

/// A file the oracle runs (a check's program or script, not the files it
/// inspects, which are the deliverables) that `changed` holds.
pub fn touched_oracle(oracle: &Oracle, changed: &[String]) -> Option<String> {
    const INTERPRETERS: [&str; 12] = [
        "sh", "bash", "zsh", "python", "python3", "node", "deno", "bun", "ruby", "perl", "uv",
        "env",
    ];
    const SCRIPTS: [&str; 9] = [
        ".sh", ".bash", ".py", ".js", ".mjs", ".ts", ".rb", ".pl", ".lua",
    ];
    for check in &oracle.checks {
        for segment in check.command.split(['\n', ';', '|', '&']) {
            let words: Vec<&str> = segment
                .split(|c: char| c.is_whitespace() || "'\"()<>".contains(c))
                .filter(|w| !w.is_empty())
                .collect();
            let mut run: Vec<&str> = words.first().copied().into_iter().collect();
            if words.first().is_some_and(|w| INTERPRETERS.contains(w)) {
                run.extend(words.iter().skip(1).find(|w| !w.starts_with('-')));
            }
            run.extend(
                words
                    .iter()
                    .filter(|w| SCRIPTS.iter().any(|e| w.ends_with(e))),
            );
            for word in run {
                let word = word.trim_start_matches("./");
                if let Some(hit) = changed.iter().find(|p| p.as_str() == word) {
                    return Some(hit.clone());
                }
            }
        }
    }
    None
}

/// The prompt an iteration's session starts with: the goal, the visible
/// checks and how they last ran, the ledger so far, the operator's note,
/// and the rules. Held-out checks are counted, never shown.
pub fn prompt(lp: &Loop, n: u32, note: Option<&str>) -> String {
    let visible: Vec<&OracleCheck> = lp.oracle.checks.iter().filter(|c| !c.held_out).collect();
    let held = lp.oracle.checks.len() - visible.len();
    let total = lp.oracle.deliverables();
    let mut out = format!(
        "You are iteration {n} of at most {} of the loop \"{}\", run by the flywheel hub.\n\n\
         Goal:\n{}\n\n",
        lp.stops.iterations,
        lp.name,
        lp.goal.trim()
    );
    out.push_str(&format!(
        "When your turn ends, the hub runs the loop's oracle on this directory: {} check(s), \
         {total} of them deliverables (the goal is met when every deliverable passes). \
         {held} of them are held out: you will not see them or their results. A check passes \
         when its command exits 0.\n\n",
        lp.oracle.checks.len()
    ));
    let last = lp.iterations.last();
    out.push_str("The checks you can see:\n");
    for check in &visible {
        let result = last.and_then(|i| i.results.iter().find(|r| r.id == check.id));
        let line = format!(
            "- {} ({}): `{}`{}",
            check.id,
            match check.kind {
                CheckKind::Deliverable => "deliverable",
                CheckKind::Form => "form",
            },
            check.command.trim(),
            match result {
                Some(r) if r.passed => " -- passed last iteration".to_owned(),
                Some(r) => format!(
                    " -- FAILED last iteration ({}):\n    {}",
                    r.status,
                    tail(&r.output, 600).replace('\n', "\n    ")
                ),
                None => String::new(),
            }
        );
        out.push_str(clip(&line, PROMPT_CHECK_BYTES));
        out.push('\n');
    }
    if !lp.iterations.is_empty() {
        out.push_str("\nThe ledger so far (oldest first):\n");
        let skip = lp.iterations.len().saturating_sub(8);
        for it in lp.iterations.iter().skip(skip) {
            let line = format!(
                "- iteration {}: {} -- {}",
                it.n,
                it.outcome.as_str(),
                it.why
            );
            out.push_str(clip(&line, PROMPT_LEDGER_BYTES));
            out.push('\n');
            if let Some(ending) = &it.ending {
                let said = format!("  it said: {}", tail(ending, 300).replace('\n', " "));
                out.push_str(clip(&said, PROMPT_LEDGER_BYTES));
                out.push('\n');
            }
        }
        out.push_str(
            "Kept work is in this directory; negative and reverted iterations' changes were \
             undone.\n",
        );
    }
    if let Some(note) = note.filter(|n| !n.trim().is_empty()) {
        out.push_str(&format!(
            "\nThe operator's note for this iteration:\n{}\n",
            note.trim()
        ));
    }
    out.push_str(
        "\nRules:\n\
         - Do one iteration's worth of work toward the goal, in this directory, then end your \
         turn. The hub commits what you leave; do not push.\n\
         - Do not edit any script or program a check runs: an iteration that does is \
         reverted.\n\
         - Do not ask the operator anything and do not wait for an answer: no one is watching \
         this iteration. If you are stuck, say what blocked you in your closing message.\n\
         - Close with a short report: what you did, what you found, what the next iteration \
         should try.\n",
    );
    // Check output may hold a NUL, which cannot travel in argv.
    out.replace('\0', "")
}

/// The most of one check's line (command and last failure) a prompt
/// shows, and of one ledger line: with the goal and note at their
/// largest, 20 checks and 8 rows stay under an initial prompt's limit.
const PROMPT_CHECK_BYTES: usize = 900;
const PROMPT_LEDGER_BYTES: usize = 250;

/// The first `max` bytes of `text`, cut at a char boundary.
fn clip(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Whether the operator trusts `dir` in Claude Code's global config
/// (`.claude.json`): `dir` or a folder above it has its trust dialog
/// accepted. Claude itself asks again in a new folder (a worktree) even
/// under a trusted one: see [`trust_in_claude`].
pub fn claude_trusts(config: &serde_json::Value, dir: &std::path::Path) -> bool {
    let projects = &config["projects"];
    dir.ancestors().any(|d| {
        d.to_str()
            .is_some_and(|d| projects[d]["hasTrustDialogAccepted"].as_bool() == Some(true))
    })
}

/// Mark `dir` trusted in Claude Code's global config, as accepting its
/// trust dialog there would (its other fields kept). `false`: it was.
pub fn trust_in_claude(config: &mut serde_json::Value, dir: &str) -> bool {
    if config["projects"][dir]["hasTrustDialogAccepted"].as_bool() == Some(true) {
        return false;
    }
    if !config["projects"].is_object() {
        config["projects"] = serde_json::json!({});
    }
    let entry = &mut config["projects"][dir];
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    entry["hasTrustDialogAccepted"] = true.into();
    true
}

/// The last `max` bytes of `text`, cut at a char boundary.
pub fn tail(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// Receipts from a session's tool calls: `(tool name, its target)`.
pub fn receipts<'a>(calls: impl IntoIterator<Item = (&'a str, Option<&'a str>)>) -> Receipts {
    let mut out = Receipts::default();
    let push = |list: &mut Vec<String>, item: &str| {
        if list.len() < MAX_RECEIPTS && !list.iter().any(|x| x == item) {
            list.push(item.to_owned());
        }
    };
    for (name, target) in calls {
        out.calls += 1;
        let Some(target) = target.filter(|t| !t.is_empty()) else {
            continue;
        };
        match name {
            "WebFetch" | "WebSearch" | "web_search" | "fetch" => push(&mut out.fetched, target),
            "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "apply_patch" => {
                push(&mut out.edited, target);
            }
            "Bash" | "shell" | "exec_command" => push(&mut out.commands, target),
            _ => {}
        }
    }
    out
}

/// Every loop on the hub, as saved.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoopsDoc {
    #[serde(default)]
    pub loops: Vec<Loop>,
}

impl LoopsDoc {
    /// Read `dir/loops.json` (none: empty).
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(FILE);
        match std::fs::read(&path) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Write it whole (a temp file renamed over the old one).
    pub fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join(FILE);
        let tmp = dir.join(format!("{FILE}.tmp"));
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(id: &str, kind: CheckKind, held_out: bool) -> OracleCheck {
        OracleCheck {
            id: id.into(),
            kind,
            command: format!("test -f {id}.md"),
            held_out,
        }
    }

    fn lp() -> Loop {
        Loop {
            id: "l1".into(),
            name: "research".into(),
            goal: "Find three things.".into(),
            workspace_id: "w".into(),
            folder: "/tmp/x".into(),
            kind: SessionKind::Claude,
            launch: AgentLaunch::default(),
            account: None,
            worktree: None,
            oracle: Oracle::new(
                1,
                vec![
                    check("D-1", CheckKind::Deliverable, false),
                    check("D-2", CheckKind::Deliverable, true),
                    check("F-1", CheckKind::Form, false),
                ],
            )
            .unwrap(),
            stops: Stops::default(),
            state: LoopState::Running,
            stop_reason: None,
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
            quota_base: Some(10.0),
            note: None,
            best: 0,
            stall: 0,
            current: None,
            iterations: Vec::new(),
        }
    }

    fn result(id: &str, passed: bool) -> CheckResult {
        CheckResult {
            id: id.into(),
            passed,
            status: if passed { "exit 0" } else { "exit 1" }.into(),
            output: if passed { "" } else { "missing SECRET-HELD" }.into(),
            took_ms: 1,
        }
    }

    #[test]
    fn the_largest_valid_loop_still_fits_an_initial_prompt() {
        let mut lp = lp();
        lp.goal = "g".repeat(MAX_GOAL_BYTES);
        lp.oracle = Oracle::new(
            1,
            (0..MAX_CHECKS)
                .map(|i| OracleCheck {
                    id: format!("{i:0>32}"),
                    kind: CheckKind::Deliverable,
                    command: "c".repeat(MAX_COMMAND_BYTES),
                    held_out: false,
                })
                .collect(),
        )
        .unwrap();
        let failing: Vec<CheckResult> = lp
            .oracle
            .checks
            .iter()
            .map(|c| CheckResult {
                id: c.id.clone(),
                passed: false,
                status: "exit 1".into(),
                output: "\n\0".repeat(CHECK_TAIL_BYTES),
                took_ms: 1,
            })
            .collect();
        for n in 1..=12 {
            lp.iterations.push(Iteration {
                n,
                session: "s".into(),
                session_name: "s".into(),
                started_at: Utc::now(),
                finished_at: Utc::now(),
                outcome: Outcome::Negative,
                why: "w".repeat(2000),
                oracle_version: 1,
                results: failing.clone(),
                delivered: 0,
                commit: None,
                changed: Vec::new(),
                cost_usd: None,
                quota_pct: None,
                receipts: Receipts::default(),
                note: None,
                ending: Some("e".repeat(5000)),
            });
        }
        let text = prompt(&lp, 13, Some(&"n".repeat(MAX_NOTE_BYTES)));
        assert!(
            crate::agent::validate_prompt(Some(&text)).is_ok(),
            "{} bytes",
            text.len()
        );
    }

    #[test]
    fn claude_trust_is_the_folder_or_one_above_it() {
        let config = serde_json::json!({"projects": {
            "/home/u/code": {"hasTrustDialogAccepted": true},
            "/tmp/x": {"hasTrustDialogAccepted": false}
        }});
        let p = std::path::Path::new;
        assert!(claude_trusts(
            &config,
            p("/home/u/code/repo.worktrees/loop-a")
        ));
        assert!(!claude_trusts(&config, p("/tmp/x.worktrees/loop-a")));
        assert!(!claude_trusts(&config, p("/tmp/x")));
        assert!(!claude_trusts(&serde_json::json!({}), p("/home/u/code")));
        let mut config = serde_json::json!({"projects": {"/w": {"allowedTools": ["x"]}}, "k": 1});
        assert!(trust_in_claude(&mut config, "/w"));
        assert!(!trust_in_claude(&mut config, "/w"));
        assert_eq!(config["projects"]["/w"]["allowedTools"][0], "x");
        assert!(claude_trusts(&config, p("/w")) && config["k"] == 1);
    }

    #[test]
    fn an_oracle_needs_a_deliverable_and_unique_ids() {
        assert!(Oracle::new(1, vec![check("F", CheckKind::Form, false)]).is_err());
        assert!(
            Oracle::new(
                1,
                vec![
                    check("A", CheckKind::Deliverable, false),
                    check("A", CheckKind::Form, false)
                ]
            )
            .is_err()
        );
        let parsed = Oracle::parse_check("D-1=test -f x", CheckKind::Deliverable, true).unwrap();
        assert_eq!(
            (parsed.id.as_str(), parsed.command.as_str()),
            ("D-1", "test -f x")
        );
        assert!(Oracle::parse_check("no-equals", CheckKind::Form, false).is_err());
    }

    #[test]
    fn more_deliverables_keep_no_more_is_negative_fewer_or_a_touched_oracle_reverts() {
        assert_eq!(judge(0, 1, 2, None, true).0, Outcome::Kept);
        assert_eq!(judge(1, 1, 2, None, true).0, Outcome::Negative);
        assert_eq!(judge(2, 1, 2, None, true).0, Outcome::Reverted);
        assert_eq!(
            judge(2, 1, 2, None, false).0,
            Outcome::Negative,
            "nothing to revert"
        );
        assert_eq!(judge(0, 2, 2, Some("oracle.sh"), true).0, Outcome::Reverted);
        let oracle = Oracle::new(
            1,
            vec![OracleCheck {
                id: "D".into(),
                kind: CheckKind::Deliverable,
                command: "sh ./scripts/oracle.sh && test -f out.md".into(),
                held_out: false,
            }],
        )
        .unwrap();
        assert_eq!(
            touched_oracle(&oracle, &["notes.md".into(), "scripts/oracle.sh".into()]),
            Some("scripts/oracle.sh".into())
        );
        assert_eq!(touched_oracle(&oracle, &["notes.md".into()]), None);
        assert_eq!(
            touched_oracle(&oracle, &["out.md".into()]),
            None,
            "a file a check reads is the deliverable"
        );
        let runs = Oracle::new(
            1,
            vec![OracleCheck {
                id: "D".into(),
                kind: CheckKind::Deliverable,
                command: "python3 -u grade.py report.md | ./check && grep -q x report.md".into(),
                held_out: false,
            }],
        )
        .unwrap();
        for ran in ["grade.py", "check"] {
            assert_eq!(touched_oracle(&runs, &[ran.into()]), Some(ran.into()));
        }
        assert_eq!(touched_oracle(&runs, &["report.md".into()]), None);
        assert_eq!(delivered(&oracle, &[result("D", true)]), 1);
    }

    #[test]
    fn the_hub_stops_a_loop_on_done_the_caps_and_the_quota() {
        let mut l = lp();
        assert_eq!(l.due_stop(Some(12.0)), None);
        l.iterations.push(Iteration {
            n: 1,
            session: "s".into(),
            session_name: "s".into(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            outcome: Outcome::Negative,
            why: String::new(),
            oracle_version: 1,
            results: vec![],
            delivered: 0,
            commit: None,
            changed: vec![],
            cost_usd: None,
            quota_pct: None,
            receipts: Receipts::default(),
            note: None,
            ending: None,
        });
        assert_eq!(
            l.due_stop(Some(40.0)).map(|s| s.0),
            Some(LoopState::Stopped),
            "30 points used of 25"
        );
        assert_eq!(l.due_stop(None), None, "no reading: no quota stop");
        l.stall = 3;
        assert!(l.due_stop(None).unwrap().1.starts_with("stall"));
        l.stall = 0;
        l.stops.iterations = 1;
        assert!(l.due_stop(None).unwrap().1.starts_with("iteration cap"));
        l.best = 2;
        assert_eq!(l.due_stop(None).map(|s| s.0), Some(LoopState::Done));
    }

    #[test]
    fn the_prompt_shows_visible_checks_and_their_failures_never_held_out_ones() {
        let mut l = lp();
        let first = prompt(&l, 1, Some("start with the docs"));
        assert!(first.contains("iteration 1 of at most 12"));
        assert!(first.contains("D-1 (deliverable): `test -f D-1.md`"));
        assert!(first.contains("F-1 (form)"));
        assert!(!first.contains("D-2"), "held out: {first}");
        assert!(first.contains("1 of them are held out"));
        assert!(first.contains("start with the docs"));
        l.iterations.push(Iteration {
            n: 1,
            session: "s".into(),
            session_name: "research-it1".into(),
            started_at: Utc::now(),
            finished_at: Utc::now(),
            outcome: Outcome::Negative,
            why: "0 of 2 deliverables pass".into(),
            oracle_version: 1,
            results: vec![
                result("D-1", false),
                result("D-2", false),
                result("F-1", true),
            ],
            delivered: 0,
            commit: None,
            changed: vec![],
            cost_usd: None,
            quota_pct: None,
            receipts: Receipts::default(),
            note: None,
            ending: Some("I read the docs.".into()),
        });
        let second = prompt(&l, 2, None);
        assert!(second.contains("FAILED last iteration (exit 1)"));
        assert!(second.contains("iteration 1: negative -- 0 of 2 deliverables pass"));
        assert!(second.contains("it said: I read the docs."));
        assert_eq!(
            second.matches("SECRET-HELD").count(),
            1,
            "only the visible failure's output"
        );
        assert!(!second.contains("D-2"));
    }

    #[test]
    fn receipts_are_read_from_tool_calls() {
        let r = receipts([
            ("WebFetch", Some("https://a.example/docs")),
            ("WebFetch", Some("https://a.example/docs")),
            ("Write", Some("report.md")),
            ("Bash", Some("ls")),
            ("Read", Some("x")),
            ("Bash", None),
        ]);
        assert_eq!(r.calls, 6);
        assert_eq!(r.fetched, ["https://a.example/docs"]);
        assert_eq!(r.edited, ["report.md"]);
        assert_eq!(r.commands, ["ls"]);
    }
}
