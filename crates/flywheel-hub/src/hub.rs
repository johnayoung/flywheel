pub mod accounts;
mod agents;
mod auto_handoff;
mod budget;
mod capture;
pub mod changes;
mod choice;
mod close;
mod ended;
mod endings;
mod fencing;
mod handover;
mod holds;
pub use capture::{CAPTURE_TOKEN_FILE, CAPTURED_PREFIX, CaptureFrom, CaptureRefused};
pub use choice::Wanted;
pub use close::close_words;
pub use endings::{AgentEnd, AgentReplace, FORCE_REFUSED};
pub use handover::HANDOVER_MAX_CHARS;
pub(crate) use holds::permission_decision;
pub use relaunches::stale_note;
mod answers;
mod artifacts;
mod labels;
pub mod leases;
mod links;
mod log;
pub mod loops;
pub mod map;
mod models;
mod quota;
mod relaunches;
pub mod reviews;
mod rulings;
mod specs;
mod starts;
mod workstate;
mod workstreams;
pub use specs::{SpecWork, ViaProvider};
pub use starts::{AgentStart, Opened};
mod restore;
mod sessions;
mod status;
mod sweep;
mod telemetry;
mod workspaces;
mod worktrees;

use crate::agent::{self, AgentPrograms, SessionKind};
use crate::auth::{LoginCodes, Logins, Token, TokenError, unix_now};
use crate::detect::Detection;
use crate::git::{self, BadgeKey, BadgeSource, GitStatus, GitWatch, WorktreeRef};
use crate::paths::ensure_private_dir;
use crate::pty::{PtySession, SpawnError};
use crate::remote::ServeLock;
use crate::report::{self, Report, ReportError, ReportServer};
use crate::restore::RestoreHow;
use crate::state::{HubStore, SessionRecord, StateError, Workspace};
use crate::status::{StatusBoard, StatusView};
use crate::transcript::CommandBook;
use crate::vscode;
use crate::vt::DEFAULT_SCROLLBACK_LINES;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

#[cfg(unix)]
#[path = "handoff/hub_side.rs"]
pub(crate) mod handoff;

pub const KILL_GRACE: Duration = Duration::from_secs(3);
const EVENT_DEPTH: usize = 256;
const SCREEN_LOOK: Duration = Duration::from_millis(250);
pub const DEFAULT_COLS: u16 = 120;
pub const DEFAULT_ROWS: u16 = 32;

struct Monitor {
    generation: u64,
    wake: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Clone)]
pub struct HubOptions {
    pub state_dir: PathBuf,
    pub scrollback_lines: usize,
    pub default_shell: Vec<String>,
    pub agents: AgentPrograms,
    pub report_command: Option<Vec<String>>,
    pub claude_config_dir: Option<PathBuf>,
    pub codex_home: Option<PathBuf>,
    pub gemini_home: Option<PathBuf>,
    pub agent_resume: bool,
    pub relaunch_on_upgrade: crate::state::RelaunchMode,
    pub import_root: Option<PathBuf>,
    pub worktree_branch_prefix: String,
    pub agent_defaults: crate::config::AgentDefaults,
    pub record_limits: crate::record::RecordLimits,
    pub share_policy: crate::share::SharePolicy,
    pub reviewer: crate::config::ReviewerChoice,
    pub queue_typing_quiet: Duration,
    pub login_days: u32,
    pub agent_starts: crate::config::AgentStarts,
    pub handoff: crate::config::Handoff,
    pub spec_models: crate::config::SpecModels,
    pub lead_instructions: Option<String>,
    pub worker_model: Option<String>,
    pub lease_block_secs: u32,
    pub queue_ack_timeout: Duration,
    pub lease_stuck: (Duration, Duration),
    pub lease_stuck_look_ms: i64,
    pub ended_recheck_every: Duration,
    pub build_budget: crate::budget::BudgetConfig,
    pub budget_sample_every: Duration,
    pub build_sweep: crate::sweep::SweepConfig,
    pub build_sweep_roots: Vec<PathBuf>,
    pub flywheel_home: Option<PathBuf>,
    pub build_sweep_every: Duration,
    pub artifacts_warn_bytes: u64,
    pub artifacts_measure_every: Duration,
}

