//! Scenario tests for the orchestrate loop, driven by a scripted `RunTask`
//! runner, real tempdir sandboxes, a scripted `SubmitStrategy`, and the
//! in-memory (and, for the double-claim race, SQLite) stores.

use super::*;
use crate::claims::{
    EVENT_ACQUIRED, EVENT_RELEASED, EVENT_RENEWED, InMemoryClaimStore,
    RESOLUTION_ATTRIBUTION_OPERATOR, RESOLUTION_ATTRIBUTION_RELAND, STOP_PREPARE_SKIP,
    STOP_RESOLVED, SqliteClaimStore,
};
use crate::held_out_gate::FilesystemHeldOutGraderSource;
use crate::sources::{WorkReport, WorkSourceError};
use crate::strategy::{
    CandidateTree, LandabilityVerdict, LandingCandidate, PrepareError, SandboxMode, SubmitOutcome,
    Teardown,
};
use crate::work_graph::GraphValidationIssue;
use chrono::TimeZone;
use flywheel_core::envelope::BlockedRequirement;
use flywheel_core::events::{
    DomainEvent, DomainEventPayload, Landed, LandingParked, PARK_KIND_DIVERGENT_BASE,
    PARK_KIND_HELD_OUT_GATE,
};
use flywheel_core::harness::{HarnessOutcome, requires_json, serialize_requires};
use flywheel_core::lifecycle::{Attempt, Lifecycle, Outcome};
use flywheel_core::store::{
    AttemptStore, ControlCommandStore, DomainEventStore, LifecycleFilter, LifecycleStore,
    StoreError,
};
use flywheel_core::store_memory::InMemoryStore;
use flywheel_core::store_sqlite::SqliteStore;
use flywheel_core::task::{CommandGrader, Grader, ManualGrader, Task};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;
use tempfile::TempDir;

// --- fixtures ------------------------------------------------------------------------

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap()
}

fn fixed(at: DateTime<Utc>) -> Clock {
    Arc::new(move || at)
}

fn task(id: &str) -> Task {
    Task::new(
        format!("Goal for {id}."),
        vec![Grader::Command(CommandGrader::new("true").unwrap())],
    )
    .with_id(id)
}

fn gated_task(id: &str) -> Task {
    Task::new(
        format!("Goal for {id}."),
        vec![
            Grader::Command(CommandGrader::new("true").unwrap()),
            Grader::Manual(ManualGrader::new("Confirm the rollout.").unwrap()),
        ],
    )
    .with_id(id)
}

fn item(id: &str) -> WorkItem {
    WorkItem::new(task(id), format!("ref:{id}"))
}

#[derive(Clone, Default)]
struct Flag(Arc<(Mutex<bool>, Condvar)>);

impl Flag {
    fn set(&self) {
        let (m, cv) = &*self.0;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }

    fn is_set(&self) -> bool {
        *self.0.0.lock().unwrap()
    }

    fn wait(&self, timeout: Duration) -> bool {
        let (m, cv) = &*self.0;
        let guard = m.lock().unwrap();
        let (guard, _) = cv.wait_timeout_while(guard, timeout, |set| !*set).unwrap();
        *guard
    }

    async fn wait_async(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while !self.is_set() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        true
    }
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    fn sink(&self) -> LogSink {
        let lines = self.0.clone();
        Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()))
    }

    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }

    fn contains(&self, needle: &str) -> bool {
        self.lines().iter().any(|l| l.contains(needle))
    }
}

// --- memory work source ---------------------------------------------------------------

type ListHook = Box<dyn Fn(usize) + Send + Sync>;

#[derive(Default)]
struct MemorySource {
    items: Mutex<Vec<WorkItem>>,
    reports: Mutex<Vec<WorkReport>>,
    fail_report: AtomicBool,
    fail_list: AtomicBool,
    list_calls: AtomicUsize,
    on_list: Mutex<Option<ListHook>>,
}

impl MemorySource {
    fn new(items: Vec<WorkItem>) -> Arc<Self> {
        Arc::new(Self {
            items: Mutex::new(items),
            ..Self::default()
        })
    }

    fn remove(&self, task_id: &str) {
        self.items.lock().unwrap().retain(|i| i.task.id != task_id);
    }

    fn reports(&self) -> Vec<WorkReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl WorkSource for MemorySource {
    fn source_kind(&self) -> &str {
        "memory"
    }

    fn source_name(&self) -> String {
        "memory".into()
    }

    fn list_work(&self) -> Result<Vec<WorkItem>, WorkSourceError> {
        let call = self.list_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_list.load(Ordering::SeqCst) {
            return Err(WorkSourceError::new("tracker unavailable"));
        }
        if let Some(hook) = self.on_list.lock().unwrap().as_ref() {
            hook(call);
        }
        Ok(self.items.lock().unwrap().clone())
    }

    fn report(&self, report: &WorkReport) -> Result<(), WorkSourceError> {
        self.reports.lock().unwrap().push(report.clone());
        if self.fail_report.load(Ordering::SeqCst) {
            return Err(WorkSourceError::new("report endpoint down"));
        }
        Ok(())
    }
}

// --- scripted runner ------------------------------------------------------------------

#[derive(Clone)]
enum Scripted {
    /// Walk the lifecycle to `status`, optionally waiting on a flag and/or
    /// sleeping first, then return the outcome.
    Finish {
        status: Status,
        error: String,
        wait: Option<Flag>,
        sleep_ms: u64,
    },
    /// Park `INTERRUPTED` with a persisted `blocked_requires` snapshot.
    Blocked { requires_json: String },
    /// Park `AWAITING_APPROVAL` on the manual gate at `ordinal`.
    Await { ordinal: u32 },
    /// Park `INTERRUPTED` and re-raise as the harness does on an in-band
    /// `interrupt` control command.
    InBandInterrupt,
    /// Wait for the shutdown signal, park `INTERRUPTED`, re-raise.
    WaitShutdown { started: Flag },
    /// Sleep forever (for cancellation tests); `started` fires first.
    Hang { started: Flag },
    /// Fail the run and surface a derived session-limit reset.
    SessionLimit { reset_at: DateTime<Utc> },
    /// Record `RUNNING`, then poll control commands until an `interrupt`
    /// arrives; park `INTERRUPTED` and re-raise.
    PollInterrupt,
    /// Consult the landability gate the drive wired into the harness config
    /// (as the harness does at the VALIDATING -> DONE edge), record its
    /// verdict, then finish DONE.
    ConsultGate { seen: GateVerdicts },
    /// Run an arbitrary hook mid-run (after recording RUNNING), then finish
    /// DONE.
    Hook {
        hook: Arc<dyn Fn() + Send + Sync>,
        sleep_ms: u64,
    },
}

/// Per task: `None` when no gate was wired, else the gate's answer
/// (`Some(None)` landable, `Some(Some(reason))` refused).
type GateVerdicts = Arc<Mutex<Vec<(String, Option<Option<String>>)>>>;

fn done() -> Scripted {
    Scripted::Finish {
        status: Status::Done,
        error: String::new(),
        wait: None,
        sleep_ms: 0,
    }
}

fn failed(error: &str) -> Scripted {
    Scripted::Finish {
        status: Status::Failed,
        error: error.to_owned(),
        wait: None,
        sleep_ms: 0,
    }
}

fn done_after(wait: Flag) -> Scripted {
    Scripted::Finish {
        status: Status::Done,
        error: String::new(),
        wait: Some(wait),
        sleep_ms: 0,
    }
}

fn done_slow(sleep_ms: u64) -> Scripted {
    Scripted::Finish {
        status: Status::Done,
        error: String::new(),
        wait: None,
        sleep_ms,
    }
}

#[derive(Clone, Debug)]
struct Call {
    task_id: String,
    run_id: String,
    mode: RunMode,
    sandbox: PathBuf,
    agent_env: BTreeMap<String, String>,
    worker_id: String,
    source_ref: String,
    invoke_present: bool,
    max_retries: u32,
}

#[derive(Default)]
struct ScriptedRunner {
    scripts: Mutex<HashMap<String, VecDeque<Scripted>>>,
    calls: Mutex<Vec<Call>>,
}

impl ScriptedRunner {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn script(self: &Arc<Self>, task_id: &str, steps: Vec<Scripted>) -> Arc<Self> {
        self.scripts
            .lock()
            .unwrap()
            .insert(task_id.to_owned(), steps.into());
        self.clone()
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn next(&self, task_id: &str) -> Scripted {
        let mut scripts = self.scripts.lock().unwrap();
        match scripts.get_mut(task_id) {
            Some(queue) if queue.len() > 1 => queue.pop_front().unwrap(),
            Some(queue) if queue.len() == 1 => queue.front().unwrap().clone(),
            _ => done(),
        }
    }
}

fn walk(lc: &mut Lifecycle, path: &[(Status, &str)], now: DateTime<Utc>) {
    for (status, error) in path {
        lc.transition_to(*status, error, Some(now)).unwrap();
    }
}

fn path_to(target: Status, error: &str) -> Vec<(Status, String)> {
    let e = error.to_owned();
    match target {
        Status::Done => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Validating, String::new()),
            (Status::Done, String::new()),
        ],
        Status::Failed => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Failed, e),
        ],
        Status::FailedValidation => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Validating, String::new()),
            (Status::FailedValidation, e),
        ],
        Status::Interrupted => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Interrupted, String::new()),
        ],
        Status::AwaitingApproval => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Validating, String::new()),
            (Status::AwaitingApproval, String::new()),
        ],
        Status::Running => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
        ],
        Status::Validating => vec![
            (Status::Ready, String::new()),
            (Status::Running, String::new()),
            (Status::Validating, String::new()),
        ],
        other => panic!("unsupported scripted target {other}"),
    }
}

/// Seed (fresh) or advance (resume) the request's lifecycle to `target`
/// in the store, mirroring the harness's own writes.
fn finalize(
    req: &RunTaskRequest,
    target: Status,
    error: &str,
    outcome: Option<Outcome>,
) -> Lifecycle {
    let now = (req.now)();
    let store = req.store.as_ref();
    let mut lc = match req.mode {
        RunMode::Fresh => {
            store.save_task(&req.task, now).unwrap();
            req.lifecycle.clone()
        }
        RunMode::Resume => store.load_lifecycle(req.run_id()).unwrap().unwrap(),
    };
    let prev = lc.version;
    let mut path = path_to(target, error);
    if lc.status == Status::Interrupted {
        // Entry-time normalization: interrupted -> ready.
        path.retain(|(s, _)| *s != Status::Ready);
        lc.transition_to(Status::Ready, "", Some(now)).unwrap();
    } else if lc.status == Status::Ready {
        // The recheck already drove interrupted -> ready.
        path.retain(|(s, _)| *s != Status::Ready);
    } else if lc.status == Status::Running {
        path.retain(|(s, _)| !matches!(s, Status::Ready | Status::Running));
    }
    let owned: Vec<(Status, &str)> = path.iter().map(|(s, e)| (*s, e.as_str())).collect();
    walk(&mut lc, &owned, now);
    match req.mode {
        RunMode::Fresh => store.create_lifecycle(&lc).unwrap(),
        RunMode::Resume => store.update_lifecycle(&lc, prev).unwrap(),
    }
    if let Some(outcome) = outcome {
        let number = store.list_attempts(&lc.run_id).unwrap().len() as u32 + 1;
        let mut attempt = Attempt::new(number, now, lc.run_id.clone());
        attempt.ended_at = Some(now);
        attempt.outcome = Some(outcome);
        attempt.error = error.to_owned();
        store.save_attempt(&lc.run_id, &attempt, None).unwrap();
    }
    lc
}

fn outcome_of(lifecycle: Lifecycle, reset: Option<DateTime<Utc>>) -> HarnessOutcome {
    HarnessOutcome {
        lifecycle,
        attempts: Vec::new(),
        session_limit_reset: reset,
    }
}

impl RunTask for ScriptedRunner {
    fn run(&self, req: RunTaskRequest) -> RunTaskFuture {
        self.calls.lock().unwrap().push(Call {
            task_id: req.task.id.clone(),
            run_id: req.run_id().to_owned(),
            mode: req.mode,
            sandbox: req.sandbox.clone(),
            agent_env: req.agent.agent_env.clone(),
            worker_id: req.worker_id.clone(),
            source_ref: req.source_ref.clone(),
            invoke_present: req.invoke.is_some(),
            max_retries: req.max_retries,
        });
        let step = self.next(&req.task.id);
        Box::pin(async move {
            match step {
                Scripted::Finish {
                    status,
                    error,
                    wait,
                    sleep_ms,
                } => {
                    if let Some(flag) = wait {
                        assert!(
                            flag.wait_async(Duration::from_secs(10)).await,
                            "flag never set"
                        );
                    }
                    if sleep_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    }
                    let outcome = match status {
                        Status::Done => Outcome::Succeeded,
                        Status::Failed | Status::FailedValidation => Outcome::ValidationFailed,
                        _ => Outcome::InternalError,
                    };
                    Ok(outcome_of(
                        finalize(&req, status, &error, Some(outcome)),
                        None,
                    ))
                }
                Scripted::Blocked { requires_json } => {
                    let mut lc = finalize(&req, Status::Interrupted, "", Some(Outcome::Succeeded));
                    let prev = lc.version;
                    lc.blocked_requires_json = Some(requires_json);
                    lc.version += 1;
                    req.store.update_lifecycle(&lc, prev).unwrap();
                    Ok(outcome_of(lc, None))
                }
                Scripted::Await { ordinal } => {
                    let mut lc =
                        finalize(&req, Status::AwaitingApproval, "", Some(Outcome::Succeeded));
                    let prev = lc.version;
                    lc.awaiting_manual_ordinal = Some(ordinal);
                    lc.version += 1;
                    req.store.update_lifecycle(&lc, prev).unwrap();
                    Ok(outcome_of(lc, None))
                }
                Scripted::InBandInterrupt => {
                    finalize(&req, Status::Interrupted, "", Some(Outcome::InternalError));
                    Err(RunTaskError::Interrupted)
                }
                Scripted::WaitShutdown { started } => {
                    finalize(&req, Status::Running, "", None);
                    started.set();
                    req.shutdown
                        .clone()
                        .expect("shutdown wired")
                        .triggered()
                        .await;
                    let store = req.store.clone();
                    let mut lc = store.load_lifecycle(req.run_id()).unwrap().unwrap();
                    let prev = lc.version;
                    lc.transition_to(Status::Interrupted, "", Some((req.now)()))
                        .unwrap();
                    store.update_lifecycle(&lc, prev).unwrap();
                    Err(RunTaskError::Interrupted)
                }
                Scripted::Hang { started } => {
                    finalize(&req, Status::Running, "", None);
                    started.set();
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Err(RunTaskError::Other("hang ended".into()))
                }
                Scripted::SessionLimit { reset_at } => {
                    let lc = finalize(
                        &req,
                        Status::Failed,
                        "session limit",
                        Some(Outcome::AgentError),
                    );
                    Ok(outcome_of(lc, Some(reset_at)))
                }
                Scripted::PollInterrupt => {
                    finalize(&req, Status::Running, "", None);
                    let deadline = std::time::Instant::now() + Duration::from_secs(5);
                    loop {
                        let commands = req.store.claim_commands(req.run_id(), (req.now)()).unwrap();
                        if commands.iter().any(|c| c.kind == "interrupt") {
                            break;
                        }
                        assert!(std::time::Instant::now() < deadline, "no interrupt arrived");
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    let mut lc = req.store.load_lifecycle(req.run_id()).unwrap().unwrap();
                    let prev = lc.version;
                    lc.transition_to(Status::Interrupted, "", Some((req.now)()))
                        .unwrap();
                    req.store.update_lifecycle(&lc, prev).unwrap();
                    Err(RunTaskError::Interrupted)
                }
                Scripted::ConsultGate { seen } => {
                    let verdict = req.config.landability_gate.as_ref().map(|gate| gate());
                    seen.lock().unwrap().push((req.task.id.clone(), verdict));
                    Ok(outcome_of(
                        finalize(&req, Status::Done, "", Some(Outcome::Succeeded)),
                        None,
                    ))
                }
                Scripted::Hook { hook, sleep_ms } => {
                    finalize(&req, Status::Running, "", None);
                    hook();
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    let store = req.store.clone();
                    let mut lc = store.load_lifecycle(req.run_id()).unwrap().unwrap();
                    let prev = lc.version;
                    walk(
                        &mut lc,
                        &[(Status::Validating, ""), (Status::Done, "")],
                        (req.now)(),
                    );
                    store.update_lifecycle(&lc, prev).unwrap();
                    Ok(outcome_of(lc, None))
                }
            }
        })
    }
}

// --- scripted strategy ----------------------------------------------------------------

#[derive(Clone, Debug)]
struct SubmitSeen {
    task_id: String,
    status: Status,
    claim_held_by: Option<String>,
    sandbox: PathBuf,
}

struct ScriptedStrategy {
    root: PathBuf,
    claims: Arc<dyn ClaimStore>,
    control: Arc<dyn HarnessStore>,
    prepare_fail: Mutex<HashSet<String>>,
    prepares: Mutex<Vec<(String, SandboxMode)>>,
    submits: Mutex<Vec<SubmitSeen>>,
    teardowns: Arc<AtomicUsize>,
    /// Per task: the park kinds successive submits should record (`None`
    /// lands).
    parks: Mutex<HashMap<String, VecDeque<Option<String>>>>,
    landable: Mutex<HashMap<String, bool>>,
    /// Tasks whose parks after the first return `Parked` without appending
    /// a `LandingParked` event (a swallowed witness write).
    unrecorded_reparks: Mutex<HashSet<String>>,
    /// Tasks whose read-only landability probe panics.
    panicking_probes: Mutex<HashSet<String>>,
    /// Tasks whose probe refuses with an empty reason.
    blank_refusals: Mutex<HashSet<String>>,
    /// Tasks whose sandbox teardown panics (after counting).
    panicking_teardowns: Mutex<HashSet<String>>,
    /// Per task: what a landing would land; its parks are failures a
    /// rerun confirmed, on that tree.
    trees: Mutex<HashMap<String, String>>,
    /// Per task: the tree it moves to once its first park is recorded.
    moves: Mutex<HashMap<String, String>>,
}

impl ScriptedStrategy {
    fn new(root: &Path, claims: Arc<dyn ClaimStore>, control: Arc<dyn HarnessStore>) -> Arc<Self> {
        Arc::new(Self {
            root: root.to_path_buf(),
            claims,
            control,
            prepare_fail: Mutex::new(HashSet::new()),
            prepares: Mutex::new(Vec::new()),
            submits: Mutex::new(Vec::new()),
            teardowns: Arc::new(AtomicUsize::new(0)),
            parks: Mutex::new(HashMap::new()),
            landable: Mutex::new(HashMap::new()),
            unrecorded_reparks: Mutex::new(HashSet::new()),
            panicking_probes: Mutex::new(HashSet::new()),
            blank_refusals: Mutex::new(HashSet::new()),
            panicking_teardowns: Mutex::new(HashSet::new()),
            trees: Mutex::new(HashMap::new()),
            moves: Mutex::new(HashMap::new()),
        })
    }

    /// Script `task_id`'s parks as confirmed failures on `tree`.
    fn confirmed_on(self: &Arc<Self>, task_id: &str, tree: &str) -> Arc<Self> {
        self.trees
            .lock()
            .unwrap()
            .insert(task_id.to_owned(), tree.to_owned());
        self.clone()
    }

    /// After `task_id`'s next park, what it lands on moves to `tree`.
    fn moves_to(self: &Arc<Self>, task_id: &str, tree: &str) -> Arc<Self> {
        self.moves
            .lock()
            .unwrap()
            .insert(task_id.to_owned(), tree.to_owned());
        self.clone()
    }

    fn refuse_blank(self: &Arc<Self>, task_id: &str) -> Arc<Self> {
        self.blank_refusals
            .lock()
            .unwrap()
            .insert(task_id.to_owned());
        self.clone()
    }

    fn panic_teardown(self: &Arc<Self>, task_id: &str) -> Arc<Self> {
        self.panicking_teardowns
            .lock()
            .unwrap()
            .insert(task_id.to_owned());
        self.clone()
    }

    fn fail_prepare(self: &Arc<Self>, task_id: &str) -> Arc<Self> {
        self.prepare_fail.lock().unwrap().insert(task_id.to_owned());
        self.clone()
    }

    fn park_sequence(self: &Arc<Self>, task_id: &str, parks: Vec<Option<&str>>) -> Arc<Self> {
        self.parks.lock().unwrap().insert(
            task_id.to_owned(),
            parks.into_iter().map(|p| p.map(str::to_owned)).collect(),
        );
        self.clone()
    }

    fn unrecorded_reparks(self: &Arc<Self>, task_id: &str) -> Arc<Self> {
        self.unrecorded_reparks
            .lock()
            .unwrap()
            .insert(task_id.to_owned());
        self.clone()
    }

    fn panic_probe(self: &Arc<Self>, task_id: &str) -> Arc<Self> {
        self.panicking_probes
            .lock()
            .unwrap()
            .insert(task_id.to_owned());
        self.clone()
    }

    /// Drop the task's park script: later submits are `NoOp`.
    fn clear_park_sequence(&self, task_id: &str) {
        self.parks.lock().unwrap().remove(task_id);
    }

    fn set_landable(self: &Arc<Self>, task_id: &str, landable: bool) -> Arc<Self> {
        self.landable
            .lock()
            .unwrap()
            .insert(task_id.to_owned(), landable);
        self.clone()
    }

    fn submits(&self) -> Vec<SubmitSeen> {
        self.submits.lock().unwrap().clone()
    }

    fn prepares(&self) -> Vec<(String, SandboxMode)> {
        self.prepares.lock().unwrap().clone()
    }

    fn teardowns(&self) -> usize {
        self.teardowns.load(Ordering::SeqCst)
    }

    fn append(&self, run_id: &str, payload: DomainEventPayload) {
        let lc = self.control.load_lifecycle(run_id).unwrap().unwrap();
        self.control
            .append_domain_event(&DomainEvent::new(run_id, Utc::now(), payload), lc.version)
            .unwrap();
    }
}

