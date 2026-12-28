mod bases;
mod store;
pub use store::HubStore;

use crate::agent::{AgentLaunch, SessionKind};
use crate::config::home_dir;
use crate::git::WorktreeRef;
use crate::layout::Layout;
use crate::pty::ExitInfo;
use crate::util::Canonical;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const STATE_FILE: &str = "state.json";
pub const STATE_VERSION: u32 = 7;
pub const STATE_VERSION_MIN: u32 = 1;
pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_PENDING_HANDOFFS: usize = 20;
pub const MAX_PENDING_STARTS: usize = 20;
pub const MAX_PENDING_ENDS: usize = 20;
pub const MAX_FOLDERS: usize = 32;
pub const MAX_TEMPLATES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub git: bool,
    #[serde(default)]
    pub missing: bool,
}

impl Folder {
    pub fn at(path: PathBuf, name: Option<String>) -> Self {
        let mut folder = Self {
            path,
            name,
            git: false,
            missing: false,
        };
        folder.refresh();
        folder
    }

    pub fn refresh(&mut self) {
        self.missing = !self.path.is_dir();
        self.git = !self.missing && is_git_root(&self.path);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "WorkspaceRepr", into = "WorkspaceRepr")]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub folders: Vec<Folder>,
    pub created_at: DateTime<Utc>,
}

impl Workspace {
    pub fn has_folder(&self, path: &Path) -> bool {
        self.folders.iter().any(|f| f.path == path)
    }

    pub fn first_folder(&self) -> &Path {
        &self.folders[0].path
    }

