use crate::agent::SessionKind;
use crate::autopilot::{AutopilotView, GateDecided, GateDecision, GateRefused};
use crate::fanout::promote::{TaskDraft, TaskFilePlan, TaskSeed, TaskWritten};
use crate::hub::{Hub, SessionView};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLight {
    Pending,
    Running,
    Verified,
    Failed,
    Parked,
    Awaiting,
    Blocked,
}

impl TaskLight {
    pub const ALL: [TaskLight; 7] = [
        TaskLight::Pending,
        TaskLight::Running,
        TaskLight::Verified,
        TaskLight::Failed,
        TaskLight::Parked,
        TaskLight::Awaiting,
        TaskLight::Blocked,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            TaskLight::Pending => "pending",
            TaskLight::Running => "running",
            TaskLight::Verified => "verified",
            TaskLight::Failed => "failed",
            TaskLight::Parked => "parked",
            TaskLight::Awaiting => "awaiting",
            TaskLight::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub kind: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelTask {
    pub id: String,
    pub state: TaskLight,
    pub flywheel_state: String,
    pub run_id: Option<String>,
    pub run_status: Option<String>,
    #[serde(default)]
    pub error: String,
    pub worker_id: Option<String>,
    #[serde(default)]
    pub prerequisites: Vec<String>,
    pub stranded: Option<Note>,
    pub stopped: Option<Note>,
    pub awaiting: Option<String>,
    pub blocked_on: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub relandable: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_in: Option<QueuedIn>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedIn {
    pub session_id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelPhase {
    pub name: String,
    pub tasks: Vec<PanelTask>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelPlan {
    pub name: String,
    pub archived: bool,
    pub total: usize,
    pub verified: usize,
    pub spend_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    pub verified_24h: usize,
    pub needs: usize,
    pub running: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<PlanTask>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanTask {
    pub id: String,
    pub state: TaskLight,
    pub status: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextView {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveRun {
    pub run_id: String,
    pub task_id: String,
    pub status: String,
    pub attempt: Option<u32>,
    pub iteration: Option<u64>,
    pub age_seconds: Option<i64>,
    pub idle_seconds: Option<i64>,
    pub tokens: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextView>,
    pub last_detail: String,
    pub worker_id: Option<String>,
    pub awaiting: Option<String>,
    #[serde(default)]
    pub last_tool: Option<ToolCall>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    pub argument: String,
    pub ts: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraderOutcome {
    pub name: String,
    pub kind: String,
    pub passed: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecentRun {
    pub run_id: String,
    pub task_id: String,
    pub status: String,
    pub outcome: Option<String>,
    pub attempts: u32,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub tokens: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextView>,
    #[serde(default)]
    pub error: String,
    pub graders: Vec<GraderOutcome>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskHistory {
    pub task_id: String,
    #[serde(default)]
    pub goal: Option<String>,
    pub runs: Vec<TaskRun>,
    pub checks: Vec<TaskCheck>,
    #[serde(default)]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRun {
    pub run_id: String,
    pub status: String,
    pub started_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub error: String,
    pub tokens: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    pub attempts: Vec<RunAttempt>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunAttempt {
    pub number: u32,
    pub outcome: Option<String>,
    pub error: String,
    pub stop_reason: Option<serde_json::Value>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub tokens: u64,
    pub cost_usd: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_estimated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextView>,
    pub graders: Vec<GraderOutcome>,
    #[serde(default)]
    pub checks: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskCheck {
    pub name: String,
    pub kind: String,
    pub held_out: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonState {
    pub live: bool,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelClaim {
    pub task_id: String,
    pub worker_id: String,
    pub claimed_at: DateTime<Utc>,
    pub lease_expires_at: DateTime<Utc>,
    pub live: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Failed,
    Stranded,
    Stopped,
    Awaiting,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub kind: AlertKind,
    pub subject: String,
    pub detail: String,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntrustedRepoFile {
    pub file: PathBuf,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelPause {
    pub id: i64,
    pub account: Option<String>,
    pub run_id: String,
    pub reset_at: String,
    pub pause_until: String,
    pub recorded_at: String,
    pub active: bool,
    pub cleared: Option<PanelPauseClear>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelPauseClear {
    pub at: String,
    pub via: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseTarget {
    Ids(Vec<i64>),
    Account(String),
    All,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseClearRefused {
    NoMatch(String),
    Store(String),
}

impl std::fmt::Display for PauseClearRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoMatch(m) | Self::Store(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlywheelPanel {
    pub folder: PathBuf,
    pub generated_at: DateTime<Utc>,
    pub source: String,
    pub store: String,
    #[serde(default)]
    pub worktree_of: Option<PathBuf>,
    pub problem: Option<String>,
    #[serde(default)]
    pub untrusted: Option<UntrustedRepoFile>,
    pub phases: Vec<PanelPhase>,
    #[serde(default)]
    pub plans: Vec<PanelPlan>,
    pub tasks_note: Option<String>,
    pub live: Vec<LiveRun>,
    pub runs: Vec<RecentRun>,
    pub worker: DaemonState,
    pub autopilot: DaemonState,
    pub claims: Vec<PanelClaim>,
    pub alerts: Vec<Alert>,
    #[serde(default)]
    pub intake: Option<AutopilotView>,
    #[serde(default)]
    pub pauses: Vec<PanelPause>,
    #[serde(default)]
    pub evals: Vec<serde_json::Value>,
}

impl FlywheelPanel {
    pub fn empty(folder: PathBuf, generated_at: DateTime<Utc>) -> Self {
        Self {
            folder,
            generated_at,
            source: String::new(),
            store: String::new(),
            worktree_of: None,
            problem: None,
            untrusted: None,
            phases: Vec::new(),
            plans: Vec::new(),
            tasks_note: None,
            live: Vec::new(),
            runs: Vec::new(),
            worker: DaemonState {
                live: false,
                detail: "unknown".into(),
            },
            autopilot: DaemonState {
                live: false,
                detail: "unknown".into(),
            },
            claims: Vec::new(),
            alerts: Vec::new(),
            intake: None,
            pauses: Vec::new(),
            evals: Vec::new(),
        }
    }

    pub fn summary(&self) -> FlywheelSummary {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for task in self.phases.iter().flat_map(|p| &p.tasks) {
            *counts.entry(task.state.as_str().to_owned()).or_default() += 1;
        }
        let decided: HashSet<&str> = self
            .intake
            .iter()
            .flat_map(|i| &i.gates)
            .filter(|g| g.pending.is_some())
            .map(|g| g.run_id.as_str())
            .collect();
        let alerts = self
            .alerts
            .iter()
            .filter(|a| {
                a.kind != AlertKind::Awaiting
                    || a.run_id.as_deref().is_none_or(|run| !decided.contains(run))
            })
            .cloned()
            .collect();
        FlywheelSummary {
            folder: self.folder.clone(),
            generated_at: self.generated_at,
            phases: self.phases.iter().map(|p| p.name.clone()).collect(),
            plans: self.plans.clone(),
            counts,
            alerts,
            live_runs: self.live.len(),
            worker_live: self.worker.live,
            autopilot_live: self.autopilot.live,
            autopilot_paused: self.intake.as_ref().is_some_and(|i| i.paused),
            autopilot_gates: self.intake.as_ref().map_or(0, |i| {
                i.autopilot_gates().filter(|g| g.pending.is_none()).count()
            }),
            problem: self.problem.clone(),
            worktree_of: self.worktree_of.clone(),
        }
    }

    fn same_content(&self, other: &FlywheelPanel) -> bool {
        let strip = |panel: &FlywheelPanel| {
            let mut copy = panel.clone();
            copy.generated_at = DateTime::<Utc>::UNIX_EPOCH;
            for run in &mut copy.live {
                run.age_seconds = None;
                run.idle_seconds = None;
            }
            copy
        };
        strip(self) == strip(other)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlywheelSummary {
    pub folder: PathBuf,
    pub generated_at: DateTime<Utc>,
    pub phases: Vec<String>,
    #[serde(default)]
    pub plans: Vec<PanelPlan>,
    pub counts: BTreeMap<String, usize>,
    pub alerts: Vec<Alert>,
    pub live_runs: usize,
    pub worker_live: bool,
    pub autopilot_live: bool,
    #[serde(default)]
    pub autopilot_paused: bool,
    #[serde(default)]
    pub autopilot_gates: usize,
    pub problem: Option<String>,
    #[serde(default)]
    pub worktree_of: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEntry {
    pub ts: DateTime<Utc>,
    pub kind: String,
    pub header: String,
    pub body: String,
    pub error: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunOutput {
    pub run_id: String,
    pub task_id: Option<String>,
    pub status: Option<String>,
    pub active: bool,
    pub summary: String,
    pub from: usize,
    pub entries: Vec<RunEntry>,
    pub next: usize,
    #[serde(default)]
    pub attempts: Vec<AttemptChecks>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptChecks {
    pub number: u32,
    pub checks: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Steer {
    Say { text: String },
    Interrupt,
}

impl Steer {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Say { .. } => "say",
            Self::Interrupt => "interrupt",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Steered {
    pub run_id: String,
    pub task_id: String,
    pub kind: String,
    pub command_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerRefused {
    UnknownRun(String),
    NotLive(String),
    Store(String),
}

impl std::fmt::Display for SteerRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownRun(m) | Self::NotLive(m) | Self::Store(m) => f.write_str(m),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelandRefused {
    UnknownTask(String),
    NothingToReland(String),
    Store(String),
}

impl std::fmt::Display for RelandRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTask(m) | Self::NothingToReland(m) | Self::Store(m) => f.write_str(m),
        }
    }
}

pub const MAX_SAY_CHARS: usize = 4000;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LandingRules {
    pub gate: Option<String>,
    pub protected: Vec<String>,
}

pub trait FlywheelProvider: Send + Sync + 'static {
    fn adopted(&self, folder: &Path) -> bool;

    fn landing_rules(&self, _folder: &Path) -> LandingRules {
        LandingRules::default()
    }

    fn protected_among(&self, _folder: &Path, _paths: &[String]) -> Vec<String> {
        Vec::new()
    }

    fn fingerprint(&self, folder: &Path) -> u64;

    fn panel(&self, folder: &Path) -> FlywheelPanel;

    fn run_output(&self, folder: &Path, run_id: &str, since: usize) -> Result<RunOutput, String>;

    fn task_history(&self, folder: &Path, task_id: &str) -> Result<TaskHistory, String>;

    fn worker_command(&self, folder: &Path, scope: &WorkerScope) -> Vec<String>;

    fn relandable(&self, folder: &Path, task_id: &str) -> Result<(), RelandRefused>;

    fn reland_command(&self, folder: &Path, task_id: &str) -> Vec<String>;

    fn land_command(&self, folder: &Path, branch: &str, task_id: &str) -> Vec<String>;

    fn clear_pauses(
        &self,
        folder: &Path,
        target: &PauseTarget,
        reason: &str,
    ) -> Result<Vec<i64>, PauseClearRefused>;

    fn forget(&self, folder: &Path);

    fn plan_task(&self, folder: &Path, draft: &TaskDraft) -> Result<TaskFilePlan, String>;

    fn write_task(
        &self,
        folder: &Path,
        draft: &TaskDraft,
        contents: &str,
    ) -> Result<TaskWritten, String>;

    fn task_seed(&self, folder: &Path, task_id: &str) -> Result<TaskSeed, String>;

    fn eval_report(&self, folder: &Path, run_id: &str) -> Result<serde_json::Value, String> {
        let _ = (folder, run_id);
        Err("this hub reads no eval runs".into())
    }

    fn eval_trial(
        &self,
        folder: &Path,
        run_id: &str,
        trial_id: &str,
    ) -> Result<serde_json::Value, String> {
        let _ = (folder, run_id, trial_id);
        Err("this hub reads no eval runs".into())
    }

    fn export_spec(&self, folder: &Path, slug: &str, markdown: &str) -> Result<PathBuf, String> {
        let _ = (folder, slug, markdown);
        Err("this hub exports no specs".into())
    }

    fn autopilot_command(&self, folder: &Path, scope: &WorkerScope) -> Vec<String>;

    fn set_autopilot_paused(&self, folder: &Path, paused: bool) -> Result<bool, String>;

    fn decide_gate(
        &self,
        folder: &Path,
        decision: &GateDecision,
    ) -> Result<GateDecided, GateRefused>;

    fn steer_run(
        &self,
        folder: &Path,
        run_id: &str,
        steer: &Steer,
    ) -> Result<Steered, SteerRefused>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum FlywheelEvent {
    Changed(Box<FlywheelSummary>),
    Removed(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonitorTiming {
    pub poll: Duration,
    pub refresh: Duration,
}

impl Default for MonitorTiming {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            refresh: Duration::from_secs(15),
        }
    }
}

const EVENT_DEPTH: usize = 64;

struct FolderSlot {
    stop: AtomicBool,
    wake: (Mutex<bool>, Condvar),
    panel: Mutex<Option<Arc<FlywheelPanel>>>,
}

impl FolderSlot {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            wake: (Mutex::new(false), Condvar::new()),
            panel: Mutex::new(None),
        }
    }

    fn poke(&self) {
        let (lock, cvar) = &self.wake;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        cvar.notify_all();
    }

    fn sleep(&self, timeout: Duration) -> bool {
        let (lock, cvar) = &self.wake;
        let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut guard, _) = cvar
            .wait_timeout_while(guard, timeout, |poked| !*poked)
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *guard)
    }

    fn panel(&self) -> Option<Arc<FlywheelPanel>> {
        self.panel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub struct FlywheelMonitor {
    provider: Arc<dyn FlywheelProvider>,
    timing: MonitorTiming,
    folders: Mutex<HashMap<PathBuf, Arc<FolderSlot>>>,
    events: broadcast::Sender<FlywheelEvent>,
    starting: Mutex<()>,
    reads: Arc<ReadGate>,
}

#[derive(Debug, Default)]
pub struct ReadGate {
    keys: Mutex<HashSet<String>>,
}

impl ReadGate {
    pub fn begin(self: &Arc<Self>, key: String) -> Option<ReadGuard> {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        keys.insert(key.clone()).then(|| ReadGuard {
            gate: Arc::clone(self),
            key,
        })
    }
}

pub struct ReadGuard {
    gate: Arc<ReadGate>,
    key: String,
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        self.gate
            .keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

impl std::fmt::Debug for FlywheelMonitor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlywheelMonitor")
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

impl FlywheelMonitor {
    pub fn new(provider: Arc<dyn FlywheelProvider>, timing: MonitorTiming) -> Arc<Self> {
        let (events, _) = broadcast::channel(EVENT_DEPTH);
        Arc::new(Self {
            provider,
            timing,
            folders: Mutex::new(HashMap::new()),
            events,
            starting: Mutex::new(()),
            reads: Arc::default(),
        })
    }

    pub fn begin_read(&self, key: String) -> Option<ReadGuard> {
        self.reads.begin(key)
    }

    pub fn starting(&self) -> std::sync::MutexGuard<'_, ()> {
        self.starting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn provider(&self) -> &Arc<dyn FlywheelProvider> {
        &self.provider
    }

    pub fn subscribe(&self) -> broadcast::Receiver<FlywheelEvent> {
        self.events.subscribe()
    }

    pub fn watches(&self, folder: &Path) -> bool {
        self.folders().contains_key(folder)
    }

    pub fn panel(&self, folder: &Path) -> Option<Arc<FlywheelPanel>> {
        self.folders().get(folder).and_then(|slot| slot.panel())
    }

    pub fn panels(&self) -> Vec<(PathBuf, Arc<FlywheelPanel>)> {
        let mut out: Vec<(PathBuf, Arc<FlywheelPanel>)> = self
            .folders()
            .iter()
            .filter_map(|(folder, slot)| slot.panel().map(|p| (folder.clone(), p)))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn summaries(&self) -> Vec<FlywheelSummary> {
        let mut out: Vec<FlywheelSummary> = self
            .folders()
            .values()
            .filter_map(|slot| slot.panel().map(|p| p.summary()))
            .collect();
        out.sort_by(|a, b| a.folder.cmp(&b.folder));
        out
    }

    pub fn refresh(&self, folder: &Path) {
        if let Some(slot) = self.folders().get(folder) {
            slot.poke();
        }
    }

    fn folders(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Arc<FolderSlot>>> {
        self.folders.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn watch(self: &Arc<Self>, hub: &Arc<Hub>) -> std::io::Result<()> {
        let weak = Arc::downgrade(hub);
        let monitor = Arc::clone(self);
        std::thread::Builder::new()
            .name("fw-hub-flywheel".into())
            .spawn(move || monitor.coordinate(weak))
            .map(|_| ())
    }

    fn coordinate(self: Arc<Self>, hub: Weak<Hub>) {
        loop {
            let Some(strong) = hub.upgrade() else { break };
            let folders: BTreeSet<PathBuf> = strong
                .workspaces()
                .into_iter()
                .flat_map(|w| w.folders)
                .filter(|f| !f.missing)
                .map(|f| f.path)
                .collect();
            drop(strong);
            let adopted: BTreeSet<PathBuf> = folders
                .into_iter()
                .filter(|f| self.provider.adopted(f))
                .collect();
            self.reconcile(&adopted, &hub);
            std::thread::sleep(self.timing.poll);
        }
        let slots: Vec<Arc<FolderSlot>> = self.folders().drain().map(|(_, s)| s).collect();
        for slot in slots {
            slot.stop.store(true, Ordering::SeqCst);
            slot.poke();
        }
    }

    fn reconcile(self: &Arc<Self>, adopted: &BTreeSet<PathBuf>, hub: &Weak<Hub>) {
        let mut added = Vec::new();
        {
            let mut folders = self.folders();
            folders.retain(|path, slot| {
                let keep = adopted.contains(path);
                if !keep {
                    slot.stop.store(true, Ordering::SeqCst);
                    slot.poke();
                    let _ = self.events.send(FlywheelEvent::Removed(path.clone()));
                }
                keep
            });
            for path in adopted {
                if !folders.contains_key(path) {
                    let slot = Arc::new(FolderSlot::new());
                    folders.insert(path.clone(), Arc::clone(&slot));
                    added.push((path.clone(), slot));
                }
            }
        }
        for (path, slot) in added {
            let monitor = Arc::clone(self);
            let watched = path.clone();
            let hub = hub.clone();
            let spawned = std::thread::Builder::new()
                .name("fw-hub-flywheel-folder".into())
                .spawn(move || monitor.watch_folder(&watched, &slot, &hub));
            if spawned.is_err() {
                self.folders().remove(&path);
            }
        }
    }

    fn watch_folder(&self, folder: &Path, slot: &FolderSlot, hub: &Weak<Hub>) {
        let mut last_print: Option<u64> = None;
        let mut last_read: Option<Instant> = None;
        let mut forced = false;
        while !slot.stop.load(Ordering::SeqCst) {
            let print = self.provider.fingerprint(folder);
            let stale = last_read.is_none_or(|at| at.elapsed() >= self.timing.refresh);
            if forced || stale || last_print != Some(print) {
                let panel = self.provider.panel(folder);
                last_print = Some(print);
                last_read = Some(Instant::now());
                if slot.stop.load(Ordering::SeqCst) {
                    break;
                }
                let first = slot
                    .panel
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .is_none();
                let journal = if first {
                    hub.upgrade()
                        .map(|hub| announced_gates(hub.activity(), folder))
                } else {
                    None
                };
                let announced = journal.as_ref().map(|keys| {
                    move |g: &crate::autopilot::PilotGate| {
                        keys.contains(&(g.run_id.clone(), None))
                            || keys.contains(&(g.run_id.clone(), Some((g.gate, g.attempt))))
                    }
                });
                let (changed, events) = {
                    let mut current = slot.panel.lock().unwrap_or_else(PoisonError::into_inner);
                    let changed = current.as_ref().is_none_or(|old| !old.same_content(&panel));
                    let events = crate::autopilot::events_between(
                        current.as_deref(),
                        &panel,
                        announced
                            .as_ref()
                            .map(|f| f as &dyn Fn(&crate::autopilot::PilotGate) -> bool),
                    );
                    let summary = panel.summary();
                    *current = Some(Arc::new(panel));
                    (changed.then_some(summary), events)
                };
                if !events.is_empty()
                    && let Some(hub) = hub.upgrade()
                {
                    for (event, payload) in events {
                        hub.emit_lifecycle(event, payload);
                    }
                }
                if let Some(summary) = changed {
                    if let Some(hub) = hub.upgrade() {
                        hub.log_hub_event(
                            "flywheel.changed",
                            None,
                            serde_json::json!({
                                "folder": summary.folder,
                                "counts": summary.counts,
                                "live_runs": summary.live_runs,
                                "alerts": summary.alerts.len(),
                                "worker_live": summary.worker_live,
                            }),
                        );
                    }
                    let folders = self.folders();
                    if slot.stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = self.events.send(FlywheelEvent::Changed(Box::new(summary)));
                    drop(folders);
                }
            }
            forced = slot.sleep(self.timing.poll);
        }
        if !self.watches(folder) {
            self.provider.forget(folder);
        }
    }
}

fn announced_gates(
    activity: &crate::activity::Activity,
    folder: &Path,
) -> HashSet<(String, Option<(u32, u32)>)> {
    let name = crate::autopilot::folder_name(folder);
    let filter = crate::activity::Filter {
        kinds: vec!["autopilot.approval_needed".to_owned()],
        ..crate::activity::Filter::default()
    };
    let number = |row: &crate::activity::Row, key: &str| {
        row.data
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    activity
        .rows(&filter)
        .iter()
        .filter(|row| {
            row.data.get("folder").and_then(serde_json::Value::as_str) == Some(name.as_str())
        })
        .filter_map(|row| {
            let run = row.data.get("run_id")?.as_str()?.to_owned();
            let gate = number(row, "gate").zip(number(row, "attempt"));
            Some((run, gate))
        })
        .collect()
}

pub fn worker_session_command(worker: &[String]) -> Vec<String> {
    daemon_session_command(WORKER_MARKER, "fw worker", worker)
}

pub fn reland_session_command(reland: &[String]) -> Vec<String> {
    daemon_session_command(RELAND_MARKER, "fw reland", reland)
}

pub(crate) fn daemon_session_command(marker: &str, label: &str, argv: &[String]) -> Vec<String> {
    let script = format!(
        "trap : INT QUIT; \"$@\"; status=$?; printf '\\n[{label} exited with status %s]\\n' \"$status\"; \
         FLYWHEEL_WORKER_EXIT=$status exec \"${{SHELL:-/bin/sh}}\""
    );
    let mut command = vec![
        "/bin/sh".to_owned(),
        "-c".to_owned(),
        script,
        marker.to_owned(),
    ];
    command.extend(argv.iter().cloned());
    command
}

pub const WORKER_MARKER: &str = "fw-worker";
pub const AUTOPILOT_MARKER: &str = "fw-autopilot";
pub const RELAND_MARKER: &str = "fw-reland";
pub const WORKER_EXIT_ENV: &str = "FLYWHEEL_WORKER_EXIT";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct WorkerRun {
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_status: Option<i32>,
}

fn daemon_marker(record: &crate::state::SessionRecord) -> Option<&'static str> {
    if record.fallback_command.is_some() {
        return None;
    }
    match record.command.get(3).map(String::as_str) {
        Some(WORKER_MARKER) => Some(WORKER_MARKER),
        Some(AUTOPILOT_MARKER) => Some(AUTOPILOT_MARKER),
        Some(RELAND_MARKER) => Some(RELAND_MARKER),
        _ => None,
    }
}

fn is_worker_session(record: &crate::state::SessionRecord) -> bool {
    daemon_marker(record) == Some(WORKER_MARKER)
}

pub fn worker_run(record: &crate::state::SessionRecord, pid: Option<u32>) -> Option<WorkerRun> {
    let marker = daemon_marker(record)?;
    Some(match pid {
        Some(pid) if process_runs(pid, marker) => WorkerRun {
            running: true,
            exit_status: None,
        },
        Some(pid) => WorkerRun {
            running: false,
            exit_status: process_worker_exit(pid),
        },
        None => WorkerRun {
            running: false,
            exit_status: None,
        },
    })
}

#[cfg(target_os = "linux")]
fn process_worker_exit(pid: u32) -> Option<i32> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{WORKER_EXIT_ENV}=");
    environ
        .split(|b| *b == 0)
        .filter_map(|entry| entry.strip_prefix(prefix.as_bytes()))
        .next_back()
        .and_then(|value| std::str::from_utf8(value).ok()?.parse().ok())
}

#[cfg(not(target_os = "linux"))]
fn process_worker_exit(_pid: u32) -> Option<i32> {
    None
}
pub const WORKER_SESSION_NAME: &str = "fw worker";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerScope {
    pub tasks: Vec<String>,
    pub with_prereqs: bool,
    pub agent: Option<SessionKind>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub account: Option<String>,
}

fn adapter_of(kind: SessionKind) -> &'static str {
    match kind {
        SessionKind::Claude => "claude-code",
        SessionKind::Codex | SessionKind::Gemini | SessionKind::Shell => kind.as_str(),
    }
}

impl WorkerScope {
    pub const MAX_ID: usize = 200;
    pub const MAX_TASKS: usize = 50;

    pub fn new(tasks: Vec<String>, with_prereqs: bool) -> Result<Self, String> {
        if with_prereqs && tasks.is_empty() {
            return Err("with_prereqs needs at least one task".into());
        }
        if tasks.len() > Self::MAX_TASKS {
            return Err(format!("at most {} tasks per worker", Self::MAX_TASKS));
        }
        let mut unique: Vec<String> = Vec::new();
        for id in tasks {
            if id.is_empty()
                || id.starts_with('-')
                || id.len() > Self::MAX_ID
                || id.chars().any(|c| c.is_control() || c.is_whitespace())
            {
                return Err(format!("{id:?} is not a task id"));
            }
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        Ok(Self {
            tasks: unique,
            with_prereqs,
            ..Self::default()
        })
    }

    pub fn with_agent(mut self, kind: SessionKind) -> Self {
        self.agent = kind.is_agent().then_some(kind);
        self
    }

    pub fn with_model(mut self, kind: Option<SessionKind>, model: &str) -> Result<Self, String> {
        match kind {
            Some(kind) => crate::agent::crossing::check_model(kind, model)?,
            None => crate::agent::validate_model(model)?,
        }
        self.model = Some(model.to_owned());
        Ok(self)
    }

    pub fn with_effort(mut self, effort: &str) -> Result<Self, String> {
        let word = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
        if effort.is_empty()
            || effort.starts_with('-')
            || effort.len() > Self::MAX_ID
            || !effort.chars().all(word)
        {
            return Err(format!(
                "{effort:?} is not an effort: name a level the agent offers, such as low, medium or high"
            ));
        }
        self.effort = Some(effort.to_owned());
        Ok(self)
    }

    pub fn with_account(mut self, account: &str) -> Result<Self, String> {
        crate::accounts::validate_name(account).map_err(|e| e.to_string())?;
        self.account = Some(account.to_owned());
        Ok(self)
    }

    pub fn flags(&self) -> Vec<String> {
        let mut flags: Vec<String> = self.tasks.iter().map(|t| format!("--task={t}")).collect();
        if self.with_prereqs {
            flags.push("--with-prereqs".to_owned());
        }
        if let Some(agent) = &self.agent {
            flags.extend(["--agent".to_owned(), adapter_of(*agent).to_owned()]);
        }
        if let Some(model) = &self.model {
            flags.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(effort) = &self.effort {
            flags.extend(["--effort".to_owned(), effort.clone()]);
        }
        if let Some(account) = &self.account {
            flags.extend(["--account".to_owned(), account.clone()]);
        }
        flags
    }

    pub fn of_command(command: &[String]) -> Option<Self> {
        Self::choices_of(command).filter(|scope| !scope.tasks.is_empty())
    }

    pub fn choices_of(command: &[String]) -> Option<Self> {
        let at = command
            .iter()
            .position(|a| a == WORKER_MARKER || a == AUTOPILOT_MARKER)?;
        let mut scope = Self::default();
        let mut args = command[at + 1..].iter();
        while let Some(arg) = args.next() {
            if let Some(id) = arg.strip_prefix("--task=") {
                if !scope.tasks.iter().any(|t| t == id) {
                    scope.tasks.push(id.to_owned());
                }
            } else if arg == "--with-prereqs" {
                scope.with_prereqs = true;
            } else if arg == "--agent" {
                scope.agent = args
                    .next()
                    .and_then(|id| SessionKind::agents().find(|k| adapter_of(*k) == id));
            } else if arg == "--model" {
                scope.model = args.next().cloned();
            } else if arg == "--effort" {
                scope.effort = args.next().cloned();
            } else if arg == "--account" {
                scope.account = args.next().cloned();
            }
        }
        Some(scope)
    }

    pub fn members(&self, panel: &FlywheelPanel) -> Vec<String> {
        let tasks: HashMap<&str, &PanelTask> = panel
            .phases
            .iter()
            .flat_map(|p| &p.tasks)
            .map(|t| (t.id.as_str(), t))
            .collect();
        let mut members: Vec<String> = self.tasks.clone();
        if !self.with_prereqs {
            return members;
        }
        let mut stack: Vec<String> = self.tasks.clone();
        while let Some(id) = stack.pop() {
            let Some(task) = tasks.get(id.as_str()) else {
                continue;
            };
            for prereq in &task.prerequisites {
                let met = tasks
                    .get(prereq.as_str())
                    .is_none_or(|t| matches!(t.state, TaskLight::Verified | TaskLight::Parked));
                if met || members.contains(prereq) {
                    continue;
                }
                members.push(prereq.clone());
                stack.push(prereq.clone());
            }
        }
        members
    }

    fn session_base(&self) -> String {
        if self.tasks.is_empty() {
            return WORKER_SESSION_NAME.to_owned();
        }
        let ids = self.tasks.join(", ");
        let ids = if ids.chars().count() > 40 {
            format!("{}...", ids.chars().take(37).collect::<String>())
        } else {
            ids
        };
        format!("{WORKER_SESSION_NAME} {ids}")
    }
}

pub fn runs_worker(view: &SessionView, folder: &Path) -> bool {
    let record = &view.record;
    if record.cwd != folder || !is_worker_session(record) {
        return false;
    }
    let Some(pid) = view.live.as_ref().and_then(|l| l.pid) else {
        return false;
    };
    process_runs(pid, WORKER_MARKER)
}

pub fn runs_autopilot(view: &SessionView, folder: &Path) -> bool {
    let record = &view.record;
    if record.cwd != folder || daemon_marker(record) != Some(AUTOPILOT_MARKER) {
        return false;
    }
    let Some(pid) = view.live.as_ref().and_then(|l| l.pid) else {
        return false;
    };
    process_runs(pid, AUTOPILOT_MARKER)
}

pub fn runs_reland(view: &SessionView, folder: &Path, task_id: &str) -> bool {
    let record = &view.record;
    if record.cwd != folder
        || daemon_marker(record) != Some(RELAND_MARKER)
        || record.command.last().map(String::as_str) != Some(task_id)
    {
        return false;
    }
    let Some(pid) = view.live.as_ref().and_then(|l| l.pid) else {
        return false;
    };
    process_runs(pid, RELAND_MARKER)
}

pub fn reland_session_name<'a>(task_id: &str, taken: impl IntoIterator<Item = &'a str>) -> String {
    let taken: HashSet<&str> = taken.into_iter().map(str::trim).collect();
    let base = format!("fw reland {task_id}");
    if !taken.contains(base.as_str()) {
        return base;
    }
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !taken.contains(name.as_str()))
        .expect("an unbounded range has a free name")
}

#[cfg(target_os = "linux")]
fn process_runs(pid: u32, marker: &str) -> bool {
    let Ok(argv) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    if argv.split(|b| *b == 0).any(|arg| arg == marker.as_bytes()) {
        return true;
    }
    let exe = |path: String| std::fs::read_link(path).ok();
    exe(format!("/proc/{pid}/exe")).is_some_and(|e| Some(e) == exe("/proc/self/exe".into()))
}

#[cfg(not(target_os = "linux"))]
fn process_runs(_pid: u32, _marker: &str) -> bool {
    true
}

pub fn mark_queued(panel: &mut FlywheelPanel, folder: &Path, sessions: &[SessionView]) {
    let mut queued: HashMap<String, QueuedIn> = HashMap::new();
    for view in sessions {
        if !runs_worker(view, folder) {
            continue;
        }
        let Some(scope) = WorkerScope::of_command(&view.record.command) else {
            continue;
        };
        for id in scope.members(panel) {
            queued.entry(id).or_insert_with(|| QueuedIn {
                session_id: view.record.id.clone(),
                name: view.record.name.clone(),
            });
        }
    }
    for task in panel.phases.iter_mut().flat_map(|p| &mut p.tasks) {
        task.queued_in = match task.state {
            TaskLight::Pending => queued.get(&task.id).cloned(),
            _ => None,
        };
    }
}

pub fn worker_session_name<'a>(
    scope: &WorkerScope,
    taken: impl IntoIterator<Item = &'a str>,
) -> String {
    let taken: HashSet<&str> = taken.into_iter().map(str::trim).collect();
    let base = scope.session_base();
    if !taken.contains(base.as_str()) {
        return base;
    }
    (2..)
        .map(|n| format!("{base} {n}"))
        .find(|name| !taken.contains(name.as_str()))
        .expect("an unbounded range has a free name")
}

pub fn valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id.len() <= 128
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_journal_names_the_gates_announced_before() {
        let dir = tempfile::tempdir().unwrap();
        let activity = crate::activity::Activity::open(dir.path());
        let folder = Path::new("/code/repo");
        let raise = |folder: &Path, run: &str, gate: Option<(u32, u32)>| {
            let mut payload = crate::autopilot::folder_payload(
                folder,
                serde_json::json!({ "task_id": "t", "run_id": run }),
            );
            if let Some((g, a)) = gate {
                payload["gate"] = g.into();
                payload["attempt"] = a.into();
            }
            let draft = crate::activity::draft_for("autopilot.approval_needed", &payload).unwrap();
            activity.record(draft).unwrap();
        };
        raise(folder, "run-1", Some((1, 2)));
        raise(folder, "run-old", None);
        raise(Path::new("/code/other"), "run-9", Some((1, 1)));
        let keys = announced_gates(&activity, folder);
        assert_eq!(
            keys,
            HashSet::from([
                ("run-1".to_owned(), Some((1, 2))),
                ("run-old".to_owned(), None),
            ])
        );
    }

    fn task(id: &str, state: TaskLight) -> PanelTask {
        PanelTask {
            id: id.into(),
            state,
            flywheel_state: String::new(),
            run_id: None,
            run_status: None,
            error: String::new(),
            worker_id: None,
            prerequisites: Vec::new(),
            stranded: None,
            stopped: None,
            awaiting: None,
            blocked_on: None,
            relandable: false,
            waiting_on: Vec::new(),
            landing: None,
            queued_in: None,
        }
    }

    #[test]
    fn summary_counts_tasks_by_light_across_phases() {
        let mut panel = FlywheelPanel::empty("/r".into(), Utc::now());
        panel.phases = vec![
            PanelPhase {
                name: "01-a".into(),
                tasks: vec![task("a", TaskLight::Verified), task("b", TaskLight::Failed)],
            },
            PanelPhase {
                name: "02-b".into(),
                tasks: vec![task("c", TaskLight::Verified)],
            },
        ];
        panel.worker.live = true;
        let summary = panel.summary();
        assert_eq!(summary.phases, ["01-a", "02-b"]);
        assert_eq!(summary.counts["verified"], 2);
        assert_eq!(summary.counts["failed"], 1);
        assert!(!summary.counts.contains_key("pending"));
        assert!(summary.worker_live && !summary.autopilot_live);
    }

    #[test]
    fn summary_carries_the_plans_and_older_answers_read_without_them() {
        let mut panel = FlywheelPanel::empty("/r".into(), Utc::now());
        panel.plans = vec![PanelPlan {
            name: "00-old".into(),
            archived: true,
            total: 3,
            verified: 2,
            spend_usd: 1.25,
            cost_estimated: false,
            verified_24h: 1,
            needs: 0,
            running: 0,
            tasks: vec![PlanTask {
                id: "a".into(),
                state: TaskLight::Verified,
                status: Some("done".into()),
            }],
        }];
        let summary = panel.summary();
        assert_eq!(summary.plans, panel.plans);
        assert_eq!(
            serde_json::to_value(&summary).unwrap()["plans"][0]["tasks"][0]["status"],
            "done"
        );
        let mut value = serde_json::to_value(&summary).unwrap();
        assert_eq!(value["plans"][0]["verified_24h"], 1);
        assert_eq!(value["plans"][0].get("cost_estimated"), None);
        value.as_object_mut().unwrap().remove("plans");
        let older: FlywheelSummary = serde_json::from_value(value).unwrap();
        assert!(older.plans.is_empty());
    }

    #[test]
    fn content_comparison_ignores_read_time_and_run_ages() {
        let mut a = FlywheelPanel::empty("/r".into(), Utc::now());
        a.live.push(LiveRun {
            run_id: "run-1".into(),
            task_id: "t".into(),
            status: "running".into(),
            attempt: Some(1),
            iteration: None,
            age_seconds: Some(5),
            idle_seconds: Some(1),
            tokens: 10,
            cost_usd: 0.0,
            cost_estimated: false,
            context: None,
            last_detail: String::new(),
            worker_id: None,
            awaiting: None,
            last_tool: None,
        });
        let mut b = a.clone();
        b.generated_at = a.generated_at + chrono::Duration::seconds(30);
        b.live[0].age_seconds = Some(35);
        assert!(a.same_content(&b));
        b.live[0].tokens = 11;
        assert!(!a.same_content(&b));
        let mut c = a.clone();
        c.live[0].last_tool = Some(ToolCall {
            tool: "Bash".into(),
            argument: "ls".into(),
            ts: a.generated_at,
        });
        assert!(!a.same_content(&c));
    }

    #[test]
    fn live_runs_read_without_last_tool_call_from_older_answers() {
        let old = serde_json::json!({
            "run_id": "r", "task_id": "t", "status": "running", "attempt": 1,
            "iteration": null, "age_seconds": null, "idle_seconds": null,
            "tokens": 0, "cost_usd": 0.0, "last_detail": "", "worker_id": null,
            "awaiting": null,
        });
        let run: LiveRun = serde_json::from_value(old).unwrap();
        assert_eq!(run.last_tool, None);
        assert!(!run.cost_estimated);
        let mut value = serde_json::to_value(&run).unwrap();
        assert_eq!(value.get("cost_estimated"), None);
        value["cost_estimated"] = true.into();
        assert!(
            serde_json::from_value::<LiveRun>(value)
                .unwrap()
                .cost_estimated
        );
    }

    #[cfg(unix)]
    #[test]
    fn worker_session_runs_the_worker_then_a_shell() {
        let argv = worker_session_command(&["/opt/fw".into(), "worker".into()]);
        assert_eq!(argv[..2], ["/bin/sh", "-c"]);
        assert_eq!(argv[3..], ["fw-worker", "/opt/fw", "worker"]);
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let script = argv[2].replace("exec \"${SHELL:-/bin/sh}\"", "true");
        let out = std::process::Command::new(&argv[0])
            .args(["-c", &script, "fw-worker", "touch"])
            .arg(&marker)
            .output()
            .unwrap();
        assert!(marker.exists());
        assert!(String::from_utf8_lossy(&out.stdout).contains("exited with status 0"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ctrl_c_stops_the_worker_but_leaves_the_shell() {
        use crate::pty::{PtySession, SpawnSpec};
        use crate::vt::TextSource;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        crate::test_support::write_script(&shell, "#!/bin/sh\necho shell-up\nexec sleep 30\n");
        let argv = worker_session_command(&[
            "/bin/sh".into(),
            "-c".into(),
            "echo worker-up; exec sleep 30".into(),
        ]);
        let session = PtySession::spawn(
            SpawnSpec {
                argv,
                cwd: dir.path().to_path_buf(),
                env: vec![("SHELL".into(), shell.display().to_string())],
                env_remove: Vec::new(),
                cols: 80,
                rows: 24,
                scrollback_lines: 100,
            },
            |_| {},
        )
        .unwrap();
        let screen = || {
            session
                .screen_text(TextSource::Recent { lines: 20 })
                .lines
                .join("\n")
        };
        let until = |needle: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !screen().contains(needle) {
                assert!(Instant::now() < deadline, "no {needle:?} in {:?}", screen());
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        until("worker-up");
        let _ = session.write(b"\x03".to_vec());
        until("shell-up");
        assert!(
            screen().contains("[fw worker exited with status 130]"),
            "{}",
            screen()
        );
        assert!(session.exit_info().is_none(), "the session must survive ^C");
        session.kill(Duration::from_millis(200));
        assert!(session.wait_exit(Duration::from_secs(10)));
    }

    #[test]
    fn hub_reland_session_runs_the_verb_under_its_own_marker() {
        let argv = vec!["/bin/fw".to_owned(), "reland".into(), "eps".into()];
        let command = reland_session_command(&argv);
        assert_eq!(command[..2], ["/bin/sh", "-c"]);
        assert!(command[2].contains("[fw reland exited with status"));
        assert_eq!(command[3], RELAND_MARKER);
        assert_eq!(command[4..], argv[..]);
        assert_eq!(reland_session_name("eps", ["fw worker"]), "fw reland eps");
        assert_eq!(
            reland_session_name("eps", ["fw reland eps", "fw reland eps 2"]),
            "fw reland eps 3"
        );
    }

    #[test]
    fn worker_session_names_stay_unique() {
        let all = WorkerScope::default();
        assert_eq!(worker_session_name(&all, ["shell", "claude"]), "fw worker");
        assert_eq!(worker_session_name(&all, ["fw worker"]), "fw worker 2");
        assert_eq!(
            worker_session_name(&all, [" fw worker ", "fw worker 2", "fw worker 4"]),
            "fw worker 3"
        );
        let one = WorkerScope::new(vec!["beta".into()], false).unwrap();
        assert_eq!(worker_session_name(&one, ["fw worker"]), "fw worker beta");
        assert_eq!(
            worker_session_name(&one, ["fw worker beta"]),
            "fw worker beta 2"
        );
        let long = WorkerScope::new((0..9).map(|n| format!("task-{n}")).collect(), false).unwrap();
        assert_eq!(
            worker_session_name(&long, []),
            "fw worker task-0, task-1, task-2, task-3, task-..."
        );
    }

    #[test]
    fn hub_worker_account_spells_the_flag_and_reads_it_back() {
        let scoped = WorkerScope::new(vec!["d".into()], false)
            .unwrap()
            .with_account("work")
            .unwrap();
        assert_eq!(scoped.flags(), ["--task=d", "--account", "work"]);
        let argv = worker_session_command(
            &["/bin/fw".to_owned(), "worker".to_owned()]
                .into_iter()
                .chain(scoped.flags())
                .collect::<Vec<_>>(),
        );
        assert_eq!(WorkerScope::of_command(&argv), Some(scoped));
        let codex = WorkerScope::new(vec!["d".into()], false)
            .unwrap()
            .with_agent(SessionKind::Codex)
            .with_model(Some(SessionKind::Codex), "gpt-6-luna")
            .unwrap()
            .with_effort("low")
            .unwrap()
            .with_account("work")
            .unwrap();
        assert_eq!(
            codex.flags(),
            [
                "--task=d",
                "--agent",
                "codex",
                "--model",
                "gpt-6-luna",
                "--effort",
                "low",
                "--account",
                "work"
            ]
        );
        let whole = WorkerScope::default().with_agent(SessionKind::Claude);
        assert_eq!(whole.flags(), ["--agent", "claude-code"]);
        let argv: Vec<String> = [WORKER_MARKER.to_owned()]
            .into_iter()
            .chain(whole.flags())
            .collect();
        assert_eq!(WorkerScope::of_command(&argv), None);
        assert_eq!(WorkerScope::choices_of(&argv), Some(whole));
        let gemini = Some(SessionKind::Gemini);
        let refused = WorkerScope::default().with_model(gemini, "haiku");
        assert!(
            refused
                .unwrap_err()
                .contains("fw hub models --agent gemini")
        );
        let argv: Vec<String> = [WORKER_MARKER.to_owned()]
            .into_iter()
            .chain(codex.flags())
            .collect();
        assert_eq!(WorkerScope::of_command(&argv), Some(codex));
        let gemini = WorkerScope::default().with_agent(crate::agent::SessionKind::Gemini);
        assert_eq!(gemini.flags(), ["--agent", "gemini"]);
        let all = WorkerScope::default().with_account("me_2").unwrap();
        assert_eq!(all.flags(), ["--account", "me_2"]);
        for bad in ["", "-x", "a b", "--once"] {
            assert!(WorkerScope::default().with_effort(bad).is_err(), "{bad:?}");
        }
        for bad in ["", "-x", "Work", "a b", "--once"] {
            assert!(WorkerScope::default().with_account(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_worker_session_says_its_scope_and_what_it_will_run() {
        let scoped = WorkerScope::new(vec!["d".into()], true).unwrap();
        let argv = worker_session_command(
            &["/bin/fw".to_owned(), "worker".to_owned()]
                .into_iter()
                .chain(scoped.flags())
                .collect::<Vec<_>>(),
        );
        assert_eq!(WorkerScope::of_command(&argv), Some(scoped.clone()));
        let unscoped = worker_session_command(&["/bin/fw".to_owned(), "worker".to_owned()]);
        assert_eq!(WorkerScope::of_command(&unscoped), None);
        assert_eq!(WorkerScope::of_command(&["--task=x".to_owned()]), None);

        let mut panel = FlywheelPanel::empty("/r".into(), Utc::now());
        let with = |id: &str, state, prereqs: &[&str]| PanelTask {
            prerequisites: prereqs.iter().map(|p| (*p).to_owned()).collect(),
            ..task(id, state)
        };
        panel.phases = vec![PanelPhase {
            name: "01".into(),
            tasks: vec![
                with("a", TaskLight::Pending, &[]),
                with("b", TaskLight::Verified, &[]),
                with("c", TaskLight::Parked, &["a"]),
                with("d", TaskLight::Pending, &["b", "c", "e", "archived"]),
                with("e", TaskLight::Failed, &["a"]),
                with("x", TaskLight::Pending, &[]),
            ],
        }];
        assert_eq!(scoped.members(&panel), ["d", "e", "a"]);
        let alone = WorkerScope::new(vec!["d".into()], false).unwrap();
        assert_eq!(alone.members(&panel), ["d"]);
    }

    #[test]
    fn worker_scopes_validate_ids_and_render_safe_flags() {
        let scope = WorkerScope::new(vec!["a-1".into(), "b".into(), "a-1".into()], true).unwrap();
        assert_eq!(scope.tasks, ["a-1", "b"]);
        assert_eq!(scope.flags(), ["--task=a-1", "--task=b", "--with-prereqs"]);
        assert!(WorkerScope::default().flags().is_empty());
        for bad in ["", "a b", "a\nb", "a\0b", "--once", "-a"] {
            assert!(
                WorkerScope::new(vec![bad.into()], false).is_err(),
                "{bad:?}"
            );
        }
        assert!(WorkerScope::new(vec!["x".repeat(201)], false).is_err());
        assert!(WorkerScope::new(Vec::new(), true).is_err());
        assert!(WorkerScope::new((0..51).map(|n| n.to_string()).collect(), false).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_worker_session_counts_as_running_until_its_shell_takes_over() {
        struct Reap(std::process::Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let until = |what: &str, probe: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !probe() {
                assert!(Instant::now() < deadline, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("go");
        let shell = dir.path().join("shell");
        crate::test_support::write_script(&shell, "#!/bin/sh\nexec sleep 30\n");
        let wait = format!("while [ ! -e {} ]; do sleep 0.05; done", gate.display());
        let argv = worker_session_command(&["/bin/sh".into(), "-c".into(), wait]);
        let child = std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .env("SHELL", &shell)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let child = Reap(child);
        until("the worker to start", &|| process_runs(pid, WORKER_MARKER));
        std::fs::write(&gate, "").unwrap();
        until("the shell to take over", &|| {
            !process_runs(pid, WORKER_MARKER)
        });
        let comm = || std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
        until("the shell to exec its sleep", &|| comm().trim() == "sleep");
        assert!(!process_runs(pid, WORKER_MARKER));
        assert_eq!(process_worker_exit(pid), Some(0));
        drop(child);
        assert!(
            !process_runs(pid, WORKER_MARKER),
            "a gone process runs nothing"
        );
    }

    #[test]
    fn a_read_still_running_refuses_its_repeat_until_it_finishes() {
        let gate = Arc::new(ReadGate::default());
        let first = gate.begin("run\0/r\0run-1".into()).expect("free");
        assert!(gate.begin("run\0/r\0run-1".into()).is_none());
        let other = gate.begin("run\0/r\0run-2".into());
        assert!(other.is_some(), "other keys are independent");
        drop(first);
        assert!(gate.begin("run\0/r\0run-1".into()).is_some());
    }

    #[test]
    fn run_ids_cannot_name_other_files() {
        assert!(valid_run_id("run-393c1140eaaf432c879b57e8a08c5c33"));
        assert!(!valid_run_id(""));
        assert!(!valid_run_id("../x"));
        assert!(!valid_run_id("run/1"));
        assert!(!valid_run_id(&"a".repeat(129)));
    }
}