impl SubmitStrategy for ScriptedStrategy {
    fn prepare_sandbox(&self, request: &SandboxRequest) -> Result<SandboxHandle, PrepareError> {
        self.prepares
            .lock()
            .unwrap()
            .push((request.task_id.clone(), request.mode));
        if self.prepare_fail.lock().unwrap().contains(&request.task_id) {
            return Err(PrepareError::new(format!(
                "cannot provision {}",
                request.task_id
            )));
        }
        let path = self.root.join(&request.task_id);
        std::fs::create_dir_all(&path)?;
        let counter = self.teardowns.clone();
        let panics = self
            .panicking_teardowns
            .lock()
            .unwrap()
            .contains(&request.task_id);
        let task_id = request.task_id.clone();
        let teardown: Teardown = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            assert!(!panics, "scripted teardown panic for {task_id}");
        });
        Ok(SandboxHandle::new(path)
            .with_env(BTreeMap::from([(
                "SANDBOX_KIND".to_owned(),
                "scripted".to_owned(),
            )]))
            .with_teardown(teardown))
    }

    fn submit(&self, request: &SubmitRequest) -> SubmitOutcome {
        let held = self
            .claims
            .load_claim(&request.task_id)
            .unwrap()
            .map(|c| c.worker_id);
        self.submits.lock().unwrap().push(SubmitSeen {
            task_id: request.task_id.clone(),
            status: request.status,
            claim_held_by: held,
            sandbox: request.sandbox.clone(),
        });
        if request.status != Status::Done {
            return SubmitOutcome::no_op("non-landing status");
        }
        let next = self
            .parks
            .lock()
            .unwrap()
            .get_mut(&request.task_id)
            .and_then(|q| {
                if q.len() > 1 {
                    q.pop_front()
                } else {
                    q.front().cloned()
                }
            });
        match next {
            Some(Some(kind)) => {
                if self
                    .unrecorded_reparks
                    .lock()
                    .unwrap()
                    .contains(&request.task_id)
                    && !landing_parks(self.control.as_ref(), &request.run_id)
                        .unwrap()
                        .is_empty()
                {
                    return SubmitOutcome::parked(kind, "scripted unrecorded park");
                }
                let tree = self.trees.lock().unwrap().get(&request.task_id).cloned();
                self.append(
                    &request.run_id,
                    DomainEventPayload::LandingParked(LandingParked {
                        park_kind: kind.clone(),
                        detail: format!("scripted park {kind}"),
                        receipts: tree
                            .iter()
                            .map(|_| flywheel_core::events::GateGraderReceipt {
                                grader_name: Some("verify".into()),
                                reran: true,
                                ..Default::default()
                            })
                            .collect(),
                        tree: tree.unwrap_or_default(),
                        ..LandingParked::default()
                    }),
                );
                if let Some(moved) = self.moves.lock().unwrap().remove(&request.task_id) {
                    self.trees
                        .lock()
                        .unwrap()
                        .insert(request.task_id.clone(), moved);
                }
                SubmitOutcome::parked(kind, "scripted park")
            }
            Some(None) => {
                self.append(
                    &request.run_id,
                    DomainEventPayload::Landed(Landed {
                        strategy: "scripted".into(),
                        landed_ref: "abc123".into(),
                        rung: String::new(),
                        agent_turns: None,
                        agent_wall_seconds: None,
                        batch: Some(flywheel_core::events::LandedBatch::single("batch-fixture")),
                        ..Default::default()
                    }),
                );
                // A landed branch has no commits beyond the base any more:
                // the probe reports it not landable from here on, exactly as
                // a git strategy does once the merge is in.
                self.landable
                    .lock()
                    .unwrap()
                    .insert(request.task_id.clone(), false);
                SubmitOutcome::landed("scripted", "abc123")
            }
            None => SubmitOutcome::no_op("nothing scripted"),
        }
    }

    fn is_landable(&self, request: &SubmitRequest) -> LandabilityVerdict {
        assert!(
            !self
                .panicking_probes
                .lock()
                .unwrap()
                .contains(&request.task_id),
            "scripted probe panic for {}",
            request.task_id
        );
        if self
            .blank_refusals
            .lock()
            .unwrap()
            .contains(&request.task_id)
        {
            return LandabilityVerdict::not_landable("");
        }
        match self.landable.lock().unwrap().get(&request.task_id) {
            Some(false) => LandabilityVerdict::not_landable("scripted: not landable"),
            _ => LandabilityVerdict::landable().with_tree(
                self.trees
                    .lock()
                    .unwrap()
                    .get(&request.task_id)
                    .cloned()
                    .unwrap_or_default(),
            ),
        }
    }
}

// --- harness ------------------------------------------------------------------------

struct Fixture {
    dir: TempDir,
    control: Arc<InMemoryStore>,
    claims: Arc<InMemoryClaimStore>,
    runner: Arc<ScriptedRunner>,
    log: Log,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            control: Arc::new(InMemoryStore::new()),
            claims: Arc::new(InMemoryClaimStore::new()),
            runner: ScriptedRunner::new(),
            log: Log::default(),
        }
    }

    fn sandbox_root(&self) -> PathBuf {
        self.dir.path().join("sandboxes")
    }

    fn request(&self, source: Arc<MemorySource>) -> OrchestrateRequest {
        let mut req = OrchestrateRequest::new(
            source,
            self.control.clone(),
            self.claims.clone(),
            self.runner.clone(),
            self.sandbox_root(),
        );
        req.max_retries = 0;
        req.max_turns = 4;
        req.log = Some(self.log.sink());
        req.now = Some(fixed(t0()));
        req.worker_id = Some("worker-a".into());
        req.environ = Some(BTreeMap::new());
        req
    }

    fn strategy(&self) -> Arc<ScriptedStrategy> {
        ScriptedStrategy::new(
            &self.sandbox_root(),
            self.claims.clone(),
            self.control.clone(),
        )
    }

    fn lifecycle(&self, run_id: &str) -> Lifecycle {
        self.control.load_lifecycle(run_id).unwrap().unwrap()
    }

    fn seed(&self, task_id: &str, run_id: &str, target: Status, error: &str) -> Lifecycle {
        let mut lc = Lifecycle::new(task_id).with_run_id(run_id);
        let path = path_to(target, error);
        let owned: Vec<(Status, &str)> = path.iter().map(|(s, e)| (*s, e.as_str())).collect();
        walk(&mut lc, &owned, t0());
        self.control.create_lifecycle(&lc).unwrap();
        lc
    }
}

async fn run(req: OrchestrateRequest) -> OrchestratorReport {
    orchestrate(req).await.unwrap()
}

fn ids(report: &OrchestratorReport) -> Vec<&str> {
    report.runs.iter().map(|r| r.task_id.as_str()).collect()
}

fn blocked_requires(path: &Path, present: bool) -> String {
    requires_json(&serialize_requires(&[BlockedRequirement::FileExists {
        path: path.display().to_string(),
        present,
    }]))
}

// --- dispatch order, prerequisites, capabilities ---------------------------------

#[tokio::test]
async fn dispatch_order_follows_priority_then_walk_order_and_capabilities() {
    let f = Fixture::new();
    let mut needs_gpu = item("gpu");
    needs_gpu.required_capabilities = BTreeSet::from(["gpu".to_owned()]);
    let source = MemorySource::new(vec![
        item("low").with_priority(0),
        item("high").with_priority(5),
        item("mid").with_priority(2),
        item("mid-later").with_priority(2),
        needs_gpu,
    ]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["high", "mid", "mid-later", "low"]);
    assert!(
        report
            .runs
            .iter()
            .all(|r| r.status == Status::Done && r.mode == RunMode::Fresh)
    );
    // A worker advertising the capability runs the withheld item.
    let f2 = Fixture::new();
    let mut needs_gpu = item("gpu");
    needs_gpu.required_capabilities = BTreeSet::from(["gpu".to_owned()]);
    let mut req = f2.request(MemorySource::new(vec![needs_gpu]));
    req.policy = Some(WorkPolicy {
        execution_capabilities: BTreeSet::from(["gpu".to_owned(), "x".to_owned()]),
        ..WorkPolicy::default()
    });
    assert_eq!(ids(&run(req).await), ["gpu"]);
}

#[tokio::test]
async fn prerequisite_promotion_runs_dependent_after_dependency() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![
        item("child").with_prerequisites(["parent"]),
        item("parent"),
    ]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["parent", "child"]);
}

#[tokio::test]
async fn undone_prerequisite_never_runs_the_dependent() {
    let f = Fixture::new();
    f.runner.script("parent", vec![failed("boom")]);
    let source = MemorySource::new(vec![
        item("parent"),
        item("child").with_prerequisites(["parent"]),
    ]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["parent"]);
    assert_eq!(report.runs[0].status, Status::Failed);
}

#[tokio::test]
async fn store_done_unlisted_prerequisite_dispatches_dependent_without_witness() {
    let f = Fixture::new();
    f.seed("archived", "run-archived", Status::Done, "");
    let source = MemorySource::new(vec![item("child").with_prerequisites(["archived"])]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["child"]);
    assert!(f.claims.list_stop_events().unwrap().is_empty());
    // Only DONE satisfies: a FAILED unlisted prerequisite still dangles.
    let g = Fixture::new();
    g.seed("broken", "run-broken", Status::Failed, "x");
    let report = run(g.request(MemorySource::new(vec![
        item("child").with_prerequisites(["broken"]),
    ])))
    .await;
    assert!(report.runs.is_empty());
    assert_eq!(
        g.claims.list_stop_events().unwrap()[0].kind,
        STOP_DANGLING_PREREQUISITE_STR
    );
}

const STOP_DANGLING_PREREQUISITE_STR: &str = crate::claims::STOP_DANGLING_PREREQUISITE;

#[tokio::test]
async fn dangling_prerequisite_never_runs_and_routes_once_after_bound() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("orphan").with_prerequisites(["ghost"])]);
    let mut req = f.request(source.clone());
    req.prereq_redrive_bound = 2;
    for _ in 0..4 {
        let report = run(req.clone()).await;
        assert!(report.runs.is_empty());
    }
    let witnesses = f
        .claims
        .list_subject_stop_events("orphan")
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == STOP_DANGLING_PREREQUISITE_STR)
        .count();
    assert_eq!(witnesses, 2, "no witness past the routing");
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reason, "prerequisite-missing");
    assert!(queue[0].detail.contains("\"ghost\""));
    assert!(
        f.log
            .contains("prerequisite \"ghost\" missing past 2 cycle(s)")
    );
    // The prerequisite appearing resolves the edge and the task is driven.
    source.items.lock().unwrap().push(item("ghost"));
    let report = run(req).await;
    assert_eq!(ids(&report), ["ghost", "orphan"]);
}

#[tokio::test]
async fn structurally_corrupt_tasks_are_isolated_and_peers_still_run() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![
        item("dup"),
        item("dup"),
        item("selfie").with_prerequisites(["selfie"]),
        item("fine"),
    ]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["fine"]);
    assert!(
        f.log
            .contains("dup: isolated from this pass's graph (duplicate task id")
    );
    assert!(
        f.log
            .contains("selfie: isolated from this pass's graph (self-dependency")
    );
}

// --- snapshots --------------------------------------------------------------------

#[tokio::test]
async fn each_scheduling_pass_records_exactly_one_snapshot() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("a"), item("b").with_prerequisites(["a"])]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["a", "b"]);
    let snapshots = f.claims.list_graph_snapshots().unwrap();
    // Two driven passes plus the terminal no-progress pass.
    assert_eq!(snapshots.len(), 3);
    assert!(snapshots.iter().all(|s| s.captured_at == t0()));
    let first = f.claims.list_graph_snapshot_items(snapshots[0].id).unwrap();
    assert_eq!(
        first
            .iter()
            .map(|i| (i.task_id.as_str(), i.state.as_str(), i.ready))
            .collect::<Vec<_>>(),
        [("a", "fresh", true), ("b", "fresh", false)]
    );
    let last = f.claims.list_graph_snapshot_items(snapshots[2].id).unwrap();
    assert!(
        last.iter()
            .all(|i| i.state == "done" && !i.ready && i.claim_holder.is_none())
    );
    assert_eq!(
        last[1].resolved_prerequisites,
        BTreeSet::from(["a".to_owned()])
    );
}

#[tokio::test]
async fn empty_source_records_a_terminal_snapshot_and_skip_unchanged_dedupes() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![]);
    run(f.request(source.clone())).await;
    assert_eq!(f.claims.list_graph_snapshots().unwrap().len(), 1);
    run(f.request(source.clone())).await;
    assert_eq!(f.claims.list_graph_snapshots().unwrap().len(), 2);
    let mut req = f.request(source);
    req.snapshot_policy = GraphSnapshotPolicy::SkipUnchanged;
    run(req.clone()).await;
    run(req).await;
    assert_eq!(
        f.claims.list_graph_snapshots().unwrap().len(),
        2,
        "identical cross-sections are not re-recorded"
    );
}

// --- claims, leases, conflict keys ----------------------------------------------

#[tokio::test]
async fn lease_is_acquired_renewed_and_released_around_a_run() {
    let f = Fixture::new();
    f.runner.script("solo", vec![done_slow(80)]);
    let mut req = f.request(MemorySource::new(vec![item("solo")]));
    req.lease_seconds = 0.03; // heartbeat every 10ms
    req.now = Some(Arc::new(Utc::now));
    let report = run(req).await;
    assert_eq!(ids(&report), ["solo"]);
    assert!(
        f.claims.load_claim("solo").unwrap().is_none(),
        "released after the run"
    );
    let kinds: Vec<String> = f
        .claims
        .list_task_events("solo")
        .unwrap()
        .into_iter()
        .map(|e| e.event_type)
        .collect();
    assert_eq!(kinds.first().map(String::as_str), Some(EVENT_ACQUIRED));
    assert_eq!(kinds.last().map(String::as_str), Some(EVENT_RELEASED));
    assert!(
        kinds.iter().filter(|k| k.as_str() == EVENT_RENEWED).count() >= 2,
        "{kinds:?}"
    );
}

#[tokio::test]
async fn peer_held_claim_is_skipped_not_consumed() {
    let f = Fixture::new();
    let claim = f
        .claims
        .acquire_claim("held", "other-worker", t0(), 3600.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let source = MemorySource::new(vec![item("held"), item("free")]);
    let report = run(f.request(source.clone())).await;
    assert_eq!(ids(&report), ["free"]);
    f.claims.release_claim(&claim, Some(t0())).unwrap();
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["held"]);
}

#[tokio::test]
async fn conflict_key_refusal_is_a_skip_not_a_consume() {
    let f = Fixture::new();
    let keys = BTreeSet::from(["src/hot.rs".to_owned()]);
    let claim = f
        .claims
        .acquire_claim("peer-task", "other-worker", t0(), 3600.0, &keys)
        .unwrap()
        .unwrap();
    let source = MemorySource::new(vec![
        item("overlap").with_conflict_keys(["src/hot.rs"]),
        item("free"),
    ]);
    let report = run(f.request(source.clone())).await;
    assert_eq!(ids(&report), ["free"]);
    assert!(
        f.claims
            .list_subject_stop_events("overlap")
            .unwrap()
            .is_empty(),
        "not consumed"
    );
    f.claims.release_claim(&claim, Some(t0())).unwrap();
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["overlap"]);
}

#[tokio::test]
async fn conflicting_tasks_serialize_within_one_session() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![
        item("first").with_conflict_keys(["src/hot.rs"]),
        item("second").with_conflict_keys(["src/hot.rs"]),
    ]);
    let report = run(f.request(source)).await;
    assert_eq!(ids(&report), ["first", "second"]);
}

#[test]
fn acquire_with_grace_defers_a_recent_foreign_lapse_but_not_own_or_old() {
    let claims = InMemoryClaimStore::new();
    let keys = BTreeSet::new();
    claims
        .acquire_claim("t", "dead", t0(), 10.0, &keys)
        .unwrap()
        .unwrap();
    let lapsed = t0() + ChronoDuration::seconds(12);
    // Lapsed 2s ago, grace 5s: treated as held.
    assert!(
        acquire_with_grace(&claims, "t", "w", lapsed, 10.0, &keys, 5.0)
            .unwrap()
            .is_none()
    );
    // The owner re-acquires its own row regardless.
    assert!(
        acquire_with_grace(&claims, "t", "dead", lapsed, 10.0, &keys, 5.0)
            .unwrap()
            .is_some()
    );
    // Past the grace a different worker steals.
    let old = t0() + ChronoDuration::seconds(40);
    let stolen = acquire_with_grace(&claims, "t", "w", old, 10.0, &keys, 5.0)
        .unwrap()
        .unwrap();
    assert_eq!(stolen.worker_id, "w");
    // Grace 0 is the plain store steal.
    claims
        .acquire_claim("u", "dead", t0(), 10.0, &keys)
        .unwrap()
        .unwrap();
    assert!(
        acquire_with_grace(&claims, "u", "w", lapsed, 10.0, &keys, 0.0)
            .unwrap()
            .is_some()
    );
}

// --- the two-worker double-claim race -------------------------------------------

/// Worker B snapshots while every task is fresh, then parks between its
/// snapshot and its first claim until worker A has driven and released the
/// whole set. `release_claim` deletes the row, so B re-acquires each freed
/// claim off its stale snapshot; the post-claim recheck must decline.
fn two_worker_race(
    control_a: Arc<dyn HarnessStore>,
    claims_a: Arc<dyn ClaimStore>,
    control_b: Arc<dyn HarnessStore>,
    claims_b: Arc<dyn ClaimStore>,
    task_ids: &[&str],
    sandbox: &Path,
) -> (OrchestratorReport, OrchestratorReport) {
    let items: Vec<WorkItem> = task_ids.iter().map(|id| item(id)).collect();
    let b_snapshot_taken = Flag::default();
    let a_finished_all = Flag::default();

    let source_a = MemorySource::new(items.clone());
    let n = task_ids.len();
    let signal = a_finished_all.clone();
    *source_a.on_list.lock().unwrap() = Some(Box::new(move |call| {
        if call == n + 1 {
            signal.set();
        }
    }));
    let runner_a = ScriptedRunner::new();
    runner_a.script(task_ids[0], vec![done_after(b_snapshot_taken.clone())]);
    let runner_b = ScriptedRunner::new();

    let flag_b = b_snapshot_taken.clone();
    let wait_a = a_finished_all.clone();
    let clock_b: Clock = Arc::new(move || {
        if !flag_b.is_set() {
            flag_b.set();
            return t0();
        }
        assert!(wait_a.wait(Duration::from_secs(10)), "A never drained");
        t0()
    });

    let mut req_a =
        OrchestrateRequest::new(source_a, control_a, claims_a, runner_a, sandbox.join("a"));
    req_a.worker_id = Some("worker-a".into());
    req_a.lease_seconds = 60.0;
    req_a.max_retries = 0;
    let mut req_b = OrchestrateRequest::new(
        MemorySource::new(items),
        control_b,
        claims_b,
        runner_b,
        sandbox.join("b"),
    );
    req_b.worker_id = Some("worker-b".into());
    req_b.lease_seconds = 60.0;
    req_b.max_retries = 0;
    req_b.now = Some(clock_b);

    let spawn = |req: OrchestrateRequest| {
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(orchestrate(req))
                .unwrap()
        })
    };
    let tb = spawn(req_b);
    let ta = spawn(req_a);
    (ta.join().unwrap(), tb.join().unwrap())
}

#[test]
fn two_workers_run_each_task_exactly_once_in_memory() {
    let dir = tempfile::tempdir().unwrap();
    let control: Arc<dyn HarnessStore> = Arc::new(InMemoryStore::new());
    let claims: Arc<dyn ClaimStore> = Arc::new(InMemoryClaimStore::new());
    let ids = ["t1", "t2", "t3", "t4"];
    let (a, b) = two_worker_race(
        control.clone(),
        claims.clone(),
        control,
        claims,
        &ids,
        dir.path(),
    );
    let ran_a: BTreeSet<&str> = a.runs.iter().map(|r| r.task_id.as_str()).collect();
    let ran_b: BTreeSet<&str> = b.runs.iter().map(|r| r.task_id.as_str()).collect();
    assert!(ran_a.is_disjoint(&ran_b));
    assert_eq!(&ran_a | &ran_b, ids.iter().copied().collect());
    assert_eq!(a.runs.len() + b.runs.len(), ids.len());
    assert!(
        a.runs
            .iter()
            .chain(b.runs.iter())
            .all(|r| r.status == Status::Done)
    );
}

#[test]
fn fresh_selection_rechecks_terminal_state_under_claim_sqlite() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("flywheel.sqlite");
    let open = || -> (Arc<dyn HarnessStore>, Arc<dyn ClaimStore>) {
        (
            Arc::new(SqliteStore::open(&db).unwrap()),
            Arc::new(SqliteClaimStore::open(&db).unwrap()),
        )
    };
    let (control_a, claims_a) = open();
    let (control_b, claims_b) = open();
    let (a, b) = two_worker_race(
        control_a,
        claims_a,
        control_b,
        claims_b,
        &["t1"],
        dir.path(),
    );
    assert_eq!(ids(&a), ["t1"]);
    assert!(
        b.runs.is_empty(),
        "B observed the committed DONE under its claim and declined"
    );
    let inspect = SqliteStore::open(&db).unwrap();
    assert_eq!(
        inspect
            .list_lifecycles(&LifecycleFilter::default().with_task_id("t1"))
            .unwrap()
            .len(),
        1,
        "exactly one lifecycle was minted"
    );
}

// --- sandbox, submit, teardown -----------------------------------------------------

#[tokio::test]
async fn prepare_failure_skips_task_for_session_and_witnesses_it() {
    let f = Fixture::new();
    let strategy = f.strategy().fail_prepare("broken");
    let source = MemorySource::new(vec![item("broken"), item("fine")]);
    let mut req = f.request(source);
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), ["fine"]);
    assert!(f.claims.load_claim("broken").unwrap().is_none());
    let stops = f.claims.list_subject_stop_events("broken").unwrap();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].kind, STOP_PREPARE_SKIP);
    assert!(stops[0].detail.contains("cannot provision broken"));
    assert!(
        f.log
            .contains("broken: prepare failed (PrepareError: cannot provision broken); skipping")
    );
    assert_eq!(
        strategy
            .prepares()
            .iter()
            .filter(|(id, _)| id == "broken")
            .count(),
        1
    );
}

#[tokio::test]
async fn submit_runs_under_the_lease_and_teardown_always_runs() {
    let f = Fixture::new();
    let strategy = f.strategy();
    f.runner.script("fails", vec![failed("boom")]);
    let source = MemorySource::new(vec![item("ok"), item("fails")]);
    let mut req = f.request(source.clone());
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), ["ok", "fails"]);
    let submits = strategy.submits();
    assert_eq!(submits.len(), 2);
    for seen in &submits {
        assert_eq!(
            seen.claim_held_by.as_deref(),
            Some("worker-a"),
            "submit ran under the lease"
        );
        assert_eq!(seen.sandbox, f.sandbox_root().join(&seen.task_id));
    }
    assert_eq!(submits[1].status, Status::Failed);
    assert_eq!(strategy.teardowns(), 2);
    assert!(f.claims.list_claims().unwrap().is_empty());
    // The handle's env contribution reached the runner, and the report
    // reached the source after submit.
    let calls = f.runner.calls();
    assert_eq!(calls[0].task_id, "ok");
    assert_eq!(calls[0].run_id, report.runs[0].run_id);
    assert_eq!(calls[0].sandbox, f.sandbox_root().join("ok"));
    assert_eq!(
        calls[0].agent_env.get("SANDBOX_KIND").map(String::as_str),
        Some("scripted")
    );
    assert_eq!(calls[0].worker_id, "worker-a");
    assert_eq!(calls[0].source_ref, "ref:ok");
    assert_eq!(calls[0].max_retries, 0);
    assert!(!calls[0].invoke_present);
    let reports = source.reports();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[1].status, Status::Failed);
    assert_eq!(reports[1].error, "boom");
}