impl HubOptions {
    pub fn new(state_dir: PathBuf) -> Self {
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/bin/sh".to_owned());
        Self {
            state_dir,
            scrollback_lines: DEFAULT_SCROLLBACK_LINES,
            default_shell: vec![shell],
            agents: AgentPrograms::default(),
            report_command: None,
            claude_config_dir: agent::claude::config_dir(
                std::env::var_os("CLAUDE_CONFIG_DIR").as_deref(),
                std::env::var_os("HOME").as_deref(),
            ),
            codex_home: crate::accounts::codex::shared_home_from_env(),
            gemini_home: agent::gemini::home_dir(std::env::var_os("HOME").as_deref()),
            agent_resume: true,
            relaunch_on_upgrade: crate::state::RelaunchMode::default(),
            import_root: std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| PathBuf::from(h).join("code")),
            worktree_branch_prefix: String::new(),
            agent_defaults: crate::config::AgentDefaults::default(),
            record_limits: crate::record::RecordLimits::default(),
            share_policy: crate::share::SharePolicy::default(),
            reviewer: crate::config::ReviewerChoice::Other,
            queue_typing_quiet: crate::queue::DEFAULT_TYPING_QUIET,
            login_days: crate::auth::DEFAULT_LOGIN_DAYS,
            agent_starts: crate::config::AgentStarts::default(),
            handoff: crate::config::Handoff::default(),
            spec_models: crate::config::SpecModels::default(),
            lead_instructions: None,
            worker_model: None,
            lease_block_secs: crate::leases::MAX_BLOCK_SECS,
            queue_ack_timeout: crate::queue::ACK_TIMEOUT,
            lease_stuck: (
                Duration::from_millis(crate::leases::STUCK_MARGIN_MS as u64),
                Duration::from_millis(crate::leases::DEFAULT_STUCK_MS as u64),
            ),
            lease_stuck_look_ms: crate::hub::leases::STUCK_LOOK_MS,
            ended_recheck_every: ended::RECHECK_EVERY,
            build_budget: crate::budget::BudgetConfig::off(),
            budget_sample_every: crate::budget::SAMPLE_EVERY,
            build_sweep: crate::sweep::SweepConfig::off(),
            build_sweep_roots: Vec::new(),
            flywheel_home: None,
            build_sweep_every: crate::sweep::CHECK_EVERY,
            artifacts_warn_bytes: crate::artifacts::DEFAULT_WARN_BYTES,
            artifacts_measure_every: crate::artifacts::MEASURE_EVERY,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HubError {
    #[error(transparent)]
    State(#[from] StateError),
    #[error(transparent)]
    Spawn(#[from] SpawnError),
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error(transparent)]
    Report(#[from] ReportError),
    #[error(transparent)]
    Telemetry(#[from] crate::telemetry::StoreError),
    #[error("internal error: {0}")]
    Internal(String),
    #[error("another hub is already serving state dir {}", .0.display())]
    InUse(PathBuf),
    #[error("state dir {path}: {source}")]
    StateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub workspace: Workspace,
    pub created: bool,
    pub file: PathBuf,
    pub skipped: Vec<vscode::Skipped>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "kebab-case")]
pub enum Role {
    TopLevel,
    Worker {
        lead: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateSession {
    #[serde(default)]
    pub workspace_id: String,
    pub origin: Option<String>,
    pub parent: Option<RemoteParent>,
    #[serde(alias = "folder")]
    pub repo: Option<PathBuf>,
    pub name: Option<String>,
    #[serde(default)]
    pub kind: SessionKind,
    pub command: Option<Vec<String>>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
    pub worktree: Option<NewWorktree>,
    pub prompt: Option<String>,
    #[serde(flatten)]
    pub launch: agent::AgentLaunch,
    pub resume: Option<String>,
    pub account: Option<String>,
    pub opened_by: Option<String>,
    #[serde(skip)]
    pub shared_worktree: Option<WorktreeRef>,
    #[serde(default)]
    pub labels: crate::labels::Labels,
    pub build_budget: Option<bool>,
    #[serde(skip)]
    pub top_level: bool,
    #[serde(skip)]
    pub reviewing: Option<String>,
    #[serde(skip)]
    pub spec: bool,
    #[serde(skip)]
    pub resumes_spec: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
pub struct RemoteParent {
    pub hub_id: String,
    pub session: String,
}

pub const RESUME_LATEST: &str = "latest";

#[derive(Debug, Clone, Serialize)]
pub struct ConversationView {
    #[serde(flatten)]
    pub conversation: crate::conversations::Conversation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_in: Option<SessionRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionRef {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct NewWorktree {
    pub task: String,
    pub base: Option<String>,
    #[serde(skip)]
    pub at: Option<String>,
}

pub const READY_TIMEOUT: Duration = Duration::from_secs(5);
const READY_QUIET: Duration = Duration::from_millis(500);
const READY_POLL: Duration = Duration::from_millis(25);
const BADGE_AFTER_RUN: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Readiness {
    Running,
    Bracketed,
    Quiet,
    Timeout,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompanionPaste {
    pub session: SessionView,
    pub created: bool,
    pub ready: Readiness,
    pub paste: crate::transcript::PasteOutcome,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
pub struct RemoveOptions {
    #[serde(default)]
    pub remove_worktree: bool,
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoveOutcome {
    pub removed: Vec<String>,
    pub worktree: Option<git::Removed>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeInfo {
    pub worktree: WorktreeRef,
    #[serde(flatten)]
    pub check: git::RemovalCheck,
    pub refusal: Option<String>,
    pub companions: Vec<String>,
    pub blocking: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreePlanView {
    pub dir: Option<PathBuf>,
    pub default_base: Option<String>,
    pub branches: Vec<String>,
    pub plan: Option<git::WorktreePlan>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionView {
    #[serde(flatten)]
    pub record: SessionRecord,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub quiet_successor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub live: Option<LiveView>,
    pub agent: Option<StatusView>,
    pub git: Option<GitStatus>,
    pub usage: Option<crate::usage::UsageView>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchecked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<crate::queue::QueueBrief>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker: Option<crate::flywheel::WorkerRun>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr: Option<crate::pr::PrBrief>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_policy: Option<crate::state::StartPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leases: Option<leases::LeaseView>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lapsed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifacts: Option<artifacts::ArtifactsBrief>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct TemplateView {
    pub workspace_id: String,
    #[serde(flatten)]
    pub template: crate::state::LaunchTemplate,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unchecked: bool,
}

impl TemplateView {
    fn new(workspace_id: String, template: crate::state::LaunchTemplate) -> Self {
        Self {
            unchecked: template.launch.bypasses_permissions(),
            workspace_id,
            template,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubEvent {
    Commands {
        session_id: String,
        added: Vec<crate::commands::Command>,
    },
    Replies {
        session_id: String,
        added: Vec<crate::replies::AgentReply>,
    },
    Status {
        session_id: String,
    },
    Unwatched {
        session_id: String,
    },
    Sessions,
    Layout {
        workspace_id: String,
        rev: u64,
    },
    Usage {
        session_id: String,
    },
    Fanout {
        id: String,
    },
    Settings {
        rev: u64,
    },
    Config {
        rev: u64,
    },
    Plugins,
    PluginToast {
        plugin: String,
        message: String,
        tone: String,
    },
    Lifecycle {
        event: &'static str,
        payload: serde_json::Value,
    },
    TurnFinished {
        session_id: String,
    },
    PluginRan {
        plugin: String,
        trigger: String,
        ok: bool,
    },
    Activity {
        row: serde_json::Value,
    },
    Digest {
        id: String,
    },
    Telemetry {
        snapshot: serde_json::Value,
    },
    Spec {
        id: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveView {
    pub pid: Option<u32>,
    pub cols: u16,
    pub rows: u16,
    pub clients: usize,
    #[serde(skip_serializing_if = "is_zero")]
    pub link_viewers: usize,
    pub scrollback_lines: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    pub epoch: String,
}

#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    pub id: String,
    pub name: String,
    pub cwd: PathBuf,
    pub result: Result<RestoreHow, String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KindAvailability {
    pub kind: SessionKind,
    pub program: Option<PathBuf>,
    pub available: bool,
}

pub struct Hub {
    pub(crate) options: HubOptions,
    token: RwLock<Token>,
    login_codes: Mutex<LoginCodes>,
    logins: Mutex<Logins>,
    rotations: tokio::sync::watch::Sender<u64>,
    login_changes: tokio::sync::watch::Sender<u64>,
    store: Mutex<HubStore>,
    live: Mutex<HashMap<String, Arc<PtySession>>>,
    board: Mutex<StatusBoard>,
    events: broadcast::Sender<HubEvent>,
    report: Mutex<Option<ReportServer>>,
    monitored: Mutex<HashMap<String, Monitor>>,
    commands: CommandBook,
    git: GitWatch,
    pr: crate::pr::PrWatch,
    companion_lock: Mutex<()>,
    pub(crate) review_lock: Mutex<()>,
    detection: Arc<Detection>,
    search: crate::search::SearchIndex,
    grading: Arc<crate::fanout::GradingControl>,
    tunables: RwLock<crate::config::Tunables>,
    start_gate: Mutex<()>,
    remote_pending: Arc<Mutex<HashMap<String, usize>>>,
    shares: crate::share::ShareStore,
    recordings: Arc<crate::record::Recordings>,
    queue: crate::queue::QueueRuntime,
    relaunch: Mutex<relaunches::RelaunchRuntime>,
    activity: crate::activity::Activity,
    perms: Arc<crate::perms::Runtime>,
    decisions: crate::holds::DecisionStore,
    batches: Mutex<std::collections::HashMap<String, String>>,
    operator_turns: Mutex<std::collections::HashMap<String, String>>,
    telemetry: Arc<crate::telemetry::Telemetry>,
    budget: crate::budget::BuildBudget,
    sweep: sweep::SweepRuntime,
    artifact_sizes: crate::artifacts::Sizes,
    watches: crate::watch::Engine,
    loops: loops::Runtime,
    leases: leases::LeaseRuntime,
    reviews: crate::reviews::ReviewStore,
    specs: crate::specs::SpecStore,
    capture: telemetry::Capture,
    models: Arc<crate::models::Catalog>,
    audit: std::sync::OnceLock<crate::audit::AuditRecorder>,
    auto_handoffs: Mutex<auto_handoff::AutoHandoffs>,
    ended: ended::EndedRuntime,
    _serve_lock: ServeLock,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub")
            .field("state_dir", &self.options.state_dir)
            .finish_non_exhaustive()
    }
}

impl Hub {
    pub fn open(options: HubOptions) -> Result<Arc<Self>, HubError> {
        ensure_private_dir(&options.state_dir).map_err(|source| HubError::StateDir {
            path: options.state_dir.clone(),
            source,
        })?;
        let serve_lock = match ServeLock::acquire(&options.state_dir) {
            Ok(Some(lock)) => lock,
            Ok(None) => return Err(HubError::InUse(options.state_dir.clone())),
            Err(source) => {
                return Err(HubError::StateDir {
                    path: options.state_dir.join(crate::remote::LOCK_FILE),
                    source,
                });
            }
        };
        let store = HubStore::open(&options.state_dir)?;
        let hub = Self::assemble(options, serve_lock, store, StatusBoard::default())?;
        hub.recordings.clear_stale();
        hub.refresh_parents();
        let server = ReportServer::bind(&hub.options.state_dir, hub.report_handler())?;
        *hub.report.lock().unwrap_or_else(PoisonError::into_inner) = Some(server);
        crate::transcript::spawn_watcher(&hub);
        hub.spawn_artifact_sizer();
        git::spawn_watcher(&hub);
        crate::pr::spawn_watcher(&hub);
        hub.start_queues();
        hub.start_activity();
        Ok(hub)
    }

    fn assemble(
        options: HubOptions,
        serve_lock: ServeLock,
        store: HubStore,
        board: StatusBoard,
    ) -> Result<Arc<Self>, HubError> {
        let token = Token::load_or_create(&options.state_dir)?;
        let logins = Logins::load(&options.state_dir, unix_now());
        let (events, _) = broadcast::channel(EVENT_DEPTH);
        let options_state_dir = options.state_dir.clone();
        let tunables = crate::config::Tunables {
            scrollback_lines: options.scrollback_lines,
            worktree_branch_prefix: options.worktree_branch_prefix.clone(),
            import_root: options.import_root.clone(),
            agent_defaults: options.agent_defaults.clone(),
            record_limits: options.record_limits,
            share_policy: options.share_policy,
            reviewer: options.reviewer,
            queue_typing_quiet: options.queue_typing_quiet,
            login_days: options.login_days,
            agent_starts: options.agent_starts,
            handoff: options.handoff,
            spec_models: options.spec_models.clone(),
            lead_instructions: options.lead_instructions.clone(),
            worker_model: options.worker_model.clone(),
        };
        let record_limits = options.record_limits;
        let perms_env = crate::perms::Env::new(
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(PathBuf::from),
            options.claude_config_dir.clone(),
            options.codex_home.clone(),
            options.gemini_home.clone(),
        );
        let telemetry = Arc::new(crate::telemetry::Telemetry::open(
            &options.state_dir,
            &crate::machines::load_hub_id(&options.state_dir),
        )?);
        {
            let events = events.clone();
            telemetry.on_move(move |session| {
                let _ = events.send(HubEvent::Status {
                    session_id: session.to_owned(),
                });
            });
        }
        {
            let events = events.clone();
            telemetry.on_change(move |snapshot| {
                if let Ok(snapshot) = serde_json::to_value(&snapshot) {
                    let _ = events.send(HubEvent::Telemetry { snapshot });
                }
            });
        }
        let budget = crate::budget::BuildBudget::open(
            &options.state_dir,
            options.build_budget,
            options.budget_sample_every,
        );
        Ok(Arc::new(Self {
            telemetry,
            budget,
            sweep: sweep::SweepRuntime::load(&options.state_dir),
            artifact_sizes: crate::artifacts::Sizes::default(),
            watches: crate::watch::Engine::default(),
            loops: loops::Runtime::default(),
            leases: leases::LeaseRuntime::open(&options.state_dir),
            reviews: crate::reviews::ReviewStore::new(&options.state_dir),
            specs: crate::specs::SpecStore::new(&options.state_dir),
            capture: telemetry::Capture::load(&options.state_dir),
            models: Arc::default(),
            auto_handoffs: auto_handoff::new_state(),
            ended: ended::EndedRuntime::default(),
            commands: CommandBook::new(
                options.claude_config_dir.clone(),
                options.codex_home.clone(),
                Some(options.state_dir.join(crate::transcript::COMMANDS_DIR)),
            )
            .with_gemini_home(options.gemini_home.clone())
            .with_archive(crate::usage::archive_path(&options.state_dir)),
            options,
            token: RwLock::new(token),
            login_codes: Mutex::new(LoginCodes::default()),
            logins: Mutex::new(logins),
            rotations: tokio::sync::watch::Sender::new(0),
            login_changes: tokio::sync::watch::Sender::new(0),
            store: Mutex::new(store),
            live: Mutex::new(HashMap::new()),
            board: Mutex::new(board),
            events,
            report: Mutex::new(None),
            monitored: Mutex::new(HashMap::new()),
            git: GitWatch::default(),
            pr: crate::pr::PrWatch::default(),
            companion_lock: Mutex::new(()),
            review_lock: Mutex::new(()),
            detection: Arc::new(Detection::with_overrides(&options_state_dir)),
            search: crate::search::SearchIndex::default(),
            grading: Arc::default(),
            tunables: RwLock::new(tunables),
            start_gate: Mutex::new(()),
            remote_pending: Arc::default(),
            shares: crate::share::ShareStore::load(&options_state_dir),
            recordings: Arc::new(crate::record::Recordings::new(
                &options_state_dir,
                record_limits,
            )),
            queue: crate::queue::QueueRuntime::default(),
            relaunch: Mutex::default(),
            activity: crate::activity::Activity::open(&options_state_dir),
            perms: Arc::new(crate::perms::Runtime::new(&options_state_dir, perms_env)),
            decisions: crate::holds::DecisionStore::new(&options_state_dir),
            batches: Mutex::default(),
            operator_turns: Mutex::default(),
            audit: std::sync::OnceLock::new(),
            _serve_lock: serve_lock,
        }))
    }

    fn report_handler(self: &Arc<Self>) -> Arc<report::Handler> {
        let weak = Arc::downgrade(self);
        Arc::new(move |report: Report| match weak.upgrade() {
            Some(hub) if report.event == report::ROLE_EVENT => hub.role_report(&report).map(Some),
            Some(hub) => {
                let restore = hub.restores_on(&report);
                hub.handle_report(report)?;
                Ok(restore.and_then(|session| hub.compaction_brief(&session)))
            }
            None => Err("the hub is shutting down".into()),
        })
    }

    pub fn report_socket(&self) -> PathBuf {
        match &*self.report.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(server) => server.path().to_path_buf(),
            None => self.options.state_dir.join(report::SOCKET_FILE),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HubEvent> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, event: HubEvent) {
        match &event {
            HubEvent::Commands { session_id, added } if !added.is_empty() => {
                self.log_hub_event(
                    "commands.suggested",
                    Some(session_id),
                    serde_json::json!({ "count": added.len() }),
                );
            }
            HubEvent::PluginRan {
                plugin,
                trigger,
                ok,
            } => self.log_hub_event(
                "plugin.ran",
                None,
                serde_json::json!({ "plugin": plugin, "trigger": trigger, "ok": ok }),
            ),
            _ => {}
        }
        let _ = self.events.send(event);
    }

    pub(crate) fn log_hub_event(
        &self,
        event: &str,
        session: Option<&str>,
        data: serde_json::Value,
    ) {
        let session = session.unwrap_or(crate::telemetry::HUB_SCOPE);
        self.telemetry.record(
            session,
            vec![crate::telemetry::Draft::new(
                crate::telemetry::now_ms(),
                crate::telemetry::What::Hub {
                    event: event.to_owned(),
                    data,
                },
            )],
        );
    }

    pub fn emit_lifecycle(&self, event: &'static str, payload: serde_json::Value) {
        debug_assert!(crate::plugins::EVENTS.contains(&event), "{event}");
        if let Some(recorder) = self.audit.get() {
            let reply = (event == "session.exited")
                .then(|| self.last_reply(&payload))
                .flatten();
            if let Some(record) =
                crate::audit::from_lifecycle(event, &payload, reply.as_deref(), chrono::Utc::now())
            {
                recorder.submit(record);
            }
        }
        let session = payload
            .get("session")
            .and_then(|s| s.get("id"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let mut data = payload.clone();
        if let Some(about) = data.get_mut("session").filter(|s| s.is_object()) {
            let keep = ["id", "name", "kind", "workspace_id", "workspace"];
            if let Some(map) = about.as_object_mut() {
                map.retain(|k, _| keep.contains(&k.as_str()));
            }
        }
        self.log_hub_event(event, session.as_deref(), data);
        self.emit(HubEvent::Lifecycle { event, payload });
    }

    pub fn set_audit_sink(&self, sink: Arc<dyn crate::audit::AuditSink>) -> std::io::Result<()> {
        let recorder = crate::audit::AuditRecorder::start(sink)?;
        self.audit.set(recorder).map_err(|recorder| {
            recorder.close(Duration::ZERO);
            std::io::Error::other("an audit sink is already set")
        })
    }

    fn last_reply(&self, payload: &serde_json::Value) -> Option<String> {
        let id = payload.get("session")?.get("id")?.as_str()?;
        let record = self.store().session(id).ok()?.clone();
        self.commands
            .replies(&record, 1)
            .replies
            .into_iter()
            .next()
            .map(|r| r.reply.text)
    }

    pub fn event_session(&self, id: &str) -> Option<serde_json::Value> {
        let view = self.session(id).ok()?;
        let workspace = self.workspace(&view.record.workspace_id).ok();
        let record = &view.record;
        Some(serde_json::json!({
            "id": record.id,
            "name": record.name,
            "kind": record.kind,
            "state": record.state,
            "workspace_id": record.workspace_id,
            "workspace": workspace.map(|w| w.name),
            "cwd": record.cwd,
            "worktree": record.worktree,
            "companion_of": record.companion_of,
            "reviewer": record.reviewer,
            "review_of": record.review_of,
            "branch": view.git.as_ref().and_then(|g| g.branch.clone()),
            "agent": view.agent,
            "labels": record.labels,
        }))
    }

    pub(crate) fn command_book(&self) -> &CommandBook {
        &self.commands
    }

    pub fn pr_watch(&self) -> &crate::pr::PrWatch {
        &self.pr
    }

    pub fn activity(&self) -> &crate::activity::Activity {
        &self.activity
    }

    pub fn grading(&self) -> &Arc<crate::fanout::GradingControl> {
        &self.grading
    }

    pub fn shares(&self) -> &crate::share::ShareStore {
        &self.shares
    }

    pub(crate) fn queue_runtime(&self) -> &crate::queue::QueueRuntime {
        &self.queue
    }

    pub fn recordings(&self) -> &Arc<crate::record::Recordings> {
        &self.recordings
    }

    pub fn search_index(&self) -> &crate::search::SearchIndex {
        &self.search
    }

    pub fn token(&self) -> Token {
        self.token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn rotate_token(&self) -> Result<(), HubError> {
        let mut token = self.token.write().unwrap_or_else(PoisonError::into_inner);
        *token = Token::rotate(&self.options.state_dir)?;
        self.login_codes().clear();
        {
            let mut logins = self.logins();
            logins.clear();
            logins.save(&self.options.state_dir)?;
        }
        drop(token);
        self.rotations.send_modify(|n| *n += 1);
        Ok(())
    }

    pub fn subscribe_rotations(&self) -> tokio::sync::watch::Receiver<u64> {
        self.rotations.subscribe()
    }

    pub fn mint_login_code(&self) -> Result<String, HubError> {
        Ok(self.login_codes().mint(Instant::now())?)
    }

    pub fn redeem_login_code(&self, presented: &str) -> bool {
        self.login_codes().redeem(presented, Instant::now())
    }

    pub fn issue_login(&self) -> Result<String, HubError> {
        let mut logins = self.logins();
        let before = logins.len();
        let secret = logins.issue(unix_now(), self.login_lifetime())?;
        logins.save(&self.options.state_dir)?;
        if logins.len() <= before {
            drop(logins);
            self.login_changes.send_modify(|n| *n += 1);
        }
        Ok(secret)
    }

    pub fn subscribe_login_changes(&self) -> tokio::sync::watch::Receiver<u64> {
        self.login_changes.subscribe()
    }

    pub fn login_valid(&self, secret: &str) -> bool {
        self.logins().valid(secret, unix_now())
    }

    pub fn login_lifetime(&self) -> u64 {
        crate::auth::login_lifetime_secs(self.tunables().login_days)
    }

    pub fn login_remaining(&self, secret: &str) -> Option<u64> {
        let now = unix_now();
        self.logins()
            .expires(secret, now)
            .map(|e| e.saturating_sub(now))
    }

    pub fn renew_login(&self, secret: &str) -> Option<u64> {
        let now = unix_now();
        let lifetime = self.login_lifetime();
        let mut logins = self.logins();
        let expires = logins.renew(secret, now, lifetime)?;
        if let Err(e) = logins.save(&self.options.state_dir) {
            eprintln!("fw hub: saving a renewed login: {e}");
        }
        Some(expires.saturating_sub(now))
    }

    pub fn revoke_login(&self, secret: &str) -> Result<(), HubError> {
        let mut logins = self.logins();
        if logins.revoke(secret) {
            logins.save(&self.options.state_dir)?;
            drop(logins);
            self.login_changes.send_modify(|n| *n += 1);
        }
        Ok(())
    }

    fn logins(&self) -> MutexGuard<'_, Logins> {
        self.logins.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn login_codes(&self) -> MutexGuard<'_, LoginCodes> {
        self.login_codes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn state_dir(&self) -> &std::path::Path {
        &self.options.state_dir
    }

    pub(crate) fn perms(&self) -> &Arc<crate::perms::Runtime> {
        &self.perms
    }

    pub fn import_root(&self) -> Option<PathBuf> {
        self.tunables().import_root
    }

    pub fn tunables(&self) -> crate::config::Tunables {
        self.tunables
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn set_tunables(&self, tunables: crate::config::Tunables) {
        self.recordings.set_limits(tunables.record_limits);
        self.auto_handoff_switched(tunables.handoff.auto);
        *self
            .tunables
            .write()
            .unwrap_or_else(PoisonError::into_inner) = tunables;
    }

    pub(crate) fn store(&self) -> MutexGuard<'_, HubStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn live(&self) -> MutexGuard<'_, HashMap<String, Arc<PtySession>>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn board(&self) -> MutexGuard<'_, StatusBoard> {
        self.board.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn monitored(&self) -> MutexGuard<'_, HashMap<String, Monitor>> {
        self.monitored
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn shutdown(&self, timeout: Duration) {
        self.queue.stop(KILL_GRACE);
        self.grading.stop();
        if let Some(mut server) = self
            .report
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            server.stop();
        }
        self.commands.stop();
        self.git.stop();
        let running = self
            .live()
            .values()
            .filter(|s| s.exit_info().is_none())
            .count();
        self.activity.shutdown(running);
        let last_cwds: HashMap<String, PathBuf> = self
            .live()
            .iter()
            .filter(|(_, s)| s.exit_info().is_none())
            .filter_map(|(id, s)| Some((id.clone(), process_cwd(s.pid()?)?)))
            .collect();
        let _ = self.store().mark_all_stopped(&last_cwds);
        let sessions: Vec<Arc<PtySession>> = self.live().drain().map(|(_, s)| s).collect();
        let grace = timeout / 2;
        PtySession::terminate_all(&sessions, grace, timeout - grace);
        self.recordings.stop_all();
        for session in &sessions {
            session.release();
        }
        if let Some(recorder) = self.audit.get() {
            recorder.close(crate::audit::FLUSH_TIMEOUT);
        }
    }
}

impl BadgeSource for Hub {
    fn git_watch(&self) -> &GitWatch {
        &self.git
    }

    fn badge_keys(&self) -> Vec<(BadgeKey, bool)> {
        let store = self.store();
        let live = self.live();
        store
            .sessions()
            .iter()
            .map(|s| {
                let running = live.get(&s.id).is_some_and(|l| l.exit_info().is_none());
                (badge_key(s), running)
            })
            .collect()
    }

    fn badges_changed(&self) {
        self.emit(HubEvent::Sessions);
    }
}

fn badge_key(record: &SessionRecord) -> BadgeKey {
    BadgeKey {
        dir: record.cwd.clone(),
        base: record.worktree.as_ref().map(|w| w.base.clone()),
    }
}

fn wait_ready(session: &PtySession, timeout: Duration) -> Result<Readiness, HubError> {
    let deadline = Instant::now() + timeout;
    let mut seen = session.output_bytes();
    let mut since = Instant::now();
    loop {
        if session.exit_info().is_some() {
            return Err(
                StateError::Conflict("the shell exited before its prompt came up".into()).into(),
            );
        }
        if session.bracketed_paste() {
            return Ok(Readiness::Bracketed);
        }
        let now = session.output_bytes();
        if now != seen {
            seen = now;
            since = Instant::now();
        } else if now > 0 && since.elapsed() >= READY_QUIET {
            return Ok(Readiness::Quiet);
        }
        if Instant::now() >= deadline {
            return Ok(Readiness::Timeout);
        }
        std::thread::sleep(READY_POLL);
    }
}

fn process_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn forget(session: &Arc<PtySession>) {
    session.kill(KILL_GRACE);
    session.release();
}