    pub fn refresh_disk(&mut self) {
        for folder in &mut self.folders {
            folder.refresh();
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WorkspaceRepr {
    id: String,
    name: String,
    #[serde(default)]
    folders: Option<Vec<Folder>>,
    #[serde(default)]
    repos: Option<Vec<PathBuf>>,
    created_at: DateTime<Utc>,
}

impl From<WorkspaceRepr> for Workspace {
    fn from(repr: WorkspaceRepr) -> Self {
        let folders = match (repr.folders, repr.repos) {
            (Some(folders), _) => folders,
            (None, Some(repos)) => repos
                .into_iter()
                .map(|path| Folder {
                    path,
                    name: None,
                    git: false,
                    missing: false,
                })
                .collect(),
            (None, None) => Vec::new(),
        };
        Self {
            id: repr.id,
            name: repr.name,
            folders,
            created_at: repr.created_at,
        }
    }
}

impl From<Workspace> for WorkspaceRepr {
    fn from(workspace: Workspace) -> Self {
        let repos = workspace.folders.iter().map(|f| f.path.clone()).collect();
        Self {
            id: workspace.id,
            name: workspace.name,
            folders: Some(workspace.folders),
            repos: Some(repos),
            created_at: workspace.created_at,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionState {
    Running,
    Exited {
        #[serde(flatten)]
        exit: ExitInfo,
        at: DateTime<Utc>,
    },
    Stopped {
        at: DateTime<Utc>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clean: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restore_error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_cwd: Option<PathBuf>,
    },
}

impl SessionState {
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn is_restorable(&self) -> bool {
        matches!(self, Self::Stopped { clean: true, .. })
    }

    pub fn stopped(at: DateTime<Utc>, clean: bool) -> Self {
        Self::Stopped {
            at,
            clean,
            restore_error: None,
            last_cwd: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub workspace_id: String,
    pub name: String,
    #[serde(default)]
    pub kind: SessionKind,
    pub cwd: PathBuf,
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(flatten)]
    pub state: SessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<AgentLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewing: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continues: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opened_by: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub handoffs: Vec<PendingHandoff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_sessions: Option<StartPolicy>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub start_requests: Vec<PendingStart>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub starts_made: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_children: Vec<RemoteChild>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ending: Option<Ending>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<EndRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub end_requests: Vec<PendingEnd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stale: Option<Stale>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub never_relaunch: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_build_budget: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: crate::labels::Labels,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rulings: Vec<crate::rulings::Ruling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_state: Option<crate::workstate::WorkState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Continuity::is_empty")]
    pub continuity: Continuity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<LastAnswer>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Continuity {
    pub automatic: bool,
    pub inherited_open: bool,
    pub persistent: Option<String>,
    pub persistent_at: Option<usize>,
    pub last_was_directive: bool,
    pub operator_pause: Option<String>,
    pub operator_messages: Vec<String>,
    pub operator_messages_omitted: bool,
    pub disposition: Option<Disposition>,
}

impl Continuity {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    Outstanding,
    Complete,
    Paused,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastAnswer {
    pub prompt: String,
    pub text: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RelaunchMode {
    Idle,
    #[default]
    SafePoints,
    Off,
}

impl RelaunchMode {
    pub const ALL: [Self; 3] = [Self::Idle, Self::SafePoints, Self::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::SafePoints => "safe-points",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|m| m.as_str() == raw.trim())
            .ok_or_else(|| format!("{raw:?}: expected idle, safe-points, or off"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stale {
    pub since: DateTime<Utc>,
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub now: bool,
    pub mode: RelaunchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hung_up_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gave_up: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum Actor {
    Session(String),
    Operator,
}

impl Actor {
    pub fn session(&self) -> Option<&str> {
        match self {
            Self::Session(id) => Some(id),
            Self::Operator => None,
        }
    }

    pub fn tag(&self) -> String {
        self.session().unwrap_or("operator").to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndMode {
    Graceful,
    AtRest,
    Force,
}

impl EndMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Graceful => "graceful",
            Self::AtRest => "at_rest",
            Self::Force => "force",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndPhase {
    AwaitFinal,
    FinalTurn,
    Settling,
}

impl EndPhase {
    pub fn words(self) -> &'static str {
        match self {
            Self::AwaitFinal => "waiting for its final prompt to be delivered",
            Self::FinalTurn => "running the final prompt's turn",
            Self::Settling => "waiting for it to rest with no tool call or subagent running",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Successor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SessionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto: Option<AutoHandoff>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoHandoff {
    pub pct: u32,
    #[serde(default)]
    pub used: u64,
    #[serde(default)]
    pub limit: u64,
    pub threshold: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DroppedItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    pub preview: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ending {
    pub id: String,
    pub by: Actor,
    pub mode: EndMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_at: Option<DateTime<Utc>>,
    pub phase: EndPhase,
    pub deadline: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dropped: Vec<DroppedItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held: Vec<crate::queue::QueueItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Successor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    pub requested_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<crate::close::CloseChoices>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_close: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessNote {
    pub pid: u32,
    pub command: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub helper: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyNote {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub dirty: u32,
    pub untracked: u32,
    pub unmerged: u32,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub elsewhere: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<String>,
}

impl DirtyNote {
    pub fn at_risk(&self) -> bool {
        self.unreadable.is_some()
            || (!self.shared && self.dirty + self.untracked > 0)
            || self.unmerged > self.elsewhere
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndRecord {
    pub by: Actor,
    pub at: DateTime<Utc>,
    pub mode: EndMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub killed: Vec<ProcessNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dirty: Option<DirtyNote>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<crate::close::CloseRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub handed_on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalWhy {
    NotOwner,
    StartPolicyAsk,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingEnd {
    pub id: String,
    pub target: String,
    pub mode: EndMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace: Option<Successor>,
    pub why: ApprovalWhy,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close: Option<crate::close::CloseChoices>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
pub(crate) fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StartPolicy {
    #[default]
    Ask,
    Allowed,
    Off,
}

impl StartPolicy {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Allowed, Self::Off];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Allowed => "allowed",
            Self::Off => "off",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(raw))
            .ok_or_else(|| format!("{raw:?} is not one of ask, allowed, off"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteChild {
    pub hub_id: String,
    pub session: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingStart {
    pub id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_worktree: Option<crate::git::WorktreeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<AgentLaunch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub created_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: crate::labels::Labels,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_budget: Option<bool>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub top_level: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewing: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spec: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRequest {
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingHandoff {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SessionKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub prompt: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchTemplate {
    pub name: String,
    pub kind: SessionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(flatten)]
    pub launch: AgentLaunch,
    #[serde(default)]
    pub worktree: bool,
    #[serde(default = "Utc::now")]
    pub updated_at: DateTime<Utc>,
}

impl LaunchTemplate {
    pub fn validated(mut self) -> Result<Self, StateError> {
        self.name = validate_name(&self.name)?;
        if !self.kind.is_agent() {
            return Err(StateError::Invalid(format!(
                "a template starts an agent: kind {}",
                crate::agent::agents_or()
            )));
        }
        self.launch = self
            .launch
            .validated(self.kind)
            .map_err(StateError::Invalid)?;
        self.prompt =
            crate::agent::validate_prompt(self.prompt.as_deref()).map_err(StateError::Invalid)?;
        Ok(self)
    }
}

impl SessionRecord {
    pub fn label(&self) -> String {
        format!("{} ({})", self.name, self.id)
    }

    pub fn folder(&self) -> &Path {
        self.worktree.as_ref().map_or(&self.cwd, |w| &w.repo)
    }

    pub fn runs_agent(&self) -> bool {
        self.kind.is_agent() && self.fallback_command.is_none()
    }
}

pub const UNCLEAN_STOP: &str = "the hub was not shut down cleanly (killed or crashed)";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct StateDoc {
    version: u32,
    #[serde(default)]
    workspaces: Vec<Workspace>,
    #[serde(default)]
    sessions: Vec<SessionRecord>,
    #[serde(default)]
    layouts: BTreeMap<String, Layout>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    templates: BTreeMap<String, Vec<LaunchTemplate>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fanouts: Vec<crate::fanout::Fanout>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    queues: BTreeMap<String, crate::queue::SessionQueue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    watches: Vec<crate::watch::Watch>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<crate::changes::Change>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    worktree_bases: BTreeMap<PathBuf, bases::Base>,
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("state file {path}: {message}")]
    Persist { path: PathBuf, message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum FolderSpec {
    Path(PathBuf),
    Labeled {
        path: PathBuf,
        #[serde(default)]
        name: Option<String>,
    },
}

impl FolderSpec {
    pub fn path(&self) -> &Path {
        match self {
            Self::Path(path) | Self::Labeled { path, .. } => path,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WorkspaceInput {
    pub name: Option<String>,
    pub folders: Option<Vec<FolderSpec>>,
    pub repos: Option<Vec<PathBuf>>,
}

impl WorkspaceInput {
    fn folder_specs(&self) -> Result<Option<Vec<FolderSpec>>, StateError> {
        match (&self.folders, &self.repos) {
            (Some(_), Some(_)) => Err(StateError::Invalid(
                "give folders or repos (its legacy name), not both".into(),
            )),
            (Some(folders), None) => Ok(Some(folders.clone())),
            (None, Some(repos)) => Ok(Some(repos.iter().cloned().map(FolderSpec::Path).collect())),
            (None, None) => Ok(None),
        }
    }
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub fn validate_name(raw: &str) -> Result<String, StateError> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(StateError::Invalid("name must not be empty".into()));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(StateError::Invalid(format!(
            "name must be at most {MAX_NAME_CHARS} characters"
        )));
    }
    if name.chars().any(char::is_control) {
        return Err(StateError::Invalid(
            "name must not contain control characters".into(),
        ));
    }
    Ok(name.to_owned())
}

pub fn expand_home(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(home) = home else {
        return path.to_path_buf();
    };
    match path.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => path.to_path_buf(),
    }
}

pub fn is_git_root(path: &Path) -> bool {
    path.join(".git").exists()
}

pub fn validate_folder(raw: &Path) -> Result<PathBuf, StateError> {
    let path = expand_home(raw, home_dir().as_deref());
    if !path.is_absolute() {
        return Err(StateError::Invalid(format!(
            "folder path {} must be absolute",
            raw.display()
        )));
    }
    let canonical = path.canonical().map_err(|e| {
        let why = match e.kind() {
            std::io::ErrorKind::NotFound => "does not exist".to_owned(),
            std::io::ErrorKind::PermissionDenied => {
                "is not accessible (permission denied)".to_owned()
            }
            std::io::ErrorKind::NotADirectory => "is not a directory".to_owned(),
            _ => format!("cannot be resolved: {e}"),
        };
        StateError::Invalid(format!("folder path {} {why}", path.display()))
    })?;
    if !canonical.is_dir() {
        return Err(StateError::Invalid(format!(
            "folder path {} is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

fn validate_label(raw: &str) -> Result<Option<String>, StateError> {
    if raw.trim().is_empty() {
        return Ok(None);
    }
    validate_name(raw)
        .map(Some)
        .map_err(|e| StateError::Invalid(format!("folder label: {e}")))
}

pub fn validate_folders(
    specs: &[FolderSpec],
    previous: &[Folder],
) -> Result<Vec<Folder>, StateError> {
    if specs.is_empty() {
        return Err(StateError::Invalid(
            "a workspace needs at least one folder".into(),
        ));
    }
    if specs.len() > MAX_FOLDERS {
        return Err(StateError::Invalid(format!(
            "a workspace holds at most {MAX_FOLDERS} folders"
        )));
    }
    let mut seen = HashSet::new();
    let mut folders = Vec::with_capacity(specs.len());
    for spec in specs {
        let path = match previous.iter().find(|f| f.path == spec.path()) {
            Some(kept) if !kept.path.is_dir() => kept.path.clone(),
            _ => validate_folder(spec.path())?,
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let name = match spec {
            FolderSpec::Labeled {
                name: Some(name), ..
            } => validate_label(name)?,
            _ => previous
                .iter()
                .find(|f| f.path == path)
                .and_then(|f| f.name.clone()),
        };
        folders.push(Folder::at(path, name));
    }
    Ok(folders)
}

#[cfg(test)]
mod tests;