#[tokio::test]
async fn teardown_runs_when_the_runner_fails_and_the_error_propagates() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let runner: Arc<dyn RunTask> = Arc::new(|req: RunTaskRequest| -> RunTaskFuture {
        Box::pin(async move {
            finalize(&req, Status::Failed, "crash", Some(Outcome::InternalError));
            Err(RunTaskError::Other("entry crash".into()))
        })
    });
    let mut req = f.request(MemorySource::new(vec![item("crashy")]));
    req.run_task = runner;
    req.strategy = Some(strategy.clone());
    let err = orchestrate(req).await.unwrap_err();
    assert!(
        matches!(err, OrchestrateError::RunTask(RunTaskError::Other(_))),
        "{err}"
    );
    assert_eq!(strategy.teardowns(), 1);
    assert!(
        f.claims.load_claim("crashy").unwrap().is_none(),
        "lease released on the error path"
    );
}

#[tokio::test]
async fn a_panicking_sandbox_teardown_is_logged_and_the_lease_is_still_released() {
    let f = Fixture::new();
    let strategy = f.strategy();
    strategy.panic_teardown("leaky");
    let source = MemorySource::new(vec![item("leaky"), item("next")]);
    let mut req = f.request(source.clone());
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), ["leaky", "next"]);
    assert_eq!(report.runs[0].status, Status::Done);
    assert_eq!(
        strategy.teardowns(),
        2,
        "each sandbox is torn down exactly once"
    );
    assert!(f.log.contains(
        "[orchestrate] leaky: sandbox teardown failed (sandbox teardown panicked: scripted teardown panic for leaky); continuing"
    ));
    assert!(
        !f.log.contains("next: sandbox teardown failed"),
        "only the panicking teardown is reported"
    );
    assert!(
        f.claims.list_claims().unwrap().is_empty(),
        "the lease is released despite the teardown panic"
    );
    let releases: Vec<String> = f
        .claims
        .list_events()
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == EVENT_RELEASED)
        .map(|e| e.task_id)
        .collect();
    assert_eq!(releases, ["leaky", "next"]);
    assert_eq!(
        source.reports().len(),
        2,
        "the report still reached the source"
    );
}

#[tokio::test]
async fn drive_wires_the_landability_probe_into_the_harness_gate() {
    let f = Fixture::new();
    let strategy = f.strategy();
    strategy.set_landable("stale", false);
    strategy.refuse_blank("blank");
    strategy.panic_probe("panicky");
    let seen: GateVerdicts = Arc::default();
    let tasks = ["fresh", "stale", "blank", "panicky"];
    for id in tasks {
        f.runner
            .script(id, vec![Scripted::ConsultGate { seen: seen.clone() }]);
    }
    let mut req = f.request(MemorySource::new(tasks.iter().map(|id| item(id)).collect()));
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), tasks);
    assert_eq!(
        *seen.lock().unwrap(),
        [
            ("fresh".to_owned(), Some(None)),
            (
                "stale".to_owned(),
                Some(Some("scripted: not landable".to_owned()))
            ),
            (
                "blank".to_owned(),
                Some(Some("no landable change".to_owned()))
            ),
            ("panicky".to_owned(), Some(None)),
        ],
        "landable -> pass; refusal -> its reason (or a fallback); probe panic -> fail open"
    );
    let probe_failures: Vec<String> = f
        .log
        .lines()
        .into_iter()
        .filter(|l| l.contains("landability probe failed"))
        .collect();
    assert_eq!(
        probe_failures,
        [
            "[orchestrate] panicky: landability probe failed (panic: scripted probe panic for panicky); treating as landable"
        ]
    );

    // Without a wired strategy the harness's DONE edge stays ungated.
    let g = Fixture::new();
    let seen: GateVerdicts = Arc::default();
    g.runner.script(
        "ungated",
        vec![Scripted::ConsultGate { seen: seen.clone() }],
    );
    let report = run(g.request(MemorySource::new(vec![item("ungated")]))).await;
    assert_eq!(ids(&report), ["ungated"]);
    assert_eq!(*seen.lock().unwrap(), [("ungated".to_owned(), None)]);
}

#[tokio::test]
async fn report_failure_is_contained() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("a"), item("b")]);
    source.fail_report.store(true, Ordering::SeqCst);
    let report = run(f.request(source.clone())).await;
    assert_eq!(ids(&report), ["a", "b"]);
    assert_eq!(source.reports().len(), 2);
    assert!(f.log.contains(
        "a: work-source report failed (WorkSourceError: report endpoint down); continuing"
    ));
}

#[tokio::test]
async fn raising_source_ends_the_session_without_crashing() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("a")]);
    source.fail_list.store(true, Ordering::SeqCst);
    let report = run(f.request(source)).await;
    assert!(report.runs.is_empty());
    assert!(f.log.contains(
        "work-source listing failed (WorkSourceError: tracker unavailable); no work this pass"
    ));
}

#[tokio::test]
async fn statically_invalid_task_is_skipped_and_peer_runs() {
    let f = Fixture::new();
    let mut bad = item("bad");
    bad.task.graders = vec![Grader::Command(CommandGrader {
        run: String::new(),
        name: None,
    })];
    let mut req = f.request(MemorySource::new(vec![bad, item("good")]));
    req.repo_root = Some(f.dir.path().to_path_buf());
    let report = run(req).await;
    assert_eq!(ids(&report), ["good"]);
    assert!(f.log.contains("bad: invalid task definition ("));
    assert!(f.claims.load_claim("bad").unwrap().is_none());
}

// --- held-out gate ----------------------------------------------------------------

#[tokio::test]
async fn failing_held_out_gate_parks_and_suppresses_submit() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let root = f.dir.path().join("held-out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("gated.json"),
        r#"{"graders":[{"type":"command","run":"false","name":"oracle"}]}"#,
    )
    .unwrap();
    let mut req = f.request(MemorySource::new(vec![item("gated"), item("plain")]));
    req.strategy = Some(strategy.clone());
    req.held_out_source = Some(Arc::new(FilesystemHeldOutGraderSource::new(root)));
    let report = run(req).await;
    assert_eq!(ids(&report), ["gated", "plain"]);
    let gated = &report.runs[0];
    assert_eq!(gated.status, Status::Done);
    assert_eq!(gated.gate, Some(GateOutcome::Fail));
    assert!(gated.gate_reason.contains("held-out gate FAILED"));
    assert_eq!(report.runs[1].gate, Some(GateOutcome::NoGate));
    assert_eq!(
        strategy
            .submits()
            .iter()
            .map(|s| s.task_id.as_str())
            .collect::<Vec<_>>(),
        ["plain"],
        "the blocked land never reached submit"
    );
    let parks = landing_parks(f.control.as_ref(), &gated.run_id).unwrap();
    assert_eq!(parks.len(), 1);
    assert_eq!(parks[0].park_kind, PARK_KIND_HELD_OUT_GATE);
    assert!(f.log.contains("gated: held-out landing gate BLOCKED ("));
    assert_eq!(strategy.teardowns(), 2);
}

// --- stranded recovery, blocked resume, bare interrupt -----------------------------

#[tokio::test]
async fn stranded_lifecycle_is_recovered_then_task_runs() {
    let f = Fixture::new();
    f.seed("strand", "run-strand", Status::Running, "");
    let report = run(f.request(MemorySource::new(vec![item("strand")]))).await;
    assert_eq!(report.recovered, ["run-strand"]);
    assert_eq!(ids(&report), ["strand"]);
    // The finalized strand is a bare INTERRUPTED, resumed on its own run id.
    assert_eq!(report.runs[0].mode, RunMode::Resume);
    assert_eq!(report.runs[0].run_id, "run-strand");
    assert_eq!(f.lifecycle("run-strand").status, Status::Done);
}

#[tokio::test]
async fn peer_live_claim_protects_its_run_from_stranded_recovery() {
    let f = Fixture::new();
    f.seed("live", "run-live", Status::Running, "");
    f.claims
        .acquire_claim("live", "peer", t0(), 3600.0, &BTreeSet::new())
        .unwrap();
    let report = run(f.request(MemorySource::new(vec![item("live")]))).await;
    assert!(report.recovered.is_empty());
    assert!(report.runs.is_empty());
    assert_eq!(f.lifecycle("run-live").status, Status::Running);
}

#[tokio::test]
async fn blocked_then_unblocked_resumes_on_the_same_run_id() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let sentinel = f.dir.path().join("unblock-me");
    std::fs::write(&sentinel, "ready").unwrap();
    f.runner.script(
        "gated",
        vec![
            Scripted::Blocked {
                requires_json: blocked_requires(&sentinel, true),
            },
            done(),
        ],
    );
    let mut req = f.request(MemorySource::new(vec![item("gated")]));
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    let modes: Vec<(RunMode, Status)> = report.runs.iter().map(|r| (r.mode, r.status)).collect();
    assert_eq!(
        modes,
        [
            (RunMode::Fresh, Status::Interrupted),
            (RunMode::Resume, Status::Done)
        ]
    );
    assert_eq!(report.runs[0].run_id, report.runs[1].run_id);
    assert_eq!(f.lifecycle(&report.runs[1].run_id).status, Status::Done);
    assert_eq!(
        strategy.prepares(),
        [
            ("gated".to_owned(), SandboxMode::Fresh),
            ("gated".to_owned(), SandboxMode::Resume)
        ]
    );
    assert_eq!(strategy.teardowns(), 2);
}

#[tokio::test]
async fn still_blocked_task_is_not_rerun_and_its_recheck_sandbox_is_torn_down() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let missing = f.dir.path().join("never-created");
    f.runner.script(
        "stuck",
        vec![Scripted::Blocked {
            requires_json: blocked_requires(&missing, true),
        }],
    );
    let mut req = f.request(MemorySource::new(vec![item("stuck")]));
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(report.runs.len(), 1);
    assert_eq!(report.runs[0].status, Status::Interrupted);
    // One run prepare, one recheck prepare; both torn down; claim released.
    assert_eq!(strategy.prepares().len(), 2);
    assert_eq!(strategy.teardowns(), 2);
    assert!(f.claims.load_claim("stuck").unwrap().is_none());
}

#[tokio::test]
async fn bare_interrupted_task_resumes_on_its_own_run_id() {
    let f = Fixture::new();
    f.seed("paused", "run-paused", Status::Interrupted, "");
    let report = run(f.request(MemorySource::new(vec![item("paused")]))).await;
    assert_eq!(report.runs.len(), 1);
    assert_eq!(report.runs[0].mode, RunMode::Resume);
    assert_eq!(report.runs[0].run_id, "run-paused");
    assert_eq!(f.runner.calls()[0].mode, RunMode::Resume);
    assert_eq!(f.lifecycle("run-paused").status, Status::Done);
}

#[tokio::test]
async fn perpetually_failing_task_runs_once_and_stops() {
    let f = Fixture::new();
    f.runner.script("flaky", vec![failed("nope")]);
    let report = run(f.request(MemorySource::new(vec![item("flaky")]))).await;
    assert_eq!(report.runs.len(), 1);
    assert_eq!(report.runs[0].status, Status::Failed);
}

// --- approval resolve -----------------------------------------------------------

#[tokio::test]
async fn pending_approve_resolves_in_place_and_lands_through_the_strategy() {
    let f = Fixture::new();
    let strategy = f.strategy().park_sequence("gated", vec![None]);
    let mut gated = item("gated");
    gated.task = gated_task("gated");
    f.runner
        .script("gated", vec![Scripted::Await { ordinal: 1 }]);
    let mut req = f.request(MemorySource::new(vec![gated]));
    req.strategy = Some(strategy.clone());
    let first = run(req.clone()).await;
    assert_eq!(first.runs.len(), 1);
    assert_eq!(first.runs[0].status, Status::AwaitingApproval);
    let run_id = first.runs[0].run_id.clone();
    // A parked gate is surfaced to the human-review queue once, untouched.
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reason, "awaiting-approval");
    // Submit for the non-landing park status only.
    assert_eq!(strategy.submits().len(), 1);
    assert_eq!(strategy.submits()[0].status, Status::AwaitingApproval);

    // The operator's approve, bound to the gate parked now.
    flywheel_core::invoker_client::enqueue_approve(f.control.as_ref(), &run_id, t0()).unwrap();
    let second = run(req.clone()).await;
    assert!(
        second.runs.is_empty(),
        "resolution is in place, not a fresh drive"
    );
    let final_lc = f.lifecycle(&run_id);
    assert_eq!(final_lc.status, Status::Done);
    assert_eq!(final_lc.awaiting_manual_ordinal, None);
    let landed = strategy.submits();
    assert_eq!(landed.len(), 2);
    assert_eq!(landed[1].status, Status::Done);
    assert_eq!(landed[1].claim_held_by.as_deref(), Some("worker-a"));
    assert!(f.claims.list_claims().unwrap().is_empty());
    assert_eq!(
        f.claims.list_human_review_queue().unwrap().len(),
        1,
        "not re-queued"
    );
}

#[tokio::test]
async fn awaiting_approval_without_a_command_stays_parked() {
    let f = Fixture::new();
    let mut gated = item("gated");
    gated.task = gated_task("gated");
    f.runner
        .script("gated", vec![Scripted::Await { ordinal: 1 }]);
    let req = f.request(MemorySource::new(vec![gated]));
    let first = run(req.clone()).await;
    let run_id = first.runs[0].run_id.clone();
    let second = run(req).await;
    assert!(second.runs.is_empty());
    assert!(
        second.recovered.is_empty(),
        "AWAITING_APPROVAL is exempt from stranded recovery"
    );
    let lc = f.lifecycle(&run_id);
    assert_eq!(lc.status, Status::AwaitingApproval);
    assert_eq!(lc.awaiting_manual_ordinal, Some(1));
}

#[tokio::test]
async fn pending_reject_drives_the_retry_on_the_same_run() {
    let f = Fixture::new();
    let mut gated = item("gated");
    gated.task = gated_task("gated");
    f.runner
        .script("gated", vec![Scripted::Await { ordinal: 1 }, done()]);
    let mut req = f.request(MemorySource::new(vec![gated]));
    req.max_retries = 2;
    let first = run(req.clone()).await;
    let run_id = first.runs[0].run_id.clone();
    assert_eq!(first.runs[0].status, Status::AwaitingApproval);

    flywheel_core::invoker_client::enqueue_reject(
        f.control.as_ref(),
        &run_id,
        Some("use real samples"),
        t0(),
    )
    .unwrap();
    let second = run(req).await;
    assert_eq!(second.runs.len(), 1, "the rejected run is retried");
    assert_eq!(second.runs[0].run_id, run_id);
    assert_eq!(second.runs[0].mode, RunMode::Resume);
    let lc = f.lifecycle(&run_id);
    assert_eq!(lc.status, Status::Done);
    assert_eq!(lc.retries, 1, "the reject consumed one retry");
    assert!(f.claims.list_claims().unwrap().is_empty());
}

#[tokio::test]
async fn a_ready_run_nobody_drives_is_resumed() {
    // A reject resolved by a worker that exited before driving the retry
    // leaves the run at READY with no claim: the next worker resumes it.
    let f = Fixture::new();
    let mut gated = item("gated");
    gated.task = gated_task("gated");
    f.runner
        .script("gated", vec![Scripted::Await { ordinal: 1 }, done()]);
    let mut req = f.request(MemorySource::new(vec![gated.clone()]));
    req.max_retries = 2;
    let first = run(req.clone()).await;
    let run_id = first.runs[0].run_id.clone();
    flywheel_core::invoker_client::enqueue_reject(f.control.as_ref(), &run_id, None, t0()).unwrap();
    let mut lc = f.lifecycle(&run_id);
    let resolved = flywheel_core::harness::resolve_manual_approval(
        &mut lc,
        f.control.clone(),
        &gated.task,
        flywheel_core::harness::ResolveApprovalOptions::default().with_max_retries(2),
    )
    .unwrap();
    assert_eq!(resolved.reason, "rejected_retry");
    assert_eq!(f.lifecycle(&run_id).status, Status::Ready);

    let second = run(req).await;
    assert_eq!(second.runs.len(), 1);
    assert_eq!(second.runs[0].run_id, run_id);
    assert_eq!(second.runs[0].mode, RunMode::Resume);
    assert_eq!(f.lifecycle(&run_id).status, Status::Done);
}

#[tokio::test]
async fn a_ready_run_a_live_peer_holds_is_left_alone() {
    let f = Fixture::new();
    f.seed("held", "run-held", Status::FailedValidation, "x");
    let mut lc = f.lifecycle("run-held");
    let prev = lc.version;
    lc.transition_to(Status::Ready, "", Some(t0())).unwrap();
    f.control.update_lifecycle(&lc, prev).unwrap();
    f.claims
        .acquire_claim("held", "worker-b", t0(), 3600.0, &BTreeSet::new())
        .unwrap()
        .expect("peer claim");
    let report = run(f.request(MemorySource::new(vec![item("held")]))).await;
    assert!(report.runs.is_empty(), "a peer's READY run is not stolen");
    assert_eq!(f.lifecycle("run-held").status, Status::Ready);
}

#[tokio::test]
async fn empty_approval_mark_expires_and_is_reswept_in_the_same_session() {
    let f = Fixture::new();
    let clock_state = Arc::new(Mutex::new(t0()));
    let now: Clock = {
        let state = clock_state.clone();
        Arc::new(move || *state.lock().unwrap())
    };
    let mut gated = item("gated").with_priority(1);
    gated.task = gated_task("gated");
    let keepalive = item("keepalive").with_priority(0);
    f.runner
        .script("gated", vec![Scripted::Await { ordinal: 1 }]);
    let control = f.control.clone();
    let state = clock_state.clone();
    let hook: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let parked = control
            .list_lifecycles(
                &LifecycleFilter::default()
                    .with_statuses([Status::AwaitingApproval])
                    .with_task_id("gated"),
            )
            .unwrap();
        let now = *state.lock().unwrap();
        flywheel_core::invoker_client::enqueue_approve(control.as_ref(), &parked[0].run_id, now)
            .unwrap();
        *state.lock().unwrap() =
            now + ChronoDuration::seconds(APPROVAL_SWEEP_MARK_TTL_SECONDS as i64 + 5);
    });
    f.runner
        .script("keepalive", vec![Scripted::Hook { hook, sleep_ms: 0 }]);
    let mut req = f.request(MemorySource::new(vec![gated, keepalive]));
    req.now = Some(now);
    let report = run(req).await;
    let gated_runs: Vec<&RunRecord> = report
        .runs
        .iter()
        .filter(|r| r.task_id == "gated")
        .collect();
    assert_eq!(gated_runs.len(), 1);
    assert_eq!(gated_runs[0].status, Status::AwaitingApproval);
    let lc = f.lifecycle(&gated_runs[0].run_id);
    assert_eq!(
        lc.status,
        Status::Done,
        "the mid-session approve was consumed"
    );
    assert_eq!(lc.awaiting_manual_ordinal, None);
}

// --- landing re-drive --------------------------------------------------------------

#[tokio::test]
async fn landing_redrive_is_bounded_and_routes_to_the_queue_once() {
    let f = Fixture::new();
    // The first land parks; the re-drives park again; never lands.
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)]);
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(2);
    let report = run(req.clone()).await;
    let run_id = report.runs[0].run_id.clone();
    // 1 original park + 2 re-attempts.
    assert_eq!(landing_parks(f.control.as_ref(), &run_id).unwrap().len(), 3);
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reason, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(queue[0].run_id, run_id);
    assert!(queue[0].detail.contains("exhausted 2 re-attempt(s)"));
    // Submits: first land + 2 re-drives, every one under the lease.
    let submits = strategy.submits();
    assert_eq!(submits.len(), 3);
    assert!(
        submits
            .iter()
            .all(|s| s.claim_held_by.as_deref() == Some("worker-a"))
    );
    assert!(
        f.log.contains(
            "parked: parked landing routed to the human-review queue after 2 re-attempt(s)"
        )
    );
    // Paired audit records: two re-parked, one routed.
    let redriven: Vec<String> = f
        .control
        .list_domain_events(&run_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some(r.result),
            _ => None,
        })
        .collect();
    assert_eq!(redriven, ["re-parked", "re-parked", "routed"]);
    // A later session makes no further attempt and does not re-queue.
    run(req).await;
    assert_eq!(strategy.submits().len(), 3);
    assert_eq!(f.claims.list_human_review_queue().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failure_a_rerun_confirmed_is_not_redriven_until_what_it_lands_on_moves() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence(
            "parked",
            vec![Some(flywheel_core::events::PARK_KIND_STANDING_VERIFY), None],
        )
        .confirmed_on("parked", "b1..t1");
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(3);
    let report = run(req.clone()).await;
    let run_id = report.runs[0].run_id.clone();
    // Only the first land: the same tree would fail the same check.
    assert_eq!(strategy.submits().len(), 1);
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        queue[0].reason,
        flywheel_core::events::PARK_KIND_STANDING_VERIFY
    );
    assert!(
        queue[0]
            .detail
            .contains("a rerun on the same tree confirmed the failure")
            && queue[0].detail.contains("b1..t1"),
        "{}",
        queue[0].detail
    );
    let redriven: Vec<String> = f
        .control
        .list_domain_events(&run_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some(r.result),
            _ => None,
        })
        .collect();
    assert_eq!(redriven, ["routed"]);

    // The base moved: the same park is re-driven, and lands.
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence(
            "parked",
            vec![Some(flywheel_core::events::PARK_KIND_STANDING_VERIFY), None],
        )
        .confirmed_on("parked", "b1..t1")
        .moves_to("parked", "b2..t1");
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(3);
    run(req).await;
    assert_eq!(strategy.submits().len(), 2);
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
}

#[tokio::test]
async fn landing_redrive_lands_when_the_cause_clears_and_skips_unparked_runs() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let mut req = f.request(MemorySource::new(vec![item("parked"), item("clean")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(3);
    let report = run(req).await;
    let parked_run = report
        .runs
        .iter()
        .find(|r| r.task_id == "parked")
        .unwrap()
        .run_id
        .clone();
    let events = f.control.list_domain_events(&parked_run).unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload, DomainEventPayload::Landed(_)))
    );
    let redriven: Vec<String> = events
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some(r.result),
            _ => None,
        })
        .collect();
    assert_eq!(redriven, ["landed"]);
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
    assert!(
        f.log
            .contains("parked: re-drove parked landing to a merge after 1 re-attempt(s)")
    );
    // "clean" never parked: exactly one submit, no redrive record.
    assert_eq!(
        strategy
            .submits()
            .iter()
            .filter(|s| s.task_id == "clean")
            .count(),
        1
    );
}

