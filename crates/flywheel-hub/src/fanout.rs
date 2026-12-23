mod engine;
mod facts;
pub mod promote;
mod request;
mod runner;
mod view;

pub use engine::{
    CleanupItem, CleanupReport, CleanupRequest, Fanouts, FixPlan, PickPlan, PickReport,
    RebaseReport,
};
pub use promote::{Promotion, TaskOrigin};
use request::default_true;
pub(crate) use request::unique_name;
pub use request::{
    CandidateSpec, CreateFanout, Validated, default_name, fix_prompt, hidden_error, pin_graders,
    pins_broken, tampered, task_name,
};
pub use runner::{Cancel, GradeRequest, GraderRunner, GradingControl, RunnerError};
pub use view::{
    CandidateView, Counts, FINISHED_TAIL_CHARS, FanoutView, Phase, Verdict, finished_payload,
    phase_of, rank, verdict_of,
};

use crate::agent::{AgentLaunch, SessionKind};
use crate::git::WorktreeRef;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const MIN_CANDIDATES: usize = 2;
pub const MAX_CANDIDATES: usize = 6;
pub const MAX_GRADERS: usize = 8;
pub const MAX_GRADER_BYTES: usize = 4096;
pub const MAX_GRADER_NAME_CHARS: usize = 64;
pub const DEFAULT_TIMEOUT_SECS: u64 = 900;
pub const MAX_TIMEOUT_SECS: u64 = 4 * 3600;
pub const MAX_FANOUTS: usize = 50;
pub const MAX_PROTECT: usize = 32;
pub const TAIL_BYTES: usize = 8 * 1024;
pub const MAX_PIN_BYTES: u64 = 1024 * 1024;
pub const MAX_GRADING: usize = 2;
pub const MAX_LOOSE: usize = 3;
pub const COMMIT_INSTRUCTION: &str = "When you are done, commit your source changes on the \
     current branch (not .env files, keys, credentials, .claude/settings.local.json, or build \
     output) with a short message, and stop.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderSpec {
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held_out: bool,
}

