mod actions;
mod integrate;
mod model;
mod plan;
pub mod runner;
mod session;
mod suspects;

pub use actions::{abort, check_message, commit, merge, pr, push, rebase};
pub(crate) use integrate::LEFT_BEHIND;
pub use integrate::{PrRequest, gh_status, plan_abort, plan_merge, plan_pr, plan_rebase};
pub use model::{
    BaseView, BranchDiff, Commit, DiffPage, FileChange, FileSet, Remote, Review, Scope, Untracked,
    UpstreamView, branch_diff, diff, read,
};
pub use plan::{FileCount, Outcome, Plan, Planned, PrDefaults, Ran, plan_commit, plan_push};
pub(crate) use session::MergeVia;
pub use session::{Action, ActionReport, AgentRef, AskKind, AskPlan, FanoutRef, SessionReview};

use crate::git::WorktreeRef;
use runner::{Output, RunError, Spec};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const MAX_COMMITS: usize = 200;
pub const MAX_FILES: usize = 1000;
pub const MAX_DIFF_BYTES: usize = 8 * 1024 * 1024;
pub const DIFF_PAGE_LINES: usize = 2000;
const RAN_OUTPUT_BYTES: usize = 8 * 1024;
const READ_LIMIT: usize = 4 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(20);
const COMMIT_TIMEOUT: Duration = Duration::from_secs(300);
const PUSH_TIMEOUT: Duration = Duration::from_secs(300);
const REBASE_TIMEOUT: Duration = Duration::from_secs(120);
const MERGE_TIMEOUT: Duration = Duration::from_secs(120);
const GH_TIMEOUT: Duration = Duration::from_secs(60);
const GH_STATUS_TIMEOUT: Duration = Duration::from_secs(15);
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_TITLE_CHARS: usize = 256;

#[derive(Debug, Clone)]
pub struct Tools {
    pub git: String,
    pub gh: String,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            git: "git".into(),
            gh: "gh".into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Target {
    pub dir: PathBuf,
    pub base: Option<String>,
    pub base_source: BaseSource,
    pub worktree: Option<WorktreeRef>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BaseSource {
    Worktree,
    Given,
    Upstream,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    Invalid(String),
    Conflict(String),
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m) | Self::Conflict(m) => f.write_str(m),
        }
    }
}

impl From<RunError> for ActionError {
    fn from(e: RunError) -> Self {
        Self::Conflict(e.to_string())
    }
}

struct Git<'a> {
    program: &'a str,
    dir: &'a Path,
}

impl<'a> Git<'a> {
    fn new(tools: &'a Tools, dir: &'a Path) -> Self {
        Self {
            program: &tools.git,
            dir,
        }
    }

    fn spec(&self, args: &[&str], limit: usize, timeout: Duration) -> Spec<'a> {
        Spec {
            program: self.program,
            dir: self.dir,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            stdin: None,
            timeout,
            limit,
        }
    }

    fn raw(&self, args: &[&str], limit: usize) -> Result<Output, String> {
        let mut full = vec!["--no-optional-locks"];
        full.extend_from_slice(args);
        runner::run(&self.spec(&full, limit, READ_TIMEOUT)).map_err(|e| e.to_string())
    }

    fn out(&self, args: &[&str]) -> Result<String, String> {
        let output = self.raw(args, READ_LIMIT)?;
        if !output.success() {
            return Err(output.error_text());
        }
        Ok(output.stdout_text().trim_end().to_owned())
    }

    fn maybe(&self, args: &[&str]) -> Option<String> {
        self.out(args).ok().filter(|s| !s.is_empty())
    }
}

pub fn toplevel(tools: &Tools, dir: &Path) -> Option<PathBuf> {
    Git::new(tools, dir)
        .maybe(&["rev-parse", "--show-toplevel"])
        .map(PathBuf::from)
}

pub fn resolves(tools: &Tools, dir: &Path, base: &str) -> bool {
    Git::new(tools, dir)
        .maybe(&["rev-parse", "--verify", "-q", &format!("{base}^{{commit}}")])
        .is_some()
}

#[cfg(test)]
mod tests;