#[tokio::test]
async fn landing_redrive_terminates_when_reparks_are_never_recorded() {
    let f = Fixture::new();
    // The first land records its park; every re-attempt then parks without
    // writing one, so the ledger's park count never advances.
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)])
        .unrecorded_reparks("parked");
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(2);
    let report = tokio::time::timeout(Duration::from_secs(30), run(req.clone()))
        .await
        .expect("the re-drive loop must terminate within its bound");
    let run_id = report.runs[0].run_id.clone();
    assert_eq!(landing_parks(f.control.as_ref(), &run_id).unwrap().len(), 1);
    // First land + exactly `bound` re-attempts, never more.
    assert_eq!(strategy.submits().len(), 3);
    let events = f.control.list_domain_events(&run_id).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, DomainEventPayload::Landed(_))),
        "nothing landed"
    );
    let redriven: Vec<String> = events
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some(r.result),
            _ => None,
        })
        .collect();
    assert_eq!(redriven, ["re-parked", "re-parked", "routed"]);
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reason, PARK_KIND_DIVERGENT_BASE);
    assert!(
        queue[0]
            .detail
            .contains("2 re-attempt(s) parked without a recorded landing-parked event")
    );
    assert!(f.log.contains("no landing-parked event was recorded"));
    assert!(!f.log.contains("re-drove parked landing to a merge"));
    // A later session sees the queue entry and makes no further attempt.
    run(req).await;
    assert_eq!(strategy.submits().len(), 3);
}

#[tokio::test]
async fn landing_redrive_reports_parked_not_landed_for_an_unrecorded_repark() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)])
        .unrecorded_reparks("parked");
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(0);
    let report = run(req).await;
    let run_id = report.runs[0].run_id.clone();
    let control: Arc<dyn HarnessStore> = f.control.clone();
    let claims: Arc<dyn ClaimStore> = f.claims.clone();
    let clock = fixed(t0());
    let gate_options = GateOptions::default();
    let ctx = LandingRedriveContext {
        control: &control,
        claims: &claims,
        strategy: strategy.as_ref(),
        worker_id: "worker-a",
        bound: 2,
        held_out_source: None,
        gate_options: &gate_options,
        lease_seconds: 60.0,
        heartbeat_interval: 20.0,
        steal_grace_seconds: 0.0,
        now: &clock,
        log: None,
    };
    let request = SubmitRequest::new(
        task("parked"),
        run_id.clone(),
        Status::Done,
        f.sandbox_root().join("parked"),
    );
    let outcomes = tokio::time::timeout(
        Duration::from_secs(30),
        redrive_parked_landings(&ctx, &[request], &mut BTreeSet::new()),
    )
    .await
    .expect("the re-drive loop must terminate within its bound")
    .unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, RedriveResult::Queued);
    assert_eq!(outcomes[0].attempts, 2);
    assert_eq!(outcomes[0].park_kind, PARK_KIND_DIVERGENT_BASE);
}

#[tokio::test]
async fn landing_redrive_skips_a_run_the_probe_reports_not_landable() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)])
        .set_landable("parked", false);
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(3);
    // Not landable at the harness gate: the run is re-driven to FAILED by
    // the harness in production; the scripted runner still reports DONE, so
    // the first submit parks and the re-driver's probe then skips it.
    let report = run(req).await;
    let run_id = report.runs[0].run_id.clone();
    assert_eq!(landing_parks(f.control.as_ref(), &run_id).unwrap().len(), 1);
    assert_eq!(
        strategy.submits().len(),
        1,
        "no re-attempt for a not-landable run"
    );
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
}

/// Run [`redrive_parked_landings`] once for the DONE run of `task_id` on a
/// fixed clock, logging into the fixture's log.
async fn redrive_directly(
    f: &Fixture,
    strategy: &ScriptedStrategy,
    task_id: &str,
    run_id: &str,
    bound: u32,
) -> Vec<RedriveOutcome> {
    let control: Arc<dyn HarnessStore> = f.control.clone();
    let claims: Arc<dyn ClaimStore> = f.claims.clone();
    let clock = fixed(t0());
    let gate_options = GateOptions::default();
    let sink = f.log.sink();
    let ctx = LandingRedriveContext {
        control: &control,
        claims: &claims,
        strategy,
        worker_id: "worker-a",
        bound,
        held_out_source: None,
        gate_options: &gate_options,
        lease_seconds: 60.0,
        heartbeat_interval: 20.0,
        steal_grace_seconds: 0.0,
        now: &clock,
        log: Some(&sink),
    };
    let request = SubmitRequest::new(
        task(task_id),
        run_id.to_owned(),
        Status::Done,
        f.sandbox_root().join(task_id),
    );
    tokio::time::timeout(
        Duration::from_secs(30),
        redrive_parked_landings(&ctx, &[request], &mut BTreeSet::new()),
    )
    .await
    .expect("the re-drive loop must terminate within its bound")
    .unwrap()
}

fn redriven_results(f: &Fixture, run_id: &str) -> Vec<String> {
    f.control
        .list_domain_events(run_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some(r.result),
            _ => None,
        })
        .collect()
}

/// Park the first land of `parked` and return its run id; no re-drive yet.
async fn parked_run(f: &Fixture, strategy: &Arc<ScriptedStrategy>) -> String {
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(0);
    let report = run(req).await;
    let run_id = report.runs[0].run_id.clone();
    assert_eq!(landing_parks(f.control.as_ref(), &run_id).unwrap().len(), 1);
    assert_eq!(strategy.submits().len(), 1);
    run_id
}

#[tokio::test]
async fn landing_redrive_defers_a_peer_claimed_run_without_attempting_it() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)]);
    let run_id = parked_run(&f, &strategy).await;
    let peer = f
        .claims
        .acquire_claim("parked", "worker-b", t0(), 600.0, &BTreeSet::new())
        .unwrap()
        .expect("the peer takes the free claim");

    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 2).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, RedriveResult::InProgress);
    assert_eq!(outcomes[0].attempts, 0);
    assert_eq!(outcomes[0].park_kind, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(strategy.submits().len(), 1, "no land under a peer's claim");
    assert!(redriven_results(&f, &run_id).is_empty());
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
    assert_eq!(
        f.claims.load_claim("parked").unwrap().map(|c| c.worker_id),
        Some("worker-b".to_owned()),
        "the peer's claim is left untouched"
    );

    // Deferred, not dropped: once the peer lets go the bound is spent.
    f.claims.release_claim(&peer, Some(t0())).unwrap();
    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 2).await;
    assert_eq!(outcomes[0].result, RedriveResult::Queued);
    assert_eq!(outcomes[0].attempts, 2);
    assert_eq!(strategy.submits().len(), 3);
    assert_eq!(
        redriven_results(&f, &run_id),
        ["re-parked", "re-parked", "routed"]
    );
}

#[tokio::test]
async fn landing_redrive_skips_a_run_whose_landability_probe_panics() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)]);
    let run_id = parked_run(&f, &strategy).await;
    strategy.panic_probe("parked");

    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 2).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, RedriveResult::Skipped);
    assert_eq!(outcomes[0].attempts, 0);
    assert_eq!(outcomes[0].park_kind, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(strategy.submits().len(), 1, "a panicking probe never lands");
    assert!(redriven_results(&f, &run_id).is_empty());
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
    assert!(f.claims.list_claims().unwrap().is_empty());
    assert!(f.log.contains(
        "parked: landability probe failed during re-drive (panic: scripted probe panic for parked); skipping"
    ));
}

#[tokio::test]
async fn landing_redrive_records_nothing_for_a_no_op_reattempt() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)]);
    let run_id = parked_run(&f, &strategy).await;
    // The re-attempt neither lands nor parks.
    strategy.clear_park_sequence("parked");

    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, RedriveResult::Skipped);
    assert_eq!(outcomes[0].attempts, 1, "a no-op stops the loop at once");
    assert_eq!(outcomes[0].park_kind, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(strategy.submits().len(), 2);
    assert_eq!(
        strategy.submits()[1].claim_held_by.as_deref(),
        Some("worker-a"),
        "the re-attempt ran under the re-driver's claim"
    );
    assert!(redriven_results(&f, &run_id).is_empty());
    assert_eq!(landing_parks(f.control.as_ref(), &run_id).unwrap().len(), 1);
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
    assert!(f.claims.list_claims().unwrap().is_empty(), "claim released");
    assert!(
        f.log
            .contains("parked: landing re-drive was a no-op (nothing scripted); nothing recorded")
    );
}

#[tokio::test]
async fn landing_redrive_never_lands_a_strand_the_operator_resolved_after_its_park() {
    let f = Fixture::new();
    // First land parks; any re-attempt would land.
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let run_id = parked_run(&f, &strategy).await;
    // A stale marker (older than the park) does not stop the re-driver ...
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "parked",
            "operator abandoned an earlier strand",
            Utc::now() - ChronoDuration::hours(1),
            RESOLUTION_ATTRIBUTION_OPERATOR,
        )
        .unwrap();
    // ... but `fw resolve` after the park abandons it.
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "parked",
            "operator abandoned the strand: superseded by hand",
            Utc::now(),
            RESOLUTION_ATTRIBUTION_OPERATOR,
        )
        .unwrap();

    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].result, RedriveResult::Skipped);
    assert_eq!(outcomes[0].attempts, 0);
    assert_eq!(outcomes[0].park_kind, PARK_KIND_DIVERGENT_BASE);
    assert_eq!(
        strategy.submits().len(),
        1,
        "an abandoned strand is never re-landed"
    );
    assert!(redriven_results(&f, &run_id).is_empty());
    assert!(f.claims.list_human_review_queue().unwrap().is_empty());
    assert!(f.claims.list_claims().unwrap().is_empty());
    assert!(
        f.log
            .contains("parked: parked landing was resolved after its latest park; not re-driving")
    );

    // A park appended after the marker is a fresh strand: re-driven again.
    std::thread::sleep(Duration::from_millis(5));
    strategy.append(
        &run_id,
        DomainEventPayload::LandingParked(LandingParked {
            park_kind: PARK_KIND_DIVERGENT_BASE.to_owned(),
            detail: "re-parked after the resolution".to_owned(),
            ..LandingParked::default()
        }),
    );
    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes[0].result, RedriveResult::Landed);
    assert_eq!(outcomes[0].attempts, 1);
    assert_eq!(strategy.submits().len(), 2);
    assert_eq!(redriven_results(&f, &run_id), ["landed"]);
}

// --- operator re-land ---------------------------------------------------------------

/// Stands in for the git candidate builder: each build is a fresh scratch
/// directory (holding `marker` when set, the stand-in for content only the
/// rebased tree carries), removed again when the tree drops.
#[derive(Default)]
struct ScratchCandidate {
    root: PathBuf,
    marker: Option<&'static str>,
    fail: Option<&'static str>,
    builds: Mutex<Vec<PathBuf>>,
    dropped: Arc<AtomicUsize>,
}

impl ScratchCandidate {
    fn new(f: &Fixture, marker: Option<&'static str>) -> Self {
        Self {
            root: f.dir.path().join("candidates"),
            marker,
            ..Self::default()
        }
    }

    fn builds(&self) -> Vec<PathBuf> {
        self.builds.lock().unwrap().clone()
    }
}

impl LandingCandidate for ScratchCandidate {
    fn candidate_tree(&self, request: &SubmitRequest) -> Result<CandidateTree, String> {
        if let Some(reason) = self.fail {
            return Err(reason.to_owned());
        }
        let mut builds = self.builds.lock().unwrap();
        let dir = self
            .root
            .join(format!("{}-{}", request.task_id, builds.len()));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(marker) = self.marker {
            std::fs::write(dir.join(marker), "rebased").unwrap();
        }
        builds.push(dir.clone());
        let dropped = self.dropped.clone();
        Ok(CandidateTree::new(dir.clone()).with_cleanup(move || {
            let _ = std::fs::remove_dir_all(&dir);
            dropped.fetch_add(1, Ordering::SeqCst);
        }))
    }
}

/// A workspace seam that records its calls (and who held the claim during
/// `materialize`), optionally refusing the preflight.
#[derive(Default)]
struct RecordingWorkspace {
    claims: Option<Arc<dyn ClaimStore>>,
    refuse: Option<&'static str>,
    calls: Mutex<Vec<(String, Option<String>)>>,
}

impl RelandWorkspace for RecordingWorkspace {
    fn preflight(&self, request: &SubmitRequest) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(("preflight".to_owned(), None));
        match self.refuse {
            Some(reason) => Err(format!("{reason} for {}", request.task_id)),
            None => Ok(()),
        }
    }

    fn materialize(&self, request: &SubmitRequest) -> Result<(), String> {
        let holder = self.claims.as_ref().and_then(|claims| {
            claims
                .load_claim(&request.task_id)
                .unwrap()
                .map(|c| c.worker_id)
        });
        self.calls
            .lock()
            .unwrap()
            .push(("materialize".to_owned(), holder));
        Ok(())
    }
}

/// Register a held-out oracle for `parked` that passes only when `marker`
/// exists in the tree it grades.
fn reland_oracle(f: &Fixture, marker: &str) -> FilesystemHeldOutGraderSource {
    let root = f.dir.path().join("held-out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("parked.json"),
        format!(r#"{{"graders":[{{"type":"command","run":"test -f {marker}","name":"oracle"}}]}}"#),
    )
    .unwrap();
    FilesystemHeldOutGraderSource::new(root)
}

/// Run one operator re-land of `parked` on the wall clock (so its records
/// postdate the scripted parks) as `operator-1`.
async fn reland_directly(
    f: &Fixture,
    strategy: &ScriptedStrategy,
    candidate: &dyn LandingCandidate,
    workspace: Option<&dyn RelandWorkspace>,
    held_out: Option<&dyn HeldOutGraderSource>,
) -> RelandOutcome {
    let control: Arc<dyn HarnessStore> = f.control.clone();
    let claims: Arc<dyn ClaimStore> = f.claims.clone();
    let clock: Clock = Arc::new(Utc::now);
    let gate_options = GateOptions::default();
    let sink = f.log.sink();
    let ctx = RelandContext {
        control: &control,
        claims: &claims,
        strategy,
        candidate,
        workspace,
        worker_id: "operator-1",
        held_out_source: held_out,
        gate_options: &gate_options,
        lease_seconds: 60.0,
        heartbeat_interval: 20.0,
        steal_grace_seconds: 0.0,
        now: &clock,
        log: Some(&sink),
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        reland(&ctx, &item("parked"), f.sandbox_root().join("parked")),
    )
    .await
    .expect("a re-land makes one bounded attempt")
    .unwrap()
}

fn decision_kinds(f: &Fixture, run_id: &str) -> Vec<&'static str> {
    f.control
        .list_domain_events(run_id)
        .unwrap()
        .into_iter()
        .filter(|e| {
            matches!(
                e.payload,
                DomainEventPayload::HeldOutGateEvaluated(_)
                    | DomainEventPayload::LandingParked(_)
                    | DomainEventPayload::Landed(_)
                    | DomainEventPayload::LandingRedriven(_)
            )
        })
        .map(|e| e.payload.kind().as_str())
        .collect()
}

fn redriven_records(f: &Fixture, run_id: &str) -> Vec<(String, String, String)> {
    f.control
        .list_domain_events(run_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.payload {
            DomainEventPayload::LandingRedriven(r) => Some((r.result, r.park_kind, r.initiator)),
            _ => None,
        })
        .collect()
}

fn reland_resolutions(f: &Fixture) -> usize {
    f.claims
        .list_subject_stop_events("parked")
        .unwrap()
        .iter()
        .filter(|e| e.kind == STOP_RESOLVED && e.attribution == RESOLUTION_ATTRIBUTION_RELAND)
        .count()
}

/// Every row a refused re-land must leave untouched.
fn reland_ledger_snapshot(f: &Fixture, run_id: &str, strategy: &ScriptedStrategy) -> [usize; 5] {
    [
        f.control.list_domain_events(run_id).unwrap().len(),
        f.claims.list_stop_events().unwrap().len(),
        f.claims.list_events().unwrap().len(),
        f.claims.list_claims().unwrap().len(),
        strategy.submits().len(),
    ]
}

/// Park `parked` and route it to the human-review queue, as the bounded
/// re-driver leaves a run it gave up on.
async fn routed_parked_run(f: &Fixture, strategy: &Arc<ScriptedStrategy>, kind: &str) -> String {
    let run_id = parked_run(f, strategy).await;
    f.claims
        .record_human_review(kind, "parked", t0(), &run_id, "landing re-drive exhausted")
        .unwrap();
    run_id
}

#[tokio::test]
async fn reland_lands_after_the_gate_grades_the_candidate_tree_and_resolves_with_reland() {
    let f = Fixture::new();
    // The first land parks; the re-land's submit lands.
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_HELD_OUT_GATE), None]);
    let run_id = routed_parked_run(&f, &strategy, PARK_KIND_HELD_OUT_GATE).await;
    // The oracle passes only on the candidate (rebased) tree: the run's own
    // sandbox lacks the marker.
    let source = reland_oracle(&f, "REBASED_MARKER");
    let candidate = ScratchCandidate::new(&f, Some("REBASED_MARKER"));
    let workspace = RecordingWorkspace {
        claims: Some(f.claims.clone()),
        ..RecordingWorkspace::default()
    };

    let outcome = reland_directly(&f, &strategy, &candidate, Some(&workspace), Some(&source)).await;
    assert_eq!(
        outcome,
        RelandOutcome::Landed {
            run_id: run_id.clone(),
            strategy: "scripted".into(),
            landed_ref: "abc123".into(),
        }
    );
    // Exactly one gate on the candidate tree, then one submit from the
    // run's sandbox (so submit's own rebase path still runs) under the
    // operator's claim.
    assert_eq!(candidate.builds().len(), 1);
    assert_eq!(
        candidate.dropped.load(Ordering::SeqCst),
        1,
        "scratch tree removed"
    );
    assert!(!candidate.builds()[0].exists());
    let submits = strategy.submits();
    assert_eq!(submits.len(), 2);
    assert_eq!(submits[1].claim_held_by.as_deref(), Some("operator-1"));
    assert_eq!(submits[1].sandbox, f.sandbox_root().join("parked"));
    assert_eq!(
        *workspace.calls.lock().unwrap(),
        [
            ("preflight".to_owned(), None),
            ("materialize".to_owned(), Some("operator-1".to_owned()))
        ],
        "materialize runs under the operator's claim"
    );
    let events = f.control.list_domain_events(&run_id).unwrap();
    let gate = events
        .iter()
        .find_map(|e| match &e.payload {
            DomainEventPayload::HeldOutGateEvaluated(g) => Some(g.clone()),
            _ => None,
        })
        .expect("the fresh gate recorded its verdict");
    assert_eq!(gate.outcome, "pass");
    assert_eq!(
        decision_kinds(&f, &run_id),
        [
            "landing_parked",
            "held_out_gate_evaluated",
            "landed",
            "landing_redriven"
        ]
    );
    assert_eq!(
        redriven_records(&f, &run_id),
        [(
            "landed".to_owned(),
            PARK_KIND_HELD_OUT_GATE.to_owned(),
            "operator".to_owned()
        )]
    );
    assert_eq!(reland_resolutions(&f), 1);
    let last_stop = f
        .claims
        .list_subject_stop_events("parked")
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(last_stop.kind, STOP_RESOLVED);
    assert_eq!(last_stop.attribution, RESOLUTION_ATTRIBUTION_RELAND);
    assert!(f.claims.list_claims().unwrap().is_empty(), "claim released");
    // The routed entry stays a queue record; the re-driver's bound is never
    // re-armed and it makes no further attempt for the landed run.
    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes[0].result, RedriveResult::Queued);
    assert_eq!(outcomes[0].attempts, 0);
    assert_eq!(strategy.submits().len(), 2);
    assert_eq!(redriven_records(&f, &run_id).len(), 1);
}

#[tokio::test]
async fn reland_landed_run_gets_no_further_attempt_from_later_worker_passes() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    // Parked once, never routed: the re-driver would still re-drive it.
    let run_id = parked_run(&f, &strategy).await;
    let candidate = ScratchCandidate::new(&f, None);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert!(outcome.is_landed());
    // No held-out source: the gate never grades a tree, so none is built.
    assert!(candidate.builds().is_empty());
    let before = decision_kinds(&f, &run_id);
    assert_eq!(before.last(), Some(&"landing_redriven"));

    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes[0].result, RedriveResult::Skipped);
    assert_eq!(outcomes[0].attempts, 0);
    let mut req = f.request(MemorySource::new(vec![item("parked")]));
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(3);
    for _ in 0..3 {
        run(req.clone()).await;
    }
    assert_eq!(
        strategy.submits().len(),
        2,
        "no landing attempt after the re-land"
    );
    assert_eq!(decision_kinds(&f, &run_id), before);
    assert_eq!(reland_resolutions(&f), 1);
}

#[tokio::test]
async fn reland_gate_failure_reparks_held_out_gate_and_never_resolves() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_HELD_OUT_GATE), None]);
    let run_id = routed_parked_run(&f, &strategy, PARK_KIND_HELD_OUT_GATE).await;
    let source = reland_oracle(&f, "REBASED_MARKER");
    // The candidate lacks what the oracle requires: the gate fails.
    let candidate = ScratchCandidate::new(&f, None);
    let stops_before = f.claims.list_stop_events().unwrap().len();

    let outcome = reland_directly(&f, &strategy, &candidate, None, Some(&source)).await;
    let RelandOutcome::Reparked {
        run_id: reparked_run,
        park_kind,
        detail,
    } = outcome
    else {
        panic!("expected a re-park, got {outcome:?}");
    };
    assert_eq!(reparked_run, run_id);
    assert_eq!(park_kind, PARK_KIND_HELD_OUT_GATE);
    assert!(detail.contains("held-out gate FAILED"));
    assert_eq!(
        strategy.submits().len(),
        1,
        "a blocked gate never reaches submit"
    );
    assert_eq!(
        decision_kinds(&f, &run_id),
        [
            "landing_parked",
            "held_out_gate_evaluated",
            "landing_parked",
            "landing_redriven"
        ]
    );
    assert_eq!(
        redriven_records(&f, &run_id),
        [(
            "re-parked".to_owned(),
            PARK_KIND_HELD_OUT_GATE.to_owned(),
            "operator".to_owned()
        )]
    );
    assert_eq!(f.claims.list_stop_events().unwrap().len(), stops_before);
    assert_eq!(reland_resolutions(&f), 0);
    assert!(f.claims.list_claims().unwrap().is_empty());
    // Still routed: the re-driver stays disarmed.
    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 3).await;
    assert_eq!(outcomes[0].result, RedriveResult::Queued);
    assert_eq!(strategy.submits().len(), 1);
}