impl GraderSpec {
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.run)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum GraderInput {
    Run(String),
    Spec(GraderSpec),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraderStatus {
    Passed,
    Failed,
    Timeout,
    Signal,
    SpawnFailure,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraderRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub run: String,
    pub status: GraderStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub duration_ms: u64,
    #[serde(default)]
    pub stdout: String,
    #[serde(default)]
    pub stderr: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stdout_truncated: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stderr_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held_out: bool,
}

impl GraderRun {
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.run)
    }

    pub fn passed(&self) -> bool {
        self.status == GraderStatus::Passed
    }

    pub fn outcome(&self) -> String {
        match self.status {
            GraderStatus::Passed => "passed".to_owned(),
            GraderStatus::Failed => match self.exit_code {
                Some(code) => format!("exit {code}"),
                None => "failed".to_owned(),
            },
            GraderStatus::Timeout => match &self.detail {
                Some(detail) => format!("timed out ({detail})"),
                None => "timed out".to_owned(),
            },
            GraderStatus::Signal => match self.signal {
                Some(signal) => format!("killed by signal {signal}"),
                None => "killed by a signal".to_owned(),
            },
            GraderStatus::SpawnFailure => match &self.detail {
                Some(detail) => format!("could not start: {detail}"),
                None => "could not start".to_owned(),
            },
            GraderStatus::Skipped => "skipped (an earlier grader failed)".to_owned(),
        }
    }

    pub fn skipped(spec: &GraderSpec) -> Self {
        Self {
            name: spec.name.clone(),
            run: spec.run.clone(),
            status: GraderStatus::Skipped,
            exit_code: None,
            signal: None,
            duration_ms: 0,
            stdout: String::new(),
            stderr: String::new(),
            stdout_truncated: false,
            stderr_truncated: false,
            detail: None,
            held_out: spec.held_out,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    Done,
    Exit,
    Manual,
    Rebase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    pub trigger: Trigger,
    pub queued_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStat {
    pub files: u32,
    pub insertions: u64,
    pub deletions: u64,
    #[serde(default)]
    pub untracked: u32,
}

impl DiffStat {
    pub fn lines(&self) -> u64 {
        self.insertions + self.deletions
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Grade {
    pub trigger: Trigger,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub duration_ms: u64,
    pub head: Option<String>,
    pub dirty: u32,
    pub untracked: u32,
    pub tree: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub moved: bool,
    pub passed: bool,
    pub graders: Vec<GraderRun>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tampered: Vec<String>,
    pub diff: DiffStat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default)]
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub operator: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loose: Vec<String>,
}

impl Grade {
    pub fn uncommitted(&self) -> Option<String> {
        if self.clean() {
            return None;
        }
        let all = (self.dirty + self.untracked) as usize;
        let mut named = self.loose.join(", ");
        if !self.loose.is_empty() && all > self.loose.len() {
            named.push_str(&format!(" and {} more", all - self.loose.len()));
        }
        let named = if named.is_empty() {
            String::new()
        } else {
            format!(" ({named})")
        };
        Some(format!(
            "it was graded with uncommitted changes{named}: commit them (Review, Commit all), or \
             delete what is not part of the work, then re-grade"
        ))
    }

    pub fn clean(&self) -> bool {
        self.dirty == 0 && self.untracked == 0
    }

    pub fn no_change(&self) -> bool {
        self.diff.files == 0
    }

    pub fn graders_passed(&self) -> usize {
        self.graders.iter().filter(|g| g.passed()).count()
    }

    pub fn first_failure(&self) -> Option<&GraderRun> {
        self.graders
            .iter()
            .find(|g| !g.passed() && g.status != GraderStatus::Skipped)
    }

    pub fn failure(&self) -> Option<String> {
        if self.passed {
            return None;
        }
        if let Some(error) = &self.error {
            return Some(format!("grading failed: {error}"));
        }
        if !self.tampered.is_empty() {
            return Some(format!(
                "changed protected path{} {}",
                if self.tampered.len() == 1 { "" } else { "s" },
                self.tampered.join(", ")
            ));
        }
        self.first_failure()
            .map(|g| format!("fails `{}` ({})", g.label(), g.outcome()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cleaned {
    pub at: DateTime<Utc>,
    pub branch_deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub label: String,
    pub session_id: String,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "AgentLaunch::is_empty")]
    pub launch: AgentLaunch,
    pub worktree: WorktreeRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grade: Option<Grade>,
    #[serde(default)]
    pub gradings: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leftovers: Vec<crate::leftovers::Leftover>,
    #[serde(default)]
    pub fixes: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleaned: Option<Cleaned>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Winner {
    pub label: String,
    pub head: String,
    pub base: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub path: PathBuf,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub held_out: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Fanout {
    pub id: String,
    pub name: String,
    pub workspace_id: String,
    pub repo: PathBuf,
    pub base: String,
    pub base_sha: String,
    pub prompt: String,
    #[serde(default)]
    pub commit_instruction: bool,
    pub graders: Vec<GraderSpec>,
    pub timeout_secs: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protect: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pins: Vec<Pin>,
    pub created_at: DateTime<Utc>,
    pub candidates: Vec<Candidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub winner: Option<Winner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<TaskOrigin>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promoted: Vec<Promotion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seen_graded_at: Option<DateTime<Utc>>,
}

impl Fanout {
    pub fn sent_prompt(&self) -> String {
        sent_prompt(&self.prompt, self.commit_instruction)
    }

    pub fn candidate(&self, label: &str) -> Option<&Candidate> {
        self.candidates.iter().find(|c| c.label == label)
    }

    pub fn candidate_mut(&mut self, label: &str) -> Option<&mut Candidate> {
        self.candidates.iter_mut().find(|c| c.label == label)
    }

    pub fn graded_at(&self) -> Option<DateTime<Utc>> {
        self.candidates
            .iter()
            .filter_map(|c| c.grade.as_ref().map(|g| g.finished_at))
            .max()
    }

    pub fn open(&self) -> bool {
        self.winner.is_none()
    }

    pub fn graded_sessions(&self) -> impl Iterator<Item = &str> {
        self.candidates
            .iter()
            .filter(|c| self.open() && c.cleaned.is_none())
            .map(|c| c.session_id.as_str())
    }

    pub fn needs_you(&self) -> bool {
        self.open()
            && self
                .graded_at()
                .is_some_and(|at| self.seen_graded_at.is_none_or(|seen| seen < at))
    }

    pub fn mark_seen(&mut self, graded_at: DateTime<Utc>) -> bool {
        let Some(latest) = self.graded_at() else {
            return false;
        };
        let mark = graded_at.min(latest);
        if self.seen_graded_at.is_some_and(|seen| seen >= mark) {
            return false;
        }
        self.seen_graded_at = Some(mark);
        true
    }
}

pub fn sent_prompt(prompt: &str, commit_instruction: bool) -> String {
    if commit_instruction {
        format!("{}\n\n{COMMIT_INSTRUCTION}", prompt.trim_end())
    } else {
        prompt.to_owned()
    }
}

#[cfg(test)]
mod tests;