#[tokio::test]
async fn reland_records_each_submit_gates_park_kind_and_never_resolves() {
    for kind in [
        PARK_KIND_DIVERGENT_BASE,
        flywheel_core::events::PARK_KIND_STANDING_VERIFY,
        flywheel_core::events::PARK_KIND_PROTECTED_PATHS,
    ] {
        let f = Fixture::new();
        let strategy = f
            .strategy()
            .park_sequence("parked", vec![Some(PARK_KIND_HELD_OUT_GATE), Some(kind)]);
        let run_id = routed_parked_run(&f, &strategy, PARK_KIND_HELD_OUT_GATE).await;
        let source = reland_oracle(&f, "REBASED_MARKER");
        let candidate = ScratchCandidate::new(&f, Some("REBASED_MARKER"));

        let outcome = reland_directly(&f, &strategy, &candidate, None, Some(&source)).await;
        match &outcome {
            RelandOutcome::Reparked { park_kind, .. } => assert_eq!(park_kind, kind),
            other => panic!("{kind}: expected a re-park, got {other:?}"),
        }
        assert_eq!(
            strategy.submits().len(),
            2,
            "{kind}: the gate passed into submit"
        );
        assert_eq!(
            decision_kinds(&f, &run_id),
            [
                "landing_parked",
                "held_out_gate_evaluated",
                "landing_parked",
                "landing_redriven"
            ],
            "{kind}"
        );
        assert_eq!(
            redriven_records(&f, &run_id),
            [(
                "re-parked".to_owned(),
                kind.to_owned(),
                "operator".to_owned()
            )]
        );
        assert_eq!(reland_resolutions(&f), 0, "{kind}");
        assert!(
            f.claims
                .list_subject_stop_events("parked")
                .unwrap()
                .iter()
                .all(|e| e.kind != STOP_RESOLVED),
            "{kind}: no stop-resolved of any attribution"
        );
    }
}

#[tokio::test]
async fn reland_automatic_redrives_carry_no_initiator_and_the_operator_attempt_does() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE)]);
    let run_id = parked_run(&f, &strategy).await;
    let outcomes = redrive_directly(&f, &strategy, "parked", &run_id, 2).await;
    assert_eq!(outcomes[0].result, RedriveResult::Queued);
    let candidate = ScratchCandidate::new(&f, None);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert!(matches!(outcome, RelandOutcome::Reparked { .. }));
    let initiators: Vec<(String, String)> = redriven_records(&f, &run_id)
        .into_iter()
        .map(|(result, _, initiator)| (result, initiator))
        .collect();
    assert_eq!(
        initiators,
        [
            ("re-parked".to_owned(), String::new()),
            ("re-parked".to_owned(), String::new()),
            ("routed".to_owned(), String::new()),
            ("re-parked".to_owned(), "operator".to_owned()),
        ]
    );
}

#[tokio::test]
async fn reland_refuses_without_recording_or_claiming_when_nothing_is_relandable() {
    // No DONE run at all.
    let f = Fixture::new();
    let strategy = f.strategy();
    f.seed("parked", "run-failed", Status::Failed, "boom");
    let before = reland_ledger_snapshot(&f, "run-failed", &strategy);
    let candidate = ScratchCandidate::new(&f, None);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::NoDoneRun {
            task_id: "parked".into()
        })
    );
    assert_eq!(reland_ledger_snapshot(&f, "run-failed", &strategy), before);

    // A DONE run that never parked.
    let f = Fixture::new();
    let strategy = f.strategy();
    f.seed("parked", "run-clean", Status::Done, "");
    let before = reland_ledger_snapshot(&f, "run-clean", &strategy);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::NeverParked {
            run_id: "run-clean".into()
        })
    );
    assert_eq!(reland_ledger_snapshot(&f, "run-clean", &strategy), before);

    // Already landed after its latest park.
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let run_id = parked_run(&f, &strategy).await;
    std::thread::sleep(Duration::from_millis(5));
    strategy.append(
        &run_id,
        DomainEventPayload::Landed(Landed {
            strategy: "merge".into(),
            landed_ref: "def456".into(),
            ..Landed::default()
        }),
    );
    let before = reland_ledger_snapshot(&f, &run_id, &strategy);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::AlreadyLanded {
            run_id: run_id.clone()
        })
    );
    assert_eq!(reland_ledger_snapshot(&f, &run_id, &strategy), before);

    // Resolved (abandoned) after its latest park.
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let run_id = parked_run(&f, &strategy).await;
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "parked",
            "operator abandoned the strand",
            Utc::now(),
            RESOLUTION_ATTRIBUTION_OPERATOR,
        )
        .unwrap();
    let before = reland_ledger_snapshot(&f, &run_id, &strategy);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::ResolvedSinceLatestPark {
            run_id: run_id.clone()
        })
    );
    assert_eq!(reland_ledger_snapshot(&f, &run_id, &strategy), before);

    // The workspace preflight refuses (the CLI's missing-branch check).
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let run_id = parked_run(&f, &strategy).await;
    let workspace = RecordingWorkspace {
        refuse: Some("task branch is gone"),
        ..RecordingWorkspace::default()
    };
    let before = reland_ledger_snapshot(&f, &run_id, &strategy);
    let outcome = reland_directly(&f, &strategy, &candidate, Some(&workspace), None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::Workspace {
            run_id: run_id.clone(),
            reason: "task branch is gone for parked".into()
        })
    );
    assert_eq!(reland_ledger_snapshot(&f, &run_id, &strategy), before);
    assert_eq!(
        workspace.calls.lock().unwrap().len(),
        1,
        "never materialized"
    );
    assert!(candidate.builds().is_empty());
}

#[tokio::test]
async fn reland_refuses_naming_the_holder_while_another_worker_holds_the_claim() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_DIVERGENT_BASE), None]);
    let run_id = routed_parked_run(&f, &strategy, PARK_KIND_DIVERGENT_BASE).await;
    f.claims
        .acquire_claim(
            "parked",
            "worker-busy-7",
            Utc::now(),
            600.0,
            &BTreeSet::new(),
        )
        .unwrap()
        .expect("the peer takes the free claim");
    let before = reland_ledger_snapshot(&f, &run_id, &strategy);
    let candidate = ScratchCandidate::new(&f, None);
    let outcome = reland_directly(&f, &strategy, &candidate, None, None).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::ClaimHeld {
            run_id: run_id.clone(),
            holder: "worker-busy-7".into()
        })
    );
    let RelandOutcome::Refused(refusal) = &outcome else {
        unreachable!()
    };
    assert!(refusal.to_string().contains("worker-busy-7"));
    assert_eq!(reland_ledger_snapshot(&f, &run_id, &strategy), before);
    assert_eq!(
        f.claims.load_claim("parked").unwrap().map(|c| c.worker_id),
        Some("worker-busy-7".to_owned()),
        "the peer's claim is left untouched"
    );
}

#[tokio::test]
async fn reland_candidate_failure_aborts_before_the_gate_with_nothing_recorded() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parked", vec![Some(PARK_KIND_HELD_OUT_GATE), None]);
    let run_id = routed_parked_run(&f, &strategy, PARK_KIND_HELD_OUT_GATE).await;
    let source = reland_oracle(&f, "REBASED_MARKER");
    let candidate = ScratchCandidate {
        fail: Some("rebase onto main conflicted"),
        ..ScratchCandidate::new(&f, None)
    };
    let events_before = f.control.list_domain_events(&run_id).unwrap().len();
    let stops_before = f.claims.list_stop_events().unwrap().len();
    let outcome = reland_directly(&f, &strategy, &candidate, None, Some(&source)).await;
    assert_eq!(
        outcome,
        RelandOutcome::Refused(RelandRefusal::Workspace {
            run_id: run_id.clone(),
            reason: "rebase onto main conflicted".into()
        })
    );
    assert_eq!(
        f.control.list_domain_events(&run_id).unwrap().len(),
        events_before,
        "no gate verdict, park, or redrive record"
    );
    assert_eq!(f.claims.list_stop_events().unwrap().len(), stops_before);
    assert_eq!(strategy.submits().len(), 1);
    assert!(f.claims.list_claims().unwrap().is_empty(), "claim released");
}

// --- session pause ------------------------------------------------------------------

#[tokio::test]
async fn session_pause_blocks_peers_pool_wide_until_the_clamped_horizon() {
    let f = Fixture::new();
    let far_reset = t0() + ChronoDuration::hours(5);
    f.runner.script(
        "limit",
        vec![Scripted::SessionLimit {
            reset_at: far_reset,
        }],
    );
    let ceiling = 100.0;
    let mut req_a = f.request(MemorySource::new(vec![item("limit")]));
    req_a.session_pause_ceiling_seconds = ceiling;
    let a = run(req_a).await;
    assert_eq!(ids(&a), ["limit"]);
    assert_eq!(a.runs[0].status, Status::Failed);
    assert!(f.log.contains("limit: session limit reached (reset"));
    assert!(f.log.contains("pausing pool-wide claiming until"));
    let pauses = f.claims.list_session_pauses().unwrap();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].run_id, a.runs[0].run_id);
    assert_eq!(pauses[0].reset_at, far_reset);
    assert_eq!(pauses[0].pause_until, t0() + ChronoDuration::seconds(100));

    let work = MemorySource::new(vec![item("work")]);
    let mut req_b = f.request(work.clone());
    req_b.worker_id = Some("worker-b".into());
    req_b.now = Some(fixed(t0() + ChronoDuration::seconds(10)));
    req_b.session_pause_ceiling_seconds = ceiling;
    let b = run(req_b).await;
    assert!(b.runs.is_empty(), "declined every fresh claim while paused");
    assert!(f.log.contains("session-limit pause active until"));

    let mut req_c = f.request(work);
    req_c.worker_id = Some("worker-c".into());
    req_c.now = Some(fixed(t0() + ChronoDuration::seconds(200)));
    req_c.session_pause_ceiling_seconds = ceiling;
    let c = run(req_c).await;
    assert_eq!(ids(&c), ["work"]);
    assert_eq!(c.runs[0].status, Status::Done);
}

#[tokio::test]
async fn session_pause_ceiling_zero_never_pauses() {
    let f = Fixture::new();
    f.runner.script(
        "limit",
        vec![Scripted::SessionLimit {
            reset_at: t0() + ChronoDuration::hours(5),
        }],
    );
    let a = run(f.request(MemorySource::new(vec![item("limit")]))).await;
    assert_eq!(ids(&a), ["limit"]);
    assert!(f.claims.list_session_pauses().unwrap().is_empty());
    assert!(f.claims.session_pause_until(t0(), "").unwrap().is_none());
    let mut req_b = f.request(MemorySource::new(vec![item("work")]));
    req_b.now = Some(fixed(t0() + ChronoDuration::seconds(10)));
    let b = run(req_b).await;
    assert_eq!(ids(&b), ["work"]);
}

// --- shutdown, cancellation, claim loss, in-band interrupt ------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_signal_releases_claims_tears_down_and_returns_the_partial_report() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let started = Flag::default();
    f.runner.script(
        "long",
        vec![Scripted::WaitShutdown {
            started: started.clone(),
        }],
    );
    let shutdown = ShutdownSignal::new();
    let mut req = f.request(MemorySource::new(vec![
        item("first"),
        item("long"),
        item("never"),
    ]));
    req.strategy = Some(strategy.clone());
    req.shutdown = Some(shutdown.clone());
    let handle = tokio::spawn(orchestrate(req));
    assert!(started.wait_async(Duration::from_secs(5)).await);
    assert!(
        f.claims.load_claim("long").unwrap().is_some(),
        "lease held while in flight"
    );
    shutdown.trigger();
    let err = handle.await.unwrap().unwrap_err();
    let OrchestrateError::Interrupted { report } = err else {
        panic!("expected Interrupted, got {err}");
    };
    assert_eq!(
        ids(&report),
        ["first"],
        "the interrupted run is not recorded; later tasks never start"
    );
    assert!(
        f.claims.list_claims().unwrap().is_empty(),
        "every claim released"
    );
    assert_eq!(strategy.teardowns(), 2, "first + long torn down");
    let long = f
        .control
        .list_lifecycles(&LifecycleFilter::default().with_task_id("long"))
        .unwrap();
    assert_eq!(long[0].status, Status::Interrupted);
    assert!(
        f.control
            .list_lifecycles(&LifecycleFilter::default().with_task_id("never"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn dropping_the_orchestrate_future_releases_the_lease_and_tears_down() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let started = Flag::default();
    f.runner.script(
        "hang",
        vec![Scripted::Hang {
            started: started.clone(),
        }],
    );
    let mut req = f.request(MemorySource::new(vec![item("hang")]));
    req.strategy = Some(strategy.clone());
    let fut = orchestrate(req);
    let result = tokio::time::timeout(Duration::from_millis(300), fut).await;
    assert!(result.is_err(), "the future was cancelled by the timeout");
    assert!(started.is_set());
    assert!(
        f.claims.load_claim("hang").unwrap().is_none(),
        "lease released by the guard"
    );
    assert_eq!(strategy.teardowns(), 1);
}

#[tokio::test]
async fn claim_lost_mid_run_relinquishes_without_landing_or_killing_the_worker() {
    let f = Fixture::new();
    let strategy = f.strategy();
    let claims = f.claims.clone();
    let thief: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        // A peer steals the lease (its clock is far ahead); the next renew
        // observes the loss.
        claims
            .acquire_claim(
                "solo",
                "thief",
                Utc::now() + ChronoDuration::hours(1),
                3600.0,
                &BTreeSet::new(),
            )
            .unwrap()
            .expect("stolen");
    });
    f.runner.script(
        "solo",
        vec![Scripted::Hook {
            hook: thief,
            sleep_ms: 80,
        }],
    );
    let source = MemorySource::new(vec![item("solo"), item("peer-work")]);
    let mut req = f.request(source.clone());
    req.strategy = Some(strategy.clone());
    req.lease_seconds = 0.03;
    req.now = Some(Arc::new(Utc::now));
    let report = run(req).await;
    assert_eq!(
        ids(&report),
        ["peer-work"],
        "the relinquished run is not recorded; the worker keeps draining"
    );
    assert!(
        f.log
            .contains("solo: claim lost mid-run (ClaimLostError); a peer took over, re-evaluating")
    );
    assert!(
        strategy.submits().iter().all(|s| s.task_id != "solo"),
        "never landed"
    );
    assert!(
        source.reports().iter().all(|r| r.task_id != "solo"),
        "never reported"
    );
    assert_eq!(
        f.claims.load_claim("solo").unwrap().unwrap().worker_id,
        "thief",
        "stale release is a no-op"
    );
    assert_eq!(strategy.teardowns(), 2);
}

#[tokio::test]
async fn optimistic_concurrency_loss_is_relinquished() {
    let f = Fixture::new();
    let runner: Arc<dyn RunTask> = Arc::new(|req: RunTaskRequest| -> RunTaskFuture {
        Box::pin(async move {
            if req.task.id == "raced" {
                return Err(RunTaskError::Store(StoreError::optimistic_concurrency(
                    req.run_id(),
                    1,
                    2,
                )));
            }
            Ok(outcome_of(
                finalize(&req, Status::Done, "", Some(Outcome::Succeeded)),
                None,
            ))
        })
    });
    let mut req = f.request(MemorySource::new(vec![item("raced"), item("other")]));
    req.run_task = runner;
    let report = run(req).await;
    assert_eq!(ids(&report), ["other"]);
    assert!(
        f.log
            .contains("raced: claim lost mid-run (OptimisticConcurrencyError)")
    );
}

#[tokio::test]
async fn in_band_interrupt_is_contained_to_one_task() {
    let f = Fixture::new();
    f.runner.script("doomed", vec![Scripted::InBandInterrupt]);
    let report = run(f.request(MemorySource::new(vec![item("doomed"), item("survivor")]))).await;
    let by_task: HashMap<&str, &RunRecord> = report
        .runs
        .iter()
        .map(|r| (r.task_id.as_str(), r))
        .collect();
    assert_eq!(by_task["doomed"].status, Status::Interrupted);
    assert_eq!(by_task["doomed"].mode, RunMode::Fresh);
    assert_eq!(by_task["survivor"].status, Status::Done);
    assert!(f.log.contains("doomed: run "));
    assert!(
        f.log
            .contains("interrupted in-band (control command); continuing with remaining tasks")
    );
    assert!(f.claims.list_claims().unwrap().is_empty());
}

#[tokio::test]
async fn lease_stolen_between_heartbeat_ticks_is_never_landed_or_reported() {
    // The heartbeat interval (lease / 3 = 20 minutes) never elapses during
    // the run, so its `lost` flag cannot observe the steal: only a
    // synchronous ownership check before landing can.
    let f = Fixture::new();
    let strategy = f.strategy();
    let claims = f.claims.clone();
    let thief: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        claims
            .acquire_claim(
                "solo",
                "thief",
                Utc::now() + ChronoDuration::hours(2),
                3600.0,
                &BTreeSet::new(),
            )
            .unwrap()
            .expect("stolen");
    });
    f.runner.script(
        "solo",
        vec![Scripted::Hook {
            hook: thief,
            sleep_ms: 0,
        }],
    );
    let source = MemorySource::new(vec![item("solo"), item("peer-work")]);
    let mut req = f.request(source.clone());
    req.strategy = Some(strategy.clone());
    req.lease_seconds = 3600.0;
    req.now = Some(Arc::new(Utc::now));
    let report = run(req).await;
    assert!(
        strategy.submits().iter().all(|s| s.task_id != "solo"),
        "a run whose lease a peer now owns must never land"
    );
    assert!(
        source.reports().iter().all(|r| r.task_id != "solo"),
        "never reported"
    );
    assert_eq!(ids(&report), ["peer-work"]);
    assert!(
        f.log
            .contains("solo: claim lost mid-run (ClaimLostError); a peer took over, re-evaluating")
    );
    assert_eq!(
        f.claims.load_claim("solo").unwrap().unwrap().worker_id,
        "thief",
        "stale release is a no-op"
    );
}

/// A held-out source that, when consulted for `victim`, lets a peer steal
/// that task's lease (as a gate long enough to outlive the lease would),
/// then reports no held-out graders so the gate itself would land.
struct StealingHeldOutSource {
    claims: Arc<InMemoryClaimStore>,
    victim: &'static str,
    consulted: AtomicUsize,
}

impl HeldOutGraderSource for StealingHeldOutSource {
    fn graders_for(
        &self,
        task_id: &str,
    ) -> Result<Option<Vec<CommandGrader>>, crate::held_out_gate::HeldOutGraderError> {
        self.consulted.fetch_add(1, Ordering::SeqCst);
        if task_id == self.victim {
            self.claims
                .acquire_claim(
                    task_id,
                    "thief",
                    Utc::now() + ChronoDuration::hours(2),
                    3600.0,
                    &BTreeSet::new(),
                )
                .unwrap()
                .expect("stolen");
        }
        Ok(None)
    }
}

#[tokio::test]
async fn lease_stolen_during_the_held_out_gate_is_never_landed_or_reported() {
    // The run finishes with the lease held (the first ownership check
    // passes); the steal happens inside the held-out gate, so only the
    // re-confirm right before the irreversible land can observe it.
    let f = Fixture::new();
    let strategy = f.strategy();
    let held_out = Arc::new(StealingHeldOutSource {
        claims: f.claims.clone(),
        victim: "solo",
        consulted: AtomicUsize::new(0),
    });
    let source = MemorySource::new(vec![item("solo"), item("peer-work")]);
    let mut req = f.request(source.clone());
    req.strategy = Some(strategy.clone());
    req.held_out_source = Some(held_out.clone());
    req.lease_seconds = 3600.0;
    req.now = Some(Arc::new(Utc::now));
    let report = run(req).await;
    assert_eq!(
        held_out.consulted.load(Ordering::SeqCst),
        2,
        "both runs reached the gate"
    );
    assert_eq!(
        strategy
            .submits()
            .iter()
            .map(|s| s.task_id.as_str())
            .collect::<Vec<_>>(),
        ["peer-work"],
        "a run whose lease a peer took during the gate must never land"
    );
    assert!(
        source.reports().iter().all(|r| r.task_id != "solo"),
        "never reported"
    );
    assert_eq!(ids(&report), ["peer-work"]);
    assert!(
        f.log
            .contains("solo: claim lost mid-run (ClaimLostError); a peer took over, re-evaluating")
    );
    assert_eq!(
        f.claims.load_claim("solo").unwrap().unwrap().worker_id,
        "thief",
        "stale release is a no-op"
    );
    assert_eq!(
        strategy.teardowns(),
        2,
        "the relinquished sandbox is torn down"
    );
}

#[test]
fn heartbeat_confirm_renews_a_held_lease_and_reports_a_stolen_one() {
    let store: Arc<dyn ClaimStore> = Arc::new(InMemoryClaimStore::new());
    // Whole seconds: the store keeps microsecond precision.
    let start = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    let claim = store
        .acquire_claim("t", "w", start, 10.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let heartbeat = ClaimHeartbeat::start(
        store.clone(),
        claim.clone(),
        10.0,
        3600.0,
        Arc::new(move || start + ChronoDuration::seconds(5)),
    )
    .unwrap();
    assert!(heartbeat.confirm().unwrap(), "held lease confirms");
    let renewed = store.load_claim("t").unwrap().unwrap();
    assert_eq!(renewed.version, claim.version + 1);
    assert_eq!(
        renewed.lease_expires_at,
        start + ChronoDuration::seconds(15),
        "confirm extends the lease"
    );
    assert_eq!(heartbeat.latest(), renewed);

    store
        .acquire_claim(
            "t",
            "w2",
            start + ChronoDuration::seconds(60),
            10.0,
            &BTreeSet::new(),
        )
        .unwrap()
        .expect("stolen after lapse");
    assert!(
        !heartbeat.confirm().unwrap(),
        "stolen lease does not confirm"
    );
    assert!(heartbeat.lost());
    heartbeat.stop();
}

#[tokio::test]
async fn heartbeat_renews_the_lease_and_signals_a_stolen_lease() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ClaimStore> =
        Arc::new(SqliteClaimStore::open(dir.path().join("c.sqlite")).unwrap());
    let start = Utc::now();
    let claim = store
        .acquire_claim("t", "w", start, 10.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let heartbeat =
        ClaimHeartbeat::start(store.clone(), claim.clone(), 10.0, 0.02, Arc::new(Utc::now))
            .unwrap();
    std::thread::sleep(Duration::from_millis(120));
    assert!(!heartbeat.lost());
    let latest = heartbeat.stop();
    assert!(latest.version > claim.version);
    assert!(store.load_claim("t").unwrap().unwrap().version >= 2);

    // A peer steals the lapsed lease: renewal against the stale token must
    // flag the loss.
    let claim = store.load_claim("t").unwrap().unwrap();
    let stolen = store
        .acquire_claim(
            "t",
            "w2",
            start + ChronoDuration::seconds(60),
            10.0,
            &BTreeSet::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(stolen.worker_id, "w2");
    let heartbeat = ClaimHeartbeat::start(
        store.clone(),
        claim,
        10.0,
        0.02,
        Arc::new(move || start + ChronoDuration::seconds(61)),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !heartbeat.lost() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(heartbeat.lost());
    heartbeat.stop();
}

/// A clock that reads `DateTime::MAX_UTC` for its first `failing` calls (so
/// the store refuses the renewal with a non-loss `LeaseOutOfRange` error, a
/// real store-side failure that is not `ClaimLost`) and `then` afterwards.
fn clock_failing_renewals_first(
    failing: usize,
    then: chrono::DateTime<Utc>,
) -> (flywheel_core::invoker_client::Clock, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    let clock: flywheel_core::invoker_client::Clock = Arc::new(move || {
        if counter.fetch_add(1, Ordering::SeqCst) < failing {
            chrono::DateTime::<Utc>::MAX_UTC
        } else {
            then
        }
    });
    (clock, calls)
}

#[test]
fn heartbeat_retries_a_non_loss_renew_error_on_the_next_tick() {
    let store: Arc<dyn ClaimStore> = Arc::new(InMemoryClaimStore::new());
    let start = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    let claim = store
        .acquire_claim("t", "w", start, 10.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let (clock, calls) = clock_failing_renewals_first(3, start + ChronoDuration::seconds(5));
    let heartbeat =
        ClaimHeartbeat::start(store.clone(), claim.clone(), 10.0, 0.005, clock).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while store.load_claim("t").unwrap().unwrap().version == claim.version
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        calls.load(Ordering::SeqCst) > 3,
        "renewal kept ticking past the failed attempts"
    );
    assert!(
        !heartbeat.lost(),
        "a renew error that is not ClaimLost must not read as a stolen lease"
    );
    let latest = heartbeat.stop();
    let stored = store.load_claim("t").unwrap().unwrap();
    assert!(
        stored.version > claim.version,
        "renewal resumed once the store accepted it"
    );
    assert_eq!(stored.worker_id, "w");
    assert_eq!(
        stored.lease_expires_at,
        start + ChronoDuration::seconds(15),
        "the resumed renewal extends the lease from the recovered clock"
    );
    assert_eq!(latest, stored, "stop hands back the renewed token");
}

#[test]
fn heartbeat_confirm_surfaces_a_non_loss_renew_error_without_flagging_loss() {
    let store: Arc<dyn ClaimStore> = Arc::new(InMemoryClaimStore::new());
    let start = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    let claim = store
        .acquire_claim("t", "w", start, 10.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    // The timer never fires during the test: only `confirm` renews.
    let (clock, _) = clock_failing_renewals_first(1, start + ChronoDuration::seconds(5));
    let heartbeat =
        ClaimHeartbeat::start(store.clone(), claim.clone(), 10.0, 3600.0, clock).unwrap();
    let err = heartbeat
        .confirm()
        .expect_err("ownership is unproven either way: an error, not a verdict");
    assert!(
        matches!(err, crate::claims::ClaimStoreError::LeaseOutOfRange { .. }),
        "the store's error is propagated unchanged, got {err:?}"
    );
    assert!(
        !heartbeat.lost(),
        "an unproven renewal is not a stolen lease"
    );
    assert_eq!(
        store.load_claim("t").unwrap().unwrap(),
        claim,
        "a refused renewal writes nothing"
    );
    assert_eq!(heartbeat.latest(), claim, "the held token is unchanged");

    // The next confirm, once the store accepts the renewal, proves ownership.
    assert!(heartbeat.confirm().unwrap());
    assert_eq!(heartbeat.latest().version, claim.version + 1);
    heartbeat.stop();
}

#[test]
fn heartbeat_debug_names_the_task_and_loss_state() {
    let store: Arc<dyn ClaimStore> = Arc::new(InMemoryClaimStore::new());
    let start = Utc.timestamp_opt(1_800_000_000, 0).unwrap();
    let claim = store
        .acquire_claim("task-7", "w", start, 10.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let heartbeat =
        ClaimHeartbeat::start(store, claim, 10.0, 3600.0, Arc::new(move || start)).unwrap();
    let rendered = format!("{heartbeat:?}");
    assert_eq!(
        rendered,
        "ClaimHeartbeat { task_id: Some(\"task-7\"), lost: false, interval: 3600s }"
    );
    heartbeat.stop();
}

// --- steering reconciler and lease sweep -----------------------------------------

#[test]
fn reconcile_live_runs_interrupts_vanished_runs_once_and_leaves_parked_gates() {
    let f = Fixture::new();
    f.seed("gone", "run-gone", Status::Running, "");
    f.seed("listed", "run-listed", Status::Running, "");
    f.seed("parked", "run-parked", Status::AwaitingApproval, "");
    let wanted = BTreeSet::from(["listed".to_owned()]);
    let mut signaled = HashSet::new();
    let newly =
        reconcile_live_runs(f.control.as_ref(), &wanted, &mut signaled, t0(), None).unwrap();
    assert_eq!(newly, ["run-gone"]);
    let again =
        reconcile_live_runs(f.control.as_ref(), &wanted, &mut signaled, t0(), None).unwrap();
    assert!(again.is_empty(), "signaled at most once per session");
    let cmds = f.control.claim_commands("run-gone", t0()).unwrap();
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].kind, "interrupt");
    assert_eq!(cmds[0].payload["origin"], "source-reconciler");
    assert!(
        f.control
            .claim_commands("run-listed", t0())
            .unwrap()
            .is_empty()
    );
    assert!(
        f.control
            .claim_commands("run-parked", t0())
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconciler_interrupts_a_vanished_item_end_to_end() {
    let f = Fixture::new();
    f.runner.script("vanishing", vec![Scripted::PollInterrupt]);
    let source = MemorySource::new(vec![item("vanishing"), item("survivor")]);
    let src = source.clone();
    *source.on_list.lock().unwrap() = Some(Box::new(move |call| {
        if call == 1 {
            // Pulled from the source the moment the loop first lists it;
            // the reconciler's later listings no longer see it.
            let items = src.items.lock().unwrap().clone();
            if items.iter().any(|i| i.task.id == "vanishing") {
                // Keep it for this first listing; drop it afterwards.
            }
        }
    }));
    let mut req = f.request(source.clone());
    req.reconcile_seconds = Some(0.01);
    req.now = Some(Arc::new(Utc::now));
    let remover = source.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        remover.remove("vanishing");
    });
    let report = run(req).await;
    handle.await.unwrap();
    let by_task: HashMap<&str, &RunRecord> = report
        .runs
        .iter()
        .map(|r| (r.task_id.as_str(), r))
        .collect();
    assert_eq!(by_task["vanishing"].status, Status::Interrupted);
    assert_eq!(by_task["survivor"].status, Status::Done);
    assert!(f.log.contains("steering: run "));
    assert!(
        f.log
            .contains("'s item vanished from the work source; interrupt enqueued")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_listing_whose_every_thread_fails_to_parse_never_interrupts_a_live_run() {
    use crate::github::GhRunner;
    use crate::github::test_support::{FakeGh, command_grader};
    use crate::github_review::{GithubReviewWorkSource, review_item_id};

    let f = Fixture::new();
    // A review-sourced task is mid-run when GitHub changes the GraphQL
    // `comments` shape: the thread is still open and still listed, but its
    // node no longer compiles.
    let task_id = review_item_id("RT_live");
    f.seed(&task_id, "run-review", Status::Running, "");
    let listing = serde_json::json!({
        "data": {"repository": {"pullRequests": {
            "nodes": [{
                "number": 7,
                "reviewThreads": {
                    "nodes": [{
                        "id": "RT_live",
                        "isResolved": false,
                        "isOutdated": false,
                        "comments": "not-an-object",
                    }],
                    "pageInfo": {"hasNextPage": false},
                },
            }],
            "pageInfo": {"hasNextPage": false},
        }}}
    });
    let gh = FakeGh::new(listing.to_string());
    let source: Arc<dyn WorkSource> = Arc::new(
        GithubReviewWorkSource::new("octo/widgets")
            .unwrap()
            .with_default_graders(vec![command_grader("cargo test")])
            .with_runner(gh.clone() as Arc<dyn GhRunner>),
    );
    let control: Arc<dyn HarnessStore> = f.control.clone();
    let reconciler = tokio::spawn(sweep::source_reconcile_loop(
        source,
        control,
        0.01,
        fixed(t0()),
        Some(f.log.sink()),
        None,
    ));
    // Wait until the reconciler has observed the broken listing a few times.
    while gh.calls.lock().unwrap().len() < 3 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    reconciler.abort();
    let _ = reconciler.await;
    assert!(
        f.control
            .claim_commands("run-review", t0())
            .unwrap()
            .is_empty(),
        "a parse break must read as 'could not observe', not 'all work vanished'"
    );
    assert!(f.log.contains("steering: work-source listing failed"));
    assert!(f.log.contains("review thread node \"RT_live\" on PR #7"));
    assert!(!f.log.contains("interrupt enqueued"));
}

#[test]
fn sweep_finalizes_claimable_strands_and_reaps_orphans_but_never_a_live_claim() {
    let f = Fixture::new();
    let now = t0() + ChronoDuration::seconds(1000);
    let clock = fixed(now);
    // A dead worker's strand with a lapsed lease.
    f.seed("dead", "run-dead", Status::Running, "");
    f.claims
        .acquire_claim("dead", "w-dead", t0(), 10.0, &BTreeSet::new())
        .unwrap();
    // An orphan lapsed lease with no lifecycle behind it.
    f.claims
        .acquire_claim("orphan", "w-dead", t0(), 10.0, &BTreeSet::new())
        .unwrap();
    // A live peer's run.
    f.seed("live", "run-live", Status::Validating, "");
    f.claims
        .acquire_claim("live", "w-live", now, 3600.0, &BTreeSet::new())
        .unwrap();
    let before = f.lifecycle("run-live");
    let control: Arc<dyn HarnessStore> = f.control.clone();
    let (recovered, released) = sweep_expired_leases(
        &control,
        f.claims.as_ref(),
        "sweeper",
        60.0,
        0.0,
        &clock,
        None,
        None,
    )
    .unwrap();
    assert_eq!(recovered, ["run-dead"]);
    assert_eq!(released, ["orphan"]);
    assert_eq!(f.lifecycle("run-dead").status, Status::Interrupted);
    assert_eq!(f.lifecycle("run-live"), before);
    assert_eq!(
        f.claims.load_claim("live").unwrap().unwrap().worker_id,
        "w-live"
    );
    assert!(f.claims.load_claim("dead").unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn in_loop_lease_sweep_finalizes_a_strand_mid_drive() {
    let f = Fixture::new();
    let control = f.control.clone();
    let claims = f.claims.clone();
    let strand: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        // A peer dies mid-run while this worker drives "long": its lifecycle
        // is stranded RUNNING behind a lease that lapsed long ago.
        let mut lc = Lifecycle::new("strand").with_run_id("run-strand");
        walk(
            &mut lc,
            &[(Status::Ready, ""), (Status::Running, "")],
            Utc::now(),
        );
        control.create_lifecycle(&lc).unwrap();
        claims
            .acquire_claim(
                "strand",
                "w-dead",
                Utc::now() - ChronoDuration::hours(2),
                10.0,
                &BTreeSet::new(),
            )
            .unwrap();
    });
    f.runner.script(
        "long",
        vec![Scripted::Hook {
            hook: strand,
            sleep_ms: 150,
        }],
    );
    let source = MemorySource::new(vec![item("long"), item("strand")]);
    let mut req = f.request(source);
    req.sweep_seconds = Some(0.01);
    req.now = Some(Arc::new(Utc::now));
    let report = run(req).await;
    assert!(
        f.log
            .contains("lease-sweep: finalized stranded run run-strand; its task is eligible again")
    );
    let strand_run = report
        .runs
        .iter()
        .find(|r| r.task_id == "strand")
        .expect("strand driven");
    assert_eq!(strand_run.mode, RunMode::Resume);
    assert_eq!(strand_run.run_id, "run-strand");
    assert_eq!(f.lifecycle("run-strand").status, Status::Done);
}

#[test]
fn sync_work_source_marks_nothing_disappeared_on_a_failed_listing() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("a").with_prerequisites(["b"]), item("b")]);
    let ok = sync_work_source(source.as_ref(), f.claims.as_ref(), t0()).unwrap();
    assert_eq!(ok.status, "ok");
    assert_eq!(ok.observed_count, 2);
    assert_eq!(f.claims.load_work_item_dependencies("a").unwrap(), ["b"]);
    source.remove("b");
    source.fail_list.store(true, Ordering::SeqCst);
    let failed = sync_work_source(
        source.as_ref(),
        f.claims.as_ref(),
        t0() + ChronoDuration::seconds(1),
    )
    .unwrap();
    assert_eq!(failed.status, "error");
    assert!(
        failed
            .error
            .as_deref()
            .unwrap()
            .contains("tracker unavailable")
    );
    assert!(
        f.claims
            .load_work_item("b")
            .unwrap()
            .unwrap()
            .disappeared_at
            .is_none()
    );
    source.fail_list.store(false, Ordering::SeqCst);
    sync_work_source(
        source.as_ref(),
        f.claims.as_ref(),
        t0() + ChronoDuration::seconds(2),
    )
    .unwrap();
    assert!(
        f.claims
            .load_work_item("b")
            .unwrap()
            .unwrap()
            .disappeared_at
            .is_some()
    );
}

// --- re-drivers (unit) --------------------------------------------------------------

#[test]
fn no_progress_redriver_is_bounded_resets_on_progress_and_queues_once() {
    let f = Fixture::new();
    let clock = fixed(t0());
    let log = f.log.sink();
    let idle = |unit: &str| NoProgressObservation::new(unit, false);
    let busy = |unit: &str| NoProgressObservation::new(unit, true);
    let out = redrive_no_progress(
        f.claims.as_ref(),
        &[idle("phase-1"), idle("phase-2")],
        3,
        &clock,
        Some(&log),
    )
    .unwrap();
    assert!(
        out.iter()
            .all(|o| o.result == NoProgressResult::Waiting && o.cycles == 1)
    );
    // Progress resets phase-2's streak with a delimiter; phase-1 keeps counting.
    let out = redrive_no_progress(
        f.claims.as_ref(),
        &[idle("phase-1"), busy("phase-2")],
        3,
        &clock,
        None,
    )
    .unwrap();
    assert_eq!(out[0].cycles, 2);
    assert_eq!(
        (out[1].result, out[1].cycles),
        (NoProgressResult::Progressed, 0)
    );
    assert_eq!(no_progress_streak(f.claims.as_ref(), "phase-2").unwrap(), 0);
    // A perpetually progressing unit never grows the ledger.
    redrive_no_progress(f.claims.as_ref(), &[busy("phase-2")], 3, &clock, None).unwrap();
    assert_eq!(
        f.claims.list_subject_stop_events("phase-2").unwrap().len(),
        2
    );
    // phase-1 hits the bound: backed off and queued exactly once.
    let out =
        redrive_no_progress(f.claims.as_ref(), &[idle("phase-1")], 3, &clock, Some(&log)).unwrap();
    assert_eq!(
        (out[0].result, out[0].cycles),
        (NoProgressResult::Queued, 3)
    );
    assert!(
        f.log
            .contains("phase-1: no progress for 3 consecutive cycle(s); backed off")
    );
    for _ in 0..3 {
        let out =
            redrive_no_progress(f.claims.as_ref(), &[idle("phase-1")], 3, &clock, None).unwrap();
        assert_eq!(out[0].result, NoProgressResult::Queued);
    }
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].reason.as_str(), queue[0].task_id.as_str()),
        ("no-progress", "phase-1")
    );
    assert_eq!(
        no_progress_streak(f.claims.as_ref(), "phase-1").unwrap(),
        3,
        "no witness past the bound"
    );
    assert_eq!(DEFAULT_NO_PROGRESS_BOUND, 3);
}

#[test]
fn missing_prerequisite_redriver_bounds_each_edge_independently() {
    let f = Fixture::new();
    let clock = fixed(t0());
    let issue = |m: &str| GraphValidationIssue {
        referencing_id: "dep".into(),
        missing_id: m.into(),
    };
    for _ in 0..2 {
        let out = redrive_missing_prerequisites(
            f.claims.as_ref(),
            &[issue("x"), issue("y")],
            3,
            &clock,
            None,
        )
        .unwrap();
        assert!(out.iter().all(|o| o.result == PrereqRedriveResult::Waiting));
    }
    let out =
        redrive_missing_prerequisites(f.claims.as_ref(), &[issue("x")], 3, &clock, None).unwrap();
    assert_eq!(
        (out[0].result, out[0].cycles),
        (PrereqRedriveResult::Queued, 3)
    );
    assert_eq!(f.claims.list_human_review_queue().unwrap().len(), 1);
    // "x" is terminal (no further witness, no re-queue); "y" reaches its own
    // third witness on this pass and is routed independently.
    let out = redrive_missing_prerequisites(
        f.claims.as_ref(),
        &[issue("x"), issue("y")],
        3,
        &clock,
        None,
    )
    .unwrap();
    assert_eq!(
        (out[0].result, out[0].cycles),
        (PrereqRedriveResult::Queued, 3)
    );
    assert_eq!(
        (out[1].result, out[1].cycles),
        (PrereqRedriveResult::Queued, 3)
    );
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 2);
    assert!(queue[0].detail.contains("\"x\""));
    assert!(queue[1].detail.contains("\"y\""));
    let witnesses = f
        .claims
        .list_subject_stop_events("dep")
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == STOP_DANGLING_PREREQUISITE_STR)
        .count();
    assert_eq!(witnesses, 6, "three per edge, none past the routing");
}

#[tokio::test]
async fn retry_escalation_escalates_once_then_queues() {
    let f = Fixture::new();
    let clock = fixed(t0());
    let mut lc = Lifecycle::new("hard").with_run_id("run-1");
    walk(
        &mut lc,
        &[
            (Status::Ready, ""),
            (Status::Running, ""),
            (Status::Validating, ""),
            (Status::FailedValidation, "red"),
            (Status::Failed, "red"),
        ],
        t0(),
    );
    lc.retries = 1;
    f.control.create_lifecycle(&lc).unwrap();
    let mut attempt = Attempt::new(1, t0(), "run-1");
    attempt.outcome = Some(Outcome::ValidationFailed);
    attempt.ended_at = Some(t0());
    f.control.save_attempt("run-1", &attempt, None).unwrap();
    assert!(is_retry_exhausted(&f.lifecycle("run-1"), 1));
    assert!(!is_retry_exhausted(&f.lifecycle("run-1"), 2));

    let driven = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen = driven.clone();
    let drive: EscalationDriver = Arc::new(move |req, model| {
        seen.lock().unwrap().push((req.task_id.clone(), model));
        Box::pin(async { Some("run-escalated".to_owned()) })
    });
    let request = EscalationRequest {
        task_id: "hard".into(),
        task: task("hard"),
        run_id: "run-1".into(),
    };
    let ctx = EscalationContext {
        control: f.control.as_ref(),
        claims: f.claims.as_ref(),
        worker_id: "worker-a",
        drive: &drive,
        escalation_model: Some("opus".into()),
        max_retries: 1,
        bound: DEFAULT_ESCALATION_BOUND,
        lease_seconds: 60.0,
        steal_grace_seconds: 0.0,
        now: &clock,
        log: None,
    };
    let out = redrive_exhausted_retries(&ctx, std::slice::from_ref(&request))
        .await
        .unwrap();
    assert_eq!(out[0].result, EscalationResult::Escalated);
    assert_eq!(out[0].escalated_run_id, "run-escalated");
    assert_eq!(out[0].escalations, 1);
    assert_eq!(
        driven.lock().unwrap()[0],
        ("hard".to_owned(), Some("opus".to_owned()))
    );
    assert!(f.claims.load_claim("hard").unwrap().is_none());
    // The escalated run also exhausts: routed to the queue, never re-escalated.
    let out = redrive_exhausted_retries(&ctx, std::slice::from_ref(&request))
        .await
        .unwrap();
    assert_eq!(out[0].result, EscalationResult::Queued);
    let out = redrive_exhausted_retries(&ctx, &[request]).await.unwrap();
    assert_eq!(out[0].result, EscalationResult::Queued);
    assert_eq!(driven.lock().unwrap().len(), 1);
    let queue = f.claims.list_human_review_queue().unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].reason, "retries-exhausted-after-escalation");
}

#[test]
fn human_gate_redriver_classifies_and_queues_each_stop_once() {
    let f = Fixture::new();
    let clock = fixed(t0());
    f.seed("gate", "run-gate", Status::AwaitingApproval, "");
    let seed_failed = |task: &str, run: &str, error: &str| {
        f.seed(task, run, Status::Failed, error);
        let mut attempt = Attempt::new(1, t0(), run);
        attempt.outcome = Some(Outcome::AgentError);
        attempt.error = error.to_owned();
        attempt.ended_at = Some(t0());
        f.control.save_attempt(run, &attempt, None).unwrap();
    };
    seed_failed("aborted", "run-abort", "agent gave up");
    seed_failed("pricey", "run-budget", "budget ceiling breached: cost");
    f.seed("exhausted", "run-exh", Status::Failed, "red");
    let mut attempt = Attempt::new(1, t0(), "run-exh");
    attempt.outcome = Some(Outcome::ValidationFailed);
    f.control.save_attempt("run-exh", &attempt, None).unwrap();
    let req = |task: &str, run: &str| HumanGateRequest {
        task_id: task.into(),
        run_id: run.into(),
    };
    let requests = [
        req("gate", "run-gate"),
        req("aborted", "run-abort"),
        req("pricey", "run-budget"),
        req("exhausted", "run-exh"),
    ];
    let mut routed = BTreeSet::new();
    let out = redrive_human_gates(
        f.control.as_ref(),
        f.claims.as_ref(),
        &requests,
        &clock,
        None,
        &mut routed,
    )
    .unwrap();
    let reasons: Vec<(HumanGateResult, &str)> =
        out.iter().map(|o| (o.result, o.reason.as_str())).collect();
    assert_eq!(
        reasons,
        [
            (HumanGateResult::Queued, "awaiting-approval"),
            (HumanGateResult::Queued, "abort"),
            (HumanGateResult::Queued, "budget-ceiling"),
            (HumanGateResult::Skipped, ""),
        ]
    );
    let out = redrive_human_gates(
        f.control.as_ref(),
        f.claims.as_ref(),
        &requests,
        &clock,
        None,
        &mut BTreeSet::new(),
    )
    .unwrap();
    assert!(
        out[..3]
            .iter()
            .all(|o| o.result == HumanGateResult::AlreadyQueued)
    );
    assert_eq!(f.claims.list_human_review_queue().unwrap().len(), 3);
    assert_eq!(
        f.lifecycle("run-gate").status,
        Status::AwaitingApproval,
        "never resolved"
    );
}

// --- workflow shims --------------------------------------------------------------

#[test]
fn latest_lifecycle_row_and_stranded_run_ids() {
    let f = Fixture::new();
    assert!(
        latest_lifecycle_row(f.control.as_ref(), "none")
            .unwrap()
            .is_none()
    );
    f.seed("t", "run-old", Status::Running, "");
    f.seed("t", "run-new", Status::Validating, "");
    f.seed("u", "run-u", Status::Done, "");
    let latest = latest_lifecycle_row(f.control.as_ref(), "t")
        .unwrap()
        .unwrap();
    assert_eq!(latest.run_id, "run-new");
    assert_eq!(latest.status, Status::Validating);
    assert_eq!(
        stranded_run_ids(f.control.as_ref(), None).unwrap(),
        ["run-old", "run-new"]
    );
    assert_eq!(
        stranded_run_ids(f.control.as_ref(), Some("u")).unwrap(),
        Vec::<String>::new()
    );
    assert_eq!((DEFAULT_MAX_TURNS, DEFAULT_MAX_RETRIES), (500, 1));
}

#[test]
fn primitives_decompose_fast_defaults_and_policy_overrides() {
    let environ = BTreeMap::from([
        ("HOME".to_owned(), "/h".to_owned()),
        ("TOKEN".to_owned(), "s3".to_owned()),
    ]);
    let fast = sandbox_agent_primitives(None, &environ);
    assert!(fast.agent_env.is_empty());
    assert!(fast.grader_env.is_none());
    assert_eq!(
        fast.permission_mode,
        SandboxPolicy_default_permission_mode()
    );
    let limits = sandbox_limit_primitives(None);
    assert_eq!(limits, SandboxLimitPrimitives::default());
    assert_eq!(checkpoint_nudge_seconds(None), 300.0);
    let config = harness_config_from_policy(None, 2, None);
    assert_eq!(config.max_retries, 2);
    assert_eq!(config.rubric_judge_max_turns, 32);

    let mut policy = WorkPolicy {
        worker_checkpoint_nudge_seconds: 0.0,
        agent_id: Some("codex".into()),
        ..WorkPolicy::default()
    };
    policy.sandbox.env.passthrough = vec!["TOKEN".into(), "ABSENT".into()];
    policy.sandbox.env.set_values = BTreeMap::from([("TOKEN".to_owned(), "override".to_owned())]);
    policy.sandbox.limits.max_cost_usd = 1.5;
    policy.sandbox.limits.max_tokens = 42;
    policy.sandbox.limits.rubric_judge_max_turns = Some(8);
    let agent = sandbox_agent_primitives(Some(&policy), &environ);
    assert_eq!(
        agent.agent_env,
        BTreeMap::from([("TOKEN".to_owned(), "override".to_owned())])
    );
    let grader_env = agent.grader_env.clone().unwrap();
    assert_eq!(grader_env["TOKEN"], "override");
    assert_eq!(grader_env["HOME"], "/h");
    assert_eq!(agent.agent_id.as_deref(), Some("codex"));
    let config = harness_config_from_policy(Some(&policy), 1, agent.grader_env);
    assert_eq!(config.max_cost_usd, 1.5);
    assert_eq!(config.max_tokens, 42);
    assert_eq!(config.rubric_judge_max_turns, 8);
    assert_eq!(config.checkpoint_nudge_seconds, 0.0);
    assert_eq!(config.agent_id, "codex");
    assert_eq!(
        attempt_budget_primitives(Some(&policy)).rubric_judge_max_turns,
        Some(8)
    );
}

#[allow(non_snake_case)]
fn SandboxPolicy_default_permission_mode() -> String {
    crate::policy::SandboxPolicy::default().permission_mode
}

fn git(root: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

#[test]
fn reachability_hold_withholds_a_cross_phase_dependent_until_the_phase_merges() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("base.txt"), "base").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "base"]);
    // No phase branches: a total no-op.
    let mut a = TaskStatusRow::fresh("a");
    a.task_file = Some(root.join("tasks/active/02-b/a.json"));
    a.state = TaskState::Done;
    let mut c = TaskStatusRow::fresh("c");
    c.task_file = Some(root.join("tasks/active/03-c/c.json"));
    c.prerequisites = vec!["a".into()];
    let rows = vec![a, c];
    assert!(reachability_held_prerequisites(&rows, Some(root), Some("HEAD")).is_empty());
    // Phase 02-b landed its work on an unmerged integration branch.
    git(root, &["checkout", "-q", "-b", "flywheel/phase/02-b"]);
    std::fs::write(root.join("a.txt"), "a").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "a"]);
    git(root, &["checkout", "-q", "main"]);
    let holds = reachability_held_prerequisites(&rows, Some(root), Some("HEAD"));
    assert_eq!(holds.len(), 1);
    assert_eq!(holds["c"].blocking_phase, "02-b");
    assert_eq!(holds["c"].held_by, ["a"]);
    assert!(reachability_held_prerequisites(&rows, None, Some("HEAD")).is_empty());
    // The phase merges: the hold clears with no operator action.
    git(root, &["merge", "-q", "flywheel/phase/02-b"]);
    assert!(reachability_held_prerequisites(&rows, Some(root), Some("HEAD")).is_empty());
}

#[test]
fn run_task_error_classifies_optimistic_concurrency() {
    let occ = RunTaskError::Store(StoreError::optimistic_concurrency("r", 1, 2));
    assert!(occ.is_optimistic_concurrency());
    assert!(!RunTaskError::Interrupted.is_optimistic_concurrency());
    assert!(!RunTaskError::Other("x".into()).is_optimistic_concurrency());
    assert!(matches!(
        RunTaskError::from(flywheel_core::harness::HarnessError::Interrupted),
        RunTaskError::Interrupted
    ));
}

#[test]
fn default_constants_are_pinned() {
    assert_eq!(DEFAULT_LEASE_SECONDS, 300.0);
    assert_eq!(DEFAULT_RECONCILE_SECONDS, 15.0);
    assert_eq!(DEFAULT_SWEEP_SECONDS, 15.0);
    assert_eq!(DEFAULT_LANDING_REDRIVE_BOUND, 3);
    assert_eq!(DEFAULT_ESCALATION_BOUND, 1);
    assert_eq!(DEFAULT_PREREQ_REDRIVE_BOUND, 3);
    assert_eq!(DEFAULT_SESSION_PAUSE_CEILING_SECONDS, 21600.0);
    assert_eq!(DEFAULT_WORKER_CONCURRENCY, 1);
    assert_eq!(APPROVAL_SWEEP_MARK_TTL_SECONDS, 30.0);
    assert_eq!(STRANDED_STATUSES, [Status::Running, Status::Validating]);
    assert_eq!(RunMode::Resume.to_string(), "resume");
    assert_eq!(RedriveResult::InProgress.as_str(), "in-progress");
}

#[tokio::test]
async fn lease_past_the_timestamp_range_is_a_config_error_not_a_panic() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("solo")]);
    let mut req = f.request(source);
    req.lease_seconds = 1e30;
    let Err(err) = orchestrate(req).await else {
        panic!("a lease past the timestamp range must be refused");
    };
    assert!(
        matches!(&err, OrchestrateError::Config(msg) if msg.contains("lease_seconds")),
        "{err}"
    );
    assert!(f.claims.load_claim("solo").unwrap().is_none());
}

// --- scoped sessions (`fw worker --task`) ------------------------------------------

fn scope_request(tasks: &[&str], with_prerequisites: bool) -> ScopeRequest {
    ScopeRequest {
        tasks: tasks.iter().map(|t| (*t).to_owned()).collect(),
        with_prerequisites,
        worker_capabilities: BTreeSet::new(),
    }
}

fn lifecycles_of(f: &Fixture, task_id: &str) -> Vec<Lifecycle> {
    f.control
        .list_lifecycles(&LifecycleFilter::default().with_task_id(task_id))
        .unwrap()
}

#[tokio::test]
async fn a_scoped_session_runs_only_its_members_and_touches_nothing_else() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![item("first"), item("second"), item("third")]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["second"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert_eq!(plan.named, ["second"]);
    assert!(plan.added.is_empty());
    let mut req = f.request(source.clone());
    req.scope = Some(plan.scope(t0()));
    let report = run(req).await;
    assert_eq!(ids(&report), ["second"]);
    assert!(lifecycles_of(&f, "first").is_empty());
    assert!(lifecycles_of(&f, "third").is_empty());
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert!(verdict.settled() && verdict.all_verified());
    assert_eq!(verdict.summary(), "scope: 1/1 verified -- second verified");
}

#[tokio::test]
async fn unmet_prerequisites_refuse_unless_pulled_in_and_then_run_first() {
    let f = Fixture::new();
    let source = MemorySource::new(vec![
        item("grand"),
        item("parent").with_prerequisites(["grand"]),
        item("child").with_prerequisites(["parent"]),
        item("bystander"),
    ]);
    let err = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["child"], false),
        &ScopeEnv::default(),
    )
    .unwrap_err();
    assert!(matches!(&err, ScopeError::UnmetPrerequisites(u) if u.len() == 1));
    assert_eq!(
        err.to_string(),
        "task child waits on unmet prerequisite parent (pending)"
    );
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["child"], true),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert_eq!(plan.named, ["child"]);
    assert_eq!(plan.added, ["grand", "parent"]);
    let mut req = f.request(source.clone());
    req.scope = Some(plan.scope(t0()));
    assert_eq!(ids(&run(req).await), ["grand", "parent", "child"]);
    assert!(lifecycles_of(&f, "bystander").is_empty());
    // Once the prerequisites are done, the plain form is accepted.
    let plain = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["child"], false),
        &ScopeEnv::default(),
    );
    assert!(plain.is_ok());
}

#[tokio::test]
async fn unknown_and_unrunnable_tasks_are_refused_by_name() {
    let f = Fixture::new();
    let mut gpu = item("gpu");
    gpu.required_capabilities = BTreeSet::from(["gpu".to_owned()]);
    let source = MemorySource::new(vec![
        item("known"),
        gpu,
        item("orphan").with_prerequisites(["ghost"]),
    ]);
    let err = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["known", "nope"], false),
        &ScopeEnv::default(),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "unknown task nope: the work source does not list it and the store never finished it"
    );
    let err = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["gpu"], false),
        &ScopeEnv::default(),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("task gpu cannot run here: it requires capabilities this worker lacks (gpu"),
        "{err}"
    );
    // A prerequisite no source lists cannot be pulled in either.
    let err = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["orphan"], true),
        &ScopeEnv::default(),
    )
    .unwrap_err();
    assert_eq!(
        err.to_string(),
        "task orphan waits on unmet prerequisite ghost (unlisted)"
    );
    assert!(matches!(
        plan_scope(
            source.as_ref(),
            f.control.as_ref(),
            &scope_request(&[], false),
            &ScopeEnv::default()
        ),
        Err(ScopeError::Empty)
    ));
    // An archived (store-done, unlisted) task is a valid, already-verified member.
    f.seed("archived", "run-archived", Status::Done, "");
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["archived"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert!(verdict.all_verified());
}

#[tokio::test]
async fn a_scoped_session_never_steals_a_peer_claim() {
    let f = Fixture::new();
    f.claims
        .acquire_claim("held", "other-worker", t0(), 3600.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let source = MemorySource::new(vec![item("held"), item("free")]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["held"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    let mut req = f.request(source.clone());
    req.scope = Some(plan.scope(t0()));
    let report = run(req).await;
    assert!(report.runs.is_empty(), "{:?}", ids(&report));
    assert_eq!(
        f.claims.load_claim("held").unwrap().unwrap().worker_id,
        "other-worker"
    );
    assert!(lifecycles_of(&f, "free").is_empty());
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert!(!verdict.settled());
    assert_eq!(verdict.summary(), "scope: 0/1 verified -- held pending");
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &env,
    )
    .unwrap();
    assert_eq!(
        verdict.summary(),
        "scope: 0/1 verified -- held pending (claimed by other-worker)"
    );
}

#[tokio::test]
async fn a_member_failed_before_the_scope_reruns_and_one_failed_under_it_does_not() {
    let f = Fixture::new();
    // Failed an hour before the scope began: the scope re-runs it.
    let mut old = Lifecycle::new("flaky").with_run_id("run-old");
    let path = path_to(Status::Failed, "earlier failure");
    let owned: Vec<(Status, &str)> = path.iter().map(|(s, e)| (*s, e.as_str())).collect();
    walk(&mut old, &owned, t0() - ChronoDuration::hours(1));
    f.control.create_lifecycle(&old).unwrap();
    f.runner.script("flaky", vec![failed("still broken")]);
    let source = MemorySource::new(vec![
        item("flaky"),
        item("child").with_prerequisites(["flaky"]),
    ]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["flaky", "child"], false),
        &ScopeEnv::default(),
    );
    // child waits on flaky (retryable): refused without pulling it in.
    assert!(plan.is_err());
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["child"], true),
        &ScopeEnv::default(),
    )
    .unwrap();
    let scope = plan.scope(t0());
    let mut req = f.request(source.clone());
    req.scope = Some(scope.clone());
    assert_eq!(ids(&run(req.clone()).await), ["flaky"]);
    // A second session under the same scope does not run it again.
    assert!(run(req).await.runs.is_empty());
    assert_eq!(lifecycles_of(&f, "flaky").len(), 2);
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &scope,
        &ScopeEnv::default(),
    )
    .unwrap();
    assert!(verdict.settled() && !verdict.all_verified());
    assert_eq!(
        verdict.outcomes,
        [(
            "child".to_owned(),
            ScopeOutcome::Blocked {
                prerequisite: "flaky".into()
            }
        )]
    );
    assert_eq!(verdict.prerequisites.len(), 1);
    assert_eq!(verdict.prerequisites[0].0, "flaky");
    assert_eq!(verdict.prerequisites[0].1.label(), "failed");
    let summary = verdict.summary();
    assert!(
        summary.starts_with(
            "scope: 0/2 verified -- child blocked (prerequisite flaky did not verify); \
             prerequisite flaky failed"
        ),
        "{summary}"
    );
}

#[tokio::test]
async fn parked_landings_and_approval_gates_settle_as_parked() {
    let f = Fixture::new();
    let landed = f.seed("landed", "run-landed", Status::Done, "");
    let parked = f.seed("parked", "run-parked", Status::Done, "");
    f.seed("gated", "run-gated", Status::AwaitingApproval, "");
    f.seed(
        "failing",
        "run-failing",
        Status::Failed,
        "grader unit failed",
    );
    f.control
        .append_domain_event(
            &DomainEvent::new(
                "run-parked",
                t0(),
                DomainEventPayload::LandingParked(LandingParked {
                    park_kind: PARK_KIND_HELD_OUT_GATE.into(),
                    detail: "held-out oracle failed".into(),
                    ..LandingParked::default()
                }),
            ),
            parked.version,
        )
        .unwrap();
    f.control
        .append_domain_event(
            &DomainEvent::new(
                "run-landed",
                t0(),
                DomainEventPayload::Landed(Landed {
                    strategy: "merge".into(),
                    landed_ref: "abc".into(),
                    rung: String::new(),
                    agent_turns: None,
                    agent_wall_seconds: None,
                    batch: Some(flywheel_core::events::LandedBatch::single("batch-fixture")),
                    ..Default::default()
                }),
            ),
            landed.version,
        )
        .unwrap();
    let source = MemorySource::new(vec![
        item("landed"),
        item("parked"),
        WorkItem::new(gated_task("gated"), "ref:gated"),
        item("failing"),
    ]);
    let plan = ScopePlan {
        named: ["landed", "parked", "gated", "failing"]
            .map(str::to_owned)
            .to_vec(),
        added: Vec::new(),
    };
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &ScopeEnv::default(),
    )
    .unwrap();
    let labels: Vec<&str> = verdict.outcomes.iter().map(|(_, o)| o.label()).collect();
    assert_eq!(labels, ["verified", "parked", "parked", "failed"]);
    assert!(verdict.settled());
    assert!(
        verdict
            .summary()
            .contains("parked (landing parked: held-out-gate -- held-out oracle failed)"),
        "{}",
        verdict.summary()
    );
    // The same failure seen by a scope that began after it is not settled:
    // the scoped worker will run it.
    let later = plan.scope(t0() + ChronoDuration::seconds(1));
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &later,
        &ScopeEnv::default(),
    )
    .unwrap();
    assert_eq!(
        verdict.outcomes[3].1,
        ScopeOutcome::Pending {
            detail: "retryable".into()
        }
    );
}

#[tokio::test]
async fn a_scoped_session_leaves_an_out_of_scope_strand_alone() {
    let f = Fixture::new();
    f.seed("stranded", "run-stranded", Status::Running, "");
    let source = MemorySource::new(vec![item("stranded"), item("mine")]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["mine"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    let mut req = f.request(source);
    req.scope = Some(plan.scope(t0()));
    let report = run(req).await;
    assert_eq!(ids(&report), ["mine"]);
    assert!(report.recovered.is_empty());
    assert_eq!(f.lifecycle("run-stranded").status, Status::Running);
}

#[tokio::test]
async fn a_sandbox_that_keeps_failing_to_prepare_settles_the_member_as_parked() {
    let f = Fixture::new();
    let strategy = f.strategy().fail_prepare("broken");
    let source = MemorySource::new(vec![item("broken"), item("fine")]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["broken"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    let scope = plan.scope(t0());
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    for attempt in 1..=PREPARE_SKIPS_TO_SETTLE {
        let mut req = f.request(source.clone());
        req.strategy = Some(strategy.clone());
        req.scope = Some(scope.clone());
        assert!(run(req).await.runs.is_empty());
        let verdict =
            evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &scope, &env).unwrap();
        if attempt < PREPARE_SKIPS_TO_SETTLE {
            // Still pending, but the waiting line says why.
            assert!(!verdict.settled(), "{}", verdict.summary());
            assert!(
                verdict
                    .waiting_line()
                    .contains("broken pending (sandbox failed to prepare: PrepareError: cannot provision broken)"),
                "{}",
                verdict.waiting_line()
            );
        } else {
            assert!(verdict.settled(), "{}", verdict.summary());
            assert_eq!(
                verdict.summary(),
                "scope: 0/1 verified -- broken parked (its sandbox failed to prepare 3 times: \
                 PrepareError: cannot provision broken)"
            );
        }
    }
    assert!(lifecycles_of(&f, "fine").is_empty());
    // Skips recorded before the scope began do not count against it.
    let later = plan.scope(t0() + ChronoDuration::seconds(1));
    let verdict = evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &later, &env).unwrap();
    assert_eq!(
        verdict.outcomes[0].1,
        ScopeOutcome::Pending {
            detail: String::new()
        }
    );
}

#[tokio::test]
async fn an_attributed_resolution_clears_a_landing_park_the_way_status_does() {
    let f = Fixture::new();
    for id in ["probed", "abandoned", "reparked"] {
        let lc = f.seed(id, &format!("run-{id}"), Status::Done, "");
        f.control
            .append_domain_event(
                &DomainEvent::new(
                    format!("run-{id}"),
                    t0(),
                    DomainEventPayload::LandingParked(LandingParked {
                        park_kind: PARK_KIND_DIVERGENT_BASE.into(),
                        detail: "base moved".into(),
                        ..LandingParked::default()
                    }),
                ),
                lc.version,
            )
            .unwrap();
    }
    let later = t0() + ChronoDuration::seconds(5);
    f.claims
        .record_stop_event(STOP_RESOLVED, "probed", "landed", later, "probe")
        .unwrap();
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "abandoned",
            "",
            later,
            RESOLUTION_ATTRIBUTION_OPERATOR,
        )
        .unwrap();
    // A marker older than the park does not clear it.
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "reparked",
            "",
            t0() - ChronoDuration::seconds(5),
            "probe",
        )
        .unwrap();
    let source = MemorySource::new(vec![item("probed"), item("abandoned"), item("reparked")]);
    let plan = ScopePlan {
        named: ["probed", "abandoned", "reparked"]
            .map(str::to_owned)
            .to_vec(),
        added: Vec::new(),
    };
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &env,
    )
    .unwrap();
    assert_eq!(
        verdict.summary(),
        "scope: 1/3 verified -- probed verified; abandoned parked (landing parked, then \
         resolved by the operator without landing); reparked parked (landing parked: \
         divergent-base -- base moved)"
    );
    // Without the orchestrator store the park is all the scope can see.
    let blind = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &ScopeEnv::default(),
    )
    .unwrap();
    assert_eq!(blind.outcomes[0].1.label(), "parked");
}

#[tokio::test]
async fn reland_resolution_reads_as_landed_in_scope_not_abandoned() {
    let f = Fixture::new();
    let lc = f.seed("relanded", "run-relanded", Status::Done, "");
    f.control
        .append_domain_event(
            &DomainEvent::new(
                "run-relanded",
                t0(),
                DomainEventPayload::LandingParked(LandingParked {
                    park_kind: PARK_KIND_HELD_OUT_GATE.into(),
                    detail: "oracle failed".into(),
                    ..LandingParked::default()
                }),
            ),
            lc.version,
        )
        .unwrap();
    // A re-land writes its resolution only after landing; even read alone
    // (no `Landed` witness in view) it means landed, never abandoned.
    f.claims
        .record_stop_event(
            STOP_RESOLVED,
            "relanded",
            "operator re-land landed",
            t0() + ChronoDuration::seconds(5),
            RESOLUTION_ATTRIBUTION_RELAND,
        )
        .unwrap();
    let source = MemorySource::new(vec![item("relanded")]);
    let plan = ScopePlan {
        named: vec!["relanded".to_owned()],
        added: Vec::new(),
    };
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &env,
    )
    .unwrap();
    assert_eq!(
        verdict.summary(),
        "scope: 1/1 verified -- relanded verified"
    );
}

#[tokio::test]
async fn pending_members_say_why_they_wait() {
    let f = Fixture::new();
    f.seed("paused", "run-paused", Status::Interrupted, "");
    f.claims
        .acquire_claim("held", "peer-worker", t0(), 3600.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let source = MemorySource::new(vec![item("paused"), item("held"), item("fresh")]);
    let plan = ScopePlan {
        named: ["paused", "held", "fresh"].map(str::to_owned).to_vec(),
        added: Vec::new(),
    };
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    let verdict = evaluate_scope(
        source.as_ref(),
        f.control.as_ref(),
        &plan,
        &plan.scope(t0()),
        &env,
    )
    .unwrap();
    assert!(!verdict.settled());
    assert_eq!(
        verdict.waiting_line(),
        "scope: waiting -- paused pending (interrupted; resumes when a worker picks it up); \
         held pending (claimed by peer-worker); fresh pending"
    );
}

// --- landed-only prerequisite satisfaction (spec 00086, D-4) ----------------------

/// Append `payload` to `run_id`'s ledger at `ts`.
fn unlanded_prereq_append(
    f: &Fixture,
    run_id: &str,
    ts: DateTime<Utc>,
    payload: DomainEventPayload,
) {
    let lc = f.lifecycle(run_id);
    f.control
        .append_domain_event(&DomainEvent::new(run_id, ts, payload), lc.version)
        .unwrap();
}

fn unlanded_prereq_park(kind: &str) -> DomainEventPayload {
    DomainEventPayload::LandingParked(LandingParked {
        park_kind: kind.to_owned(),
        detail: format!("parked {kind}"),
        ..LandingParked::default()
    })
}

fn unlanded_prereq_landed() -> DomainEventPayload {
    DomainEventPayload::Landed(Landed {
        strategy: "pr".into(),
        landed_ref: "https://example.invalid/pr/1".into(),
        rung: String::new(),
        agent_turns: None,
        agent_wall_seconds: None,
        batch: Some(flywheel_core::events::LandedBatch::single("batch-fixture")),
        ..Default::default()
    })
}

fn unlanded_prereq_resolve(f: &Fixture, task_id: &str, at: DateTime<Utc>, attribution: &str) {
    f.claims
        .record_stop_event(STOP_RESOLVED, task_id, "resolved", at, attribution)
        .unwrap();
}

fn unlanded_prereq_verdict(
    f: &Fixture,
    task_id: &str,
    now: DateTime<Utc>,
) -> Option<UnlandedPrerequisite> {
    unlanded_prerequisite(f.control.as_ref(), f.claims.as_ref(), task_id, now).unwrap()
}

#[test]
fn unlanded_prereq_predicate_covers_park_resolution_landed_and_in_flight() {
    let f = Fixture::new();
    let now = t0();
    // No DONE run at all: not this predicate's concern.
    assert_eq!(unlanded_prereq_verdict(&f, "absent", now), None);
    f.seed("failing", "run-failing", Status::Failed, "boom");
    assert_eq!(unlanded_prereq_verdict(&f, "failing", now), None);

    // DONE, never parked, no claim: satisfied as before.
    f.seed("clean", "run-clean", Status::Done, "");
    assert_eq!(unlanded_prereq_verdict(&f, "clean", now), None);

    // DONE with an unresolved park: unsatisfied, naming the park kind.
    f.seed("parked", "run-parked", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-parked",
        now,
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    let hold = unlanded_prereq_verdict(&f, "parked", now).unwrap();
    assert_eq!(hold.task_id, "parked");
    assert_eq!(hold.run_id, "run-parked");
    assert_eq!(hold.park_kind, PARK_KIND_HELD_OUT_GATE);
    assert!(!hold.in_flight());
    assert_eq!(
        hold.describe(),
        format!("parked (park kind {PARK_KIND_HELD_OUT_GATE}; run `fw reland parked`)")
    );

    // A resolution older than the park does not release it.
    unlanded_prereq_resolve(
        &f,
        "parked",
        now - ChronoDuration::seconds(10),
        RESOLUTION_ATTRIBUTION_OPERATOR,
    );
    assert!(unlanded_prereq_verdict(&f, "parked", now).is_some());
    // One at least as recent as the park does (probe, operator, or reland).
    unlanded_prereq_resolve(
        &f,
        "parked",
        now,
        crate::claims::RESOLUTION_ATTRIBUTION_PROBE,
    );
    assert_eq!(unlanded_prereq_verdict(&f, "parked", now), None);
    // A park newer than the resolution holds again.
    unlanded_prereq_append(
        &f,
        "run-parked",
        now + ChronoDuration::seconds(5),
        unlanded_prereq_park(PARK_KIND_DIVERGENT_BASE),
    );
    assert_eq!(
        unlanded_prereq_verdict(&f, "parked", now).map(|h| h.park_kind),
        Some(PARK_KIND_DIVERGENT_BASE.to_owned())
    );
    unlanded_prereq_resolve(
        &f,
        "parked",
        now + ChronoDuration::seconds(6),
        RESOLUTION_ATTRIBUTION_RELAND,
    );
    assert_eq!(unlanded_prereq_verdict(&f, "parked", now), None);

    // A Landed witness (Landed{pr} included, D-8) satisfies even after a park.
    f.seed("relanded", "run-relanded", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-relanded",
        now,
        unlanded_prereq_park(PARK_KIND_DIVERGENT_BASE),
    );
    unlanded_prereq_append(
        &f,
        "run-relanded",
        now + ChronoDuration::seconds(1),
        unlanded_prereq_landed(),
    );
    assert_eq!(unlanded_prereq_verdict(&f, "relanded", now), None);

    // DONE, no witness yet, its claim live in another worker: mid-landing.
    f.seed("landing", "run-landing", Status::Done, "");
    f.claims
        .acquire_claim("landing", "worker-b", now, 60.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let hold = unlanded_prereq_verdict(&f, "landing", now).unwrap();
    assert!(hold.in_flight());
    assert_eq!(hold.describe(), "landing (landing in progress)");
    // A lapsed lease is no live worker: satisfied.
    assert_eq!(
        unlanded_prereq_verdict(&f, "landing", now + ChronoDuration::seconds(61)),
        None
    );
    // ... and a landed one is satisfied while its claim is still held.
    unlanded_prereq_append(&f, "run-landing", now, unlanded_prereq_landed());
    assert_eq!(unlanded_prereq_verdict(&f, "landing", now), None);
}

#[test]
fn unlanded_prereq_holds_key_dependents_and_skip_unlisted_prerequisites() {
    let f = Fixture::new();
    f.seed("parked", "run-parked", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-parked",
        t0(),
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    f.seed("archived", "run-archived", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-archived",
        t0(),
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    let items = vec![
        item("parked"),
        item("child").with_prerequisites(["parked", "archived"]),
        item("other").with_prerequisites(["archived"]),
    ];
    let rows = status_rows_for_items(&items, f.control.as_ref()).unwrap();
    let holds =
        unlanded_prerequisite_holds(f.control.as_ref(), f.claims.as_ref(), &rows, t0()).unwrap();
    assert_eq!(holds.keys().collect::<Vec<_>>(), ["child"]);
    assert_eq!(
        holds["child"]
            .iter()
            .map(|h| h.task_id.as_str())
            .collect::<Vec<_>>(),
        ["parked"]
    );
    let of = unlanded_prerequisites_of(
        f.control.as_ref(),
        f.claims.as_ref(),
        &rows,
        &["archived".to_owned(), "parked".to_owned()],
        t0(),
    )
    .unwrap();
    assert_eq!(of.len(), 1);
    assert_eq!(of[0].task_id, "parked");
}

#[tokio::test]
async fn unlanded_prereq_parked_prerequisite_never_selects_its_dependent() {
    let f = Fixture::new();
    let strategy = f
        .strategy()
        .park_sequence("parent", vec![Some(PARK_KIND_HELD_OUT_GATE)]);
    let source = MemorySource::new(vec![
        item("parent"),
        item("child").with_prerequisites(["parent"]),
    ]);
    let mut req = f.request(source);
    req.strategy = Some(strategy.clone());
    req.landing_redrive_bound = Some(0);
    let report = run(req.clone()).await;
    assert_eq!(ids(&report), ["parent"]);
    for _ in 0..3 {
        assert!(run(req.clone()).await.runs.is_empty());
    }
    assert!(lifecycles_of(&f, "child").is_empty());
    assert!(f.claims.load_claim("child").unwrap().is_none());
    assert!(strategy.prepares().iter().all(|(id, _)| id != "child"));
    assert!(f.log.contains(&format!(
        "child: waits on unlanded prerequisite parent (park kind {PARK_KIND_HELD_OUT_GATE}; run `fw reland parent`)"
    )));

    // `fw resolve` (an operator stop-resolved after the park) releases it.
    unlanded_prereq_resolve(&f, "parent", Utc::now(), RESOLUTION_ATTRIBUTION_OPERATOR);
    assert_eq!(ids(&run(req.clone()).await), ["child"]);
}

#[tokio::test]
async fn unlanded_prereq_probe_resolution_releases_the_dependent() {
    let f = Fixture::new();
    f.seed("parent", "run-parent", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-parent",
        t0(),
        unlanded_prereq_park(PARK_KIND_DIVERGENT_BASE),
    );
    let source = MemorySource::new(vec![
        item("parent"),
        item("child").with_prerequisites(["parent"]),
    ]);
    assert!(run(f.request(source.clone())).await.runs.is_empty());
    assert!(lifecycles_of(&f, "child").is_empty());
    // The archive probe confirmed a hand merge.
    unlanded_prereq_resolve(
        &f,
        "parent",
        t0(),
        crate::claims::RESOLUTION_ATTRIBUTION_PROBE,
    );
    assert_eq!(ids(&run(f.request(source)).await), ["child"]);
}

#[tokio::test]
async fn unlanded_prereq_landed_chain_runs_in_one_session() {
    let f = Fixture::new();
    let strategy = f.strategy().park_sequence("parent", vec![None]);
    let source = MemorySource::new(vec![
        item("child").with_prerequisites(["parent"]),
        item("parent"),
    ]);
    let mut req = f.request(source);
    req.strategy = Some(strategy.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), ["parent", "child"]);
    assert!(report.runs.iter().all(|r| r.status == Status::Done));
}

#[tokio::test]
async fn unlanded_prereq_in_flight_landing_in_another_worker_holds_the_dependent() {
    let f = Fixture::new();
    f.seed("parent", "run-parent", Status::Done, "");
    let peer = f
        .claims
        .acquire_claim("parent", "worker-b", t0(), 600.0, &BTreeSet::new())
        .unwrap()
        .unwrap();
    let source = MemorySource::new(vec![
        item("parent"),
        item("child").with_prerequisites(["parent"]),
    ]);
    assert!(run(f.request(source.clone())).await.runs.is_empty());
    assert!(lifecycles_of(&f, "child").is_empty());
    assert!(
        f.log
            .contains("child: waits on unlanded prerequisite parent (landing in progress)")
    );
    // The peer lands and releases: the dependent runs.
    unlanded_prereq_append(&f, "run-parent", t0(), unlanded_prereq_landed());
    f.claims.release_claim(&peer, Some(t0())).unwrap();
    assert_eq!(ids(&run(f.request(source)).await), ["child"]);
}

#[tokio::test]
async fn unlanded_prereq_unlisted_archived_prerequisite_stays_satisfied() {
    let f = Fixture::new();
    f.seed("archived", "run-archived", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-archived",
        t0(),
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    let source = MemorySource::new(vec![item("child").with_prerequisites(["archived"])]);
    assert_eq!(ids(&run(f.request(source)).await), ["child"]);
}

#[test]
fn unlanded_prereq_scope_refuses_named_dependent_with_and_without_with_prereqs() {
    let f = Fixture::new();
    f.seed("parent", "run-parent", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-parent",
        t0(),
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    let source = MemorySource::new(vec![
        item("parent"),
        item("child").with_prerequisites(["parent"]),
    ]);
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        ..ScopeEnv::default()
    };
    for with_prerequisites in [false, true] {
        let err = plan_scope(
            source.as_ref(),
            f.control.as_ref(),
            &scope_request(&["child"], with_prerequisites),
            &env,
        )
        .unwrap_err();
        assert!(matches!(&err, ScopeError::UnlandedPrerequisites(u) if u.len() == 1));
        assert_eq!(
            err.to_string(),
            format!(
                "task child waits on unlanded prerequisite parent (park kind {PARK_KIND_HELD_OUT_GATE}; run `fw reland parent`)"
            )
        );
    }
    assert!(lifecycles_of(&f, "child").is_empty());
    assert!(f.claims.list_claims().unwrap().is_empty());
    // Resolved: admitted.
    unlanded_prereq_resolve(&f, "parent", Utc::now(), RESOLUTION_ATTRIBUTION_OPERATOR);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["child"], false),
        &env,
    )
    .unwrap();
    assert_eq!(plan.named, ["child"]);
}

#[test]
fn unlanded_prereq_next_withholds_the_dependent() {
    let f = Fixture::new();
    f.seed("parent", "run-parent", Status::Done, "");
    unlanded_prereq_append(
        &f,
        "run-parent",
        t0(),
        unlanded_prereq_park(PARK_KIND_HELD_OUT_GATE),
    );
    let items = vec![item("parent"), item("child").with_prerequisites(["parent"])];
    let next = |f: &Fixture| {
        let mut out = Vec::new();
        let code = crate::workflow::cmd_next_landed(
            &items,
            f.control.as_ref(),
            f.claims.as_ref(),
            t0(),
            None,
            None,
            None,
            &mut out,
        )
        .unwrap();
        (code, String::from_utf8(out).unwrap())
    };
    assert_eq!(next(&f), (1, String::new()));
    unlanded_prereq_resolve(&f, "parent", Utc::now(), RESOLUTION_ATTRIBUTION_OPERATOR);
    assert_eq!(next(&f), (0, "ref:child\n".to_owned()));
}

#[test]
fn worker_account_credential_flows_into_agent_primitives_and_nothing_else() {
    let environ = BTreeMap::from([("ANTHROPIC_API_KEY".to_owned(), "decoy".to_owned())]);
    // No account: today's primitives exactly.
    let plain = sandbox_agent_primitives(Some(&WorkPolicy::default()), &environ);
    assert_eq!(plain.credential, None);
    assert_eq!(plain, sandbox_agent_primitives(None, &environ));

    let credential = flywheel_core::agents_invoke::AgentCredential {
        env: crate::account::TOKEN_ENV.to_owned(),
        token_file: PathBuf::from("/home/x/hub/claude-accounts/work.token"),
        removed_env: crate::account::OUTRANKING_ENV
            .iter()
            .map(|v| (*v).to_owned())
            .collect(),
    };
    let policy = WorkPolicy {
        account: Some("work".into()),
        agent_credential: Some(credential.clone()),
        ..WorkPolicy::default()
    };
    let agent = sandbox_agent_primitives(Some(&policy), &environ);
    assert_eq!(agent.credential, Some(credential));
    // The token reaches the agent only through the credential, never as
    // a static agent_env entry resolved at startup.
    assert!(agent.agent_env.is_empty());
    assert_eq!(
        AgentPrimitives {
            credential: None,
            ..agent
        },
        plain
    );
}

// --- account-keyed session pauses --------------------------------------------------

/// A policy for a worker under `account` (`None`: the default credentials).
fn account_policy(account: Option<&str>) -> WorkPolicy {
    WorkPolicy {
        account: account.map(str::to_owned),
        ..WorkPolicy::default()
    }
}

/// A request for a worker `worker_id` under `account`, honoring pauses
/// with a 100s ceiling, judged at `t0() + at_seconds`.
fn account_request(
    f: &Fixture,
    source: Arc<MemorySource>,
    worker_id: &str,
    account: Option<&str>,
    at_seconds: i64,
) -> OrchestrateRequest {
    let mut req = f.request(source);
    req.worker_id = Some(worker_id.into());
    req.policy = Some(account_policy(account));
    req.session_pause_ceiling_seconds = 100.0;
    req.now = Some(fixed(t0() + ChronoDuration::seconds(at_seconds)));
    req
}

/// Drive a session-limit refusal of task `limit` under `account` at
/// `t0() + at_seconds`; returns the refused run's id.
async fn refuse_under(f: &Fixture, account: Option<&str>, at_seconds: i64) -> String {
    f.runner.script(
        "limit",
        vec![Scripted::SessionLimit {
            reset_at: t0() + ChronoDuration::hours(5),
        }],
    );
    let report = run(account_request(
        f,
        MemorySource::new(vec![item("limit")]),
        "worker-refused",
        account,
        at_seconds,
    ))
    .await;
    assert_eq!(ids(&report), ["limit"]);
    report.runs[0].run_id.clone()
}

#[tokio::test]
async fn account_pause_gate_records_the_refused_workers_account() {
    // Named account: the pause carries exactly the --account name, never
    // the worker id or a constant.
    let f = Fixture::new();
    let run_id = refuse_under(&f, Some("acct-7f3a"), 0).await;
    let pauses = f.claims.list_session_pauses().unwrap();
    assert_eq!(pauses.len(), 1);
    assert_eq!(pauses[0].account.as_deref(), Some("acct-7f3a"));
    assert_ne!(pauses[0].account.as_deref(), Some("worker-refused"));
    assert_eq!(pauses[0].run_id, run_id);

    // No --account: the pause carries "".
    let g = Fixture::new();
    refuse_under(&g, None, 0).await;
    let pauses = g.claims.list_session_pauses().unwrap();
    assert_eq!(pauses.len(), 1);
    assert_eq!(
        pauses[0].account.as_deref(),
        Some(crate::claims::DEFAULT_PAUSE_ACCOUNT)
    );
}

#[tokio::test]
async fn account_pause_gate_a_paused_holds_a_but_not_b_or_default() {
    let f = Fixture::new();
    refuse_under(&f, Some("acct-a"), 0).await;

    let a = run(account_request(
        &f,
        MemorySource::new(vec![item("work-a")]),
        "worker-a2",
        Some("acct-a"),
        10,
    ))
    .await;
    assert!(a.runs.is_empty(), "A's pause holds the A worker back");
    assert!(lifecycles_of(&f, "work-a").is_empty());
    assert!(f.log.contains("session-limit pause active until"));

    let b = run(account_request(
        &f,
        MemorySource::new(vec![item("work-b")]),
        "worker-b",
        Some("acct-b"),
        10,
    ))
    .await;
    assert_eq!(ids(&b), ["work-b"]);
    assert_eq!(b.runs[0].status, Status::Done);

    let default = run(account_request(
        &f,
        MemorySource::new(vec![item("work-default")]),
        "worker-default",
        None,
        10,
    ))
    .await;
    assert_eq!(ids(&default), ["work-default"]);
    assert_eq!(default.runs[0].status, Status::Done);

    // A default-credentials refusal holds the default worker, not A.
    let g = Fixture::new();
    refuse_under(&g, None, 0).await;
    let plain = run(account_request(
        &g,
        MemorySource::new(vec![item("work")]),
        "worker-plain",
        None,
        10,
    ))
    .await;
    assert!(
        plain.runs.is_empty(),
        "a \"\" pause holds the default worker"
    );
    let named = run(account_request(
        &g,
        MemorySource::new(vec![item("work")]),
        "worker-named",
        Some("acct-a"),
        10,
    ))
    .await;
    assert_eq!(ids(&named), ["work"]);
}

#[tokio::test]
async fn account_pause_gate_null_pause_holds_every_account() {
    let f = Fixture::new();
    let path = f.dir.path().join("claims.db");
    let claims = Arc::new(SqliteClaimStore::open_partition(&path, "proj").unwrap());
    // A pre-account (v10) pause row: account NULL.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO orchestrator_session_pauses (project_id, run_id, reset_at, \
             pause_until, recorded_at, account) VALUES ('proj', 'run-legacy', ?1, ?2, ?3, NULL)",
            rusqlite::params![
                flywheel_core::event_serde::format_timestamp(&(t0() + ChronoDuration::hours(5))),
                flywheel_core::event_serde::format_timestamp(
                    &(t0() + ChronoDuration::seconds(100))
                ),
                flywheel_core::event_serde::format_timestamp(&t0()),
            ],
        )
        .unwrap();
    assert_eq!(claims.list_session_pauses().unwrap()[0].account, None);
    for (worker, account) in [
        ("worker-a", Some("acct-a")),
        ("worker-b", Some("acct-b")),
        ("worker-default", None),
    ] {
        let mut req = account_request(
            &f,
            MemorySource::new(vec![item("work")]),
            worker,
            account,
            10,
        );
        req.claims = claims.clone();
        let report = run(req).await;
        assert!(report.runs.is_empty(), "{account:?} held by the null pause");
    }
    assert!(lifecycles_of(&f, "work").is_empty());
    // Expired: every worker claims again.
    let mut req = account_request(
        &f,
        MemorySource::new(vec![item("work")]),
        "worker-a",
        Some("acct-a"),
        200,
    );
    req.claims = claims.clone();
    assert_eq!(ids(&run(req).await), ["work"]);
}

#[tokio::test]
async fn account_pause_gate_scoped_waits_then_claims_after_clear() {
    let f = Fixture::new();
    refuse_under(&f, Some("acct-a"), 0).await;
    let pause = f.claims.list_session_pauses().unwrap()[0].clone();
    let source = MemorySource::new(vec![item("scoped")]);
    let plan = plan_scope(
        source.as_ref(),
        f.control.as_ref(),
        &scope_request(&["scoped"], false),
        &ScopeEnv::default(),
    )
    .unwrap();
    let scope = plan.scope(t0());
    let at = t0() + ChronoDuration::seconds(10);
    let env = ScopeEnv {
        claims: Some(f.claims.as_ref()),
        pause_account: Some("acct-a"),
        now: Some(at),
        ..ScopeEnv::default()
    };

    let mut req = account_request(&f, source.clone(), "worker-scoped", Some("acct-a"), 10);
    req.scope = Some(scope.clone());
    assert!(run(req).await.runs.is_empty(), "the pause holds the scope");
    assert!(f.claims.load_claim("scoped").unwrap().is_none());
    let verdict = evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &scope, &env).unwrap();
    assert!(!verdict.settled(), "a pause is a wait, never a park");
    assert_eq!(
        verdict.waiting_line(),
        format!(
            "scope: waiting -- scoped pending (session-limit pause until {})",
            crate::workflow::format_pause_time(pause.pause_until)
        )
    );
    // Another account's view of the same store reports no pause.
    let other = ScopeEnv {
        pause_account: Some("acct-b"),
        ..env
    };
    assert_eq!(
        evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &scope, &other)
            .unwrap()
            .waiting_line(),
        "scope: waiting -- scoped pending"
    );

    assert!(
        f.claims
            .clear_session_pause(pause.id, at, crate::claims::PAUSE_CLEAR_VIA_CLI, "switched")
            .unwrap()
    );
    let after = evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &scope, &env).unwrap();
    assert_eq!(after.waiting_line(), "scope: waiting -- scoped pending");
    let mut req = account_request(&f, source.clone(), "worker-scoped", Some("acct-a"), 20);
    req.scope = Some(scope.clone());
    let report = run(req).await;
    assert_eq!(ids(&report), ["scoped"]);
    assert_eq!(report.runs[0].status, Status::Done);
    let done = evaluate_scope(source.as_ref(), f.control.as_ref(), &plan, &scope, &env).unwrap();
    assert!(done.all_verified(), "{}", done.summary());
}

#[tokio::test]
async fn account_pause_gate_re_pause_after_clear_holds_again() {
    let f = Fixture::new();
    refuse_under(&f, Some("acct-a"), 0).await;
    let first = f.claims.list_session_pauses().unwrap()[0].id;
    let at = t0() + ChronoDuration::seconds(10);
    assert!(
        f.claims
            .clear_session_pause(first, at, crate::claims::PAUSE_CLEAR_VIA_CLI, "cleared")
            .unwrap()
    );
    let cleared = run(account_request(
        &f,
        MemorySource::new(vec![item("between")]),
        "worker-a2",
        Some("acct-a"),
        10,
    ))
    .await;
    assert_eq!(ids(&cleared), ["between"], "the clear lifts A's pause");

    // A second refusal under A records a new pause that holds A again.
    refuse_under(&f, Some("acct-a"), 20).await;
    let pauses = f.claims.list_session_pauses().unwrap();
    assert_eq!(pauses.len(), 2);
    assert_eq!(pauses[1].account.as_deref(), Some("acct-a"));
    assert!(pauses[1].cleared.is_none());
    let held = run(account_request(
        &f,
        MemorySource::new(vec![item("after")]),
        "worker-a3",
        Some("acct-a"),
        30,
    ))
    .await;
    assert!(
        held.runs.is_empty(),
        "the new pause holds the next A worker"
    );
    let other = run(account_request(
        &f,
        MemorySource::new(vec![item("other")]),
        "worker-b",
        Some("acct-b"),
        30,
    ))
    .await;
    assert_eq!(ids(&other), ["other"]);
}
