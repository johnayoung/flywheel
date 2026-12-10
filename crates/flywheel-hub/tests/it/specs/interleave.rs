use super::{Agent, TestHub, Work, built_draft, set_policy};
use flywheel_hub::Hub;
use flywheel_hub::specs::SpecStore;
use flywheel_hub::specs::build::{SpecTask, TaskState};
use flywheel_hub::state::StartPolicy;
use serde_json::{Value, json};
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::time::Duration;
use tokio::time::Instant;

const SKEW_MS: i64 = 2 * 60_000;
const WAIT_TICK: Duration = Duration::from_millis(300);
const MAX_STEPS: usize = 18;
const DEFAULT_SEEDS: u64 = 10;

thread_local! {
    static IN_TICK: Cell<bool> = const { Cell::new(false) };
    static PARKER: Cell<bool> = const { Cell::new(false) };
}

#[derive(Default)]
struct Park {
    active: bool,
    countdown: u64,
    parked: bool,
    released: bool,
    done: bool,
    generation: u64,
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Model {
    allowed: HashMap<String, Vec<&'static str>>,
    retries: HashMap<String, usize>,
    reviewer_kills: HashMap<String, usize>,
    heads: HashMap<String, String>,
    before_withdraw: Option<HashSet<String>>,
}

impl Model {
    fn allow(&mut self, task: &str, why: &'static str) {
        self.allowed.entry(task.to_owned()).or_default().push(why);
    }

    fn count(map: &HashMap<String, usize>, task: &str) -> usize {
        map.get(task).copied().unwrap_or(0)
    }
}

struct Interleave {
    hub: Weak<Hub>,
    store: SpecStore,
    spec: Mutex<Option<String>>,
    rng: Mutex<Rng>,
    serial: Mutex<()>,
    model: Mutex<Model>,
    violations: Mutex<Vec<String>>,
    at: Mutex<String>,
    running: AtomicUsize,
    ticks: AtomicUsize,
    late: AtomicUsize,
    park: Mutex<Park>,
    park_cv: Condvar,
    parks: AtomicUsize,
}

struct Snap {
    tasks: Vec<SpecTask>,
    spec_state: String,
    landed_at: bool,
}

impl Interleave {
    fn new(hub: &Arc<Hub>, state_dir: &std::path::Path, seed: u64) -> Arc<Self> {
        Arc::new(Self {
            hub: Arc::downgrade(hub),
            store: SpecStore::new(state_dir),
            spec: Mutex::new(None),
            rng: Mutex::new(Rng(seed ^ 0x5EED)),
            serial: Mutex::new(()),
            model: Mutex::new(Model::default()),
            violations: Mutex::new(Vec::new()),
            at: Mutex::new("setup".into()),
            running: AtomicUsize::new(0),
            ticks: AtomicUsize::new(0),
            late: AtomicUsize::new(0),
            park: Mutex::new(Park::default()),
            park_cv: Condvar::new(),
            parks: AtomicUsize::new(0),
        })
    }

    fn install(self: &Arc<Self>, hub: &Hub) {
        let me = Arc::clone(self);
        hub.set_spec_store_hook(Some(Arc::new(move |wrote| me.on_access(wrote))));
    }

    fn on_access(self: &Arc<Self>, wrote: bool) {
        if IN_TICK.get() {
            if PARKER.get() {
                self.park_point();
            }
            return;
        }
        if lock(&self.park).active {
            return;
        }
        let (go, skew) = {
            let mut rng = lock(&self.rng);
            (wrote || rng.below(3) == 0, rng.below(4) == 0)
        };
        if go {
            self.tick(skew, WAIT_TICK);
        }
    }

    fn park_point(&self) {
        let mut park = lock(&self.park);
        if park.parked || park.released {
            return;
        }
        if park.countdown > 1 {
            park.countdown -= 1;
            return;
        }
        park.parked = true;
        self.parks.fetch_add(1, Ordering::SeqCst);
        self.park_cv.notify_all();
        let _ = self
            .park_cv
            .wait_timeout_while(park, Duration::from_secs(60), |p| !p.released)
            .unwrap_or_else(PoisonError::into_inner);
    }

    fn park_tick(self: &Arc<Self>, at: u64, skew: bool) -> Option<std::thread::JoinHandle<()>> {
        let hub = self.hub.upgrade()?;
        {
            let mut park = lock(&self.park);
            *park = Park {
                active: true,
                countdown: at,
                generation: park.generation + 1,
                ..Park::default()
            };
        }
        let me = Arc::clone(self);
        self.running.fetch_add(1, Ordering::SeqCst);
        let handle = std::thread::spawn(move || {
            IN_TICK.set(true);
            PARKER.set(true);
            {
                let _one = lock(&me.serial);
                let now = flywheel_hub::telemetry::now_ms() + if skew { SKEW_MS } else { 0 };
                hub.spec_build_tick_at(now);
                me.ticks.fetch_add(1, Ordering::SeqCst);
                let label = format!(
                    "{} / parked tick{}",
                    lock(&me.at),
                    if skew { " +2min" } else { "" }
                );
                if let Some(after) = me.snap() {
                    me.check(&hub, &after, &label, false);
                }
            }
            let mut park = lock(&me.park);
            park.done = true;
            me.park_cv.notify_all();
            drop(park);
            me.running.fetch_sub(1, Ordering::SeqCst);
        });
        let park = lock(&self.park);
        let _ = self
            .park_cv
            .wait_timeout_while(park, Duration::from_secs(30), |p| !p.parked && !p.done)
            .unwrap_or_else(PoisonError::into_inner);
        Some(handle)
    }

    fn release(&self, generation: Option<u64>) {
        let mut park = lock(&self.park);
        if generation.is_some_and(|g| g != park.generation) {
            return;
        }
        park.released = true;
        self.park_cv.notify_all();
    }

    fn tick(self: &Arc<Self>, skew: bool, wait: Duration) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let me = Arc::clone(self);
        let (tx, rx) = std::sync::mpsc::channel();
        self.running.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            IN_TICK.set(true);
            {
                let _one = lock(&me.serial);
                let before = me.snap();
                let now = flywheel_hub::telemetry::now_ms() + if skew { SKEW_MS } else { 0 };
                hub.spec_build_tick_at(now);
                me.ticks.fetch_add(1, Ordering::SeqCst);
                let after = me.snap();
                let label = format!(
                    "{} / tick{}",
                    lock(&me.at),
                    if skew { " +2min" } else { "" }
                );
                if let (Some(before), Some(after)) = (before, after) {
                    me.check_tick(&before, &after, &label);
                    me.check(&hub, &after, &label, false);
                }
            }
            me.running.fetch_sub(1, Ordering::SeqCst);
            let _ = tx.send(());
        });
        if rx.recv_timeout(wait).is_err() {
            self.late.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn snap(&self) -> Option<Snap> {
        let spec = lock(&self.spec).clone()?;
        let record = self.store.get(&spec).ok()?;
        let tasks = self.store.tasks(&spec).ok()?;
        Some(Snap {
            tasks,
            spec_state: serde_json::to_value(record.spec.state)
                .ok()?
                .as_str()?
                .to_owned(),
            landed_at: record.spec.landed_at.is_some(),
        })
    }

    fn fail(&self, at: &str, what: String) {
        let mut all = lock(&self.violations);
        if all.len() < 40 {
            all.push(format!("[{at}] {what}"));
        }
    }

    fn check_tick(&self, before: &Snap, after: &Snap, at: &str) {
        for b in &before.tasks {
            let Some(a) = after.tasks.iter().find(|a| a.task_id == b.task_id) else {
                continue;
            };
            let held = matches!(b.state, TaskState::Review | TaskState::Landing);
            if held && b.head.is_some() && a.head != b.head {
                self.fail(
                    at,
                    format!(
                        "lost head: the tick moved {} from {} head {:?} to {} head {:?}",
                        b.task_id, b.state, b.head, a.state, a.head
                    ),
                );
            }
        }
    }

    fn check(&self, hub: &Hub, snap: &Snap, at: &str, settled: bool) {
        let mut model = lock(&self.model);
        for t in &snap.tasks {
            let id = t.task_id.as_str();
            let shape = match t.state {
                TaskState::Building if t.session_id.is_none() => Some("building with no builder"),
                TaskState::Starting if t.start_id.is_none() => Some("starting with no start"),
                TaskState::Review
                    if t.session_id.is_none()
                        || t.branch.is_none()
                        || t.base.is_none()
                        || t.head.is_none() =>
                {
                    Some("in review without its builder, branch, base and head")
                }
                TaskState::Landing | TaskState::Landed
                    if t.branch.is_none() || t.head.is_none() =>
                {
                    Some("landing without its branch and head")
                }
                TaskState::Stopped if t.reason.as_deref().is_none_or(str::is_empty) => {
                    Some("stopped without a reason")
                }
                _ => None,
            };
            if let Some(shape) = shape {
                self.fail(at, format!("illegal state: {id} {shape}: {t:?}"));
            }
            match (&t.head, model.heads.get(id)) {
                (Some(h), _) => {
                    model.heads.insert(id.to_owned(), h.clone());
                }
                (None, Some(was)) => self.fail(
                    at,
                    format!("lost head: {id} is {} and dropped head {was}", t.state),
                ),
                (None, None) => {}
            }
            if t.state == TaskState::Stopped {
                let reason = t.reason.as_deref().unwrap_or_default();
                let allowed = model.allowed.get(id).cloned().unwrap_or_default();
                if !allowed.iter().any(|why| reason.contains(why)) {
                    self.fail(
                        at,
                        format!("stop with a false reason: {id}: {reason:?} (allowed {allowed:?})"),
                    );
                }
            }
        }
        match snap.spec_state.as_str() {
            "withdrawn" => {
                if let Some(t) = snap
                    .tasks
                    .iter()
                    .find(|t| !matches!(t.state, TaskState::Landed | TaskState::Withdrawn))
                {
                    self.fail(
                        at,
                        format!("a withdrawn spec has {} {}", t.task_id, t.state),
                    );
                }
            }
            "writing" => {
                if let Some(t) = snap.tasks.iter().find(|t| t.state != TaskState::Withdrawn) {
                    self.fail(at, format!("a reopened spec has {} {}", t.task_id, t.state));
                }
            }
            _ => {}
        }
        if snap.landed_at && snap.tasks.iter().any(|t| t.state != TaskState::Landed) {
            self.fail(at, "a built spec has an unlanded task".into());
        }
        let sessions = serde_json::to_value(hub.sessions(None)).unwrap_or(Value::Null);
        let sessions = sessions.as_array().cloned().unwrap_or_default();
        for t in &snap.tasks {
            let id = t.task_id.as_str();
            let named = |role: &str| {
                let prefix = format!("{role}-{id}");
                sessions
                    .iter()
                    .filter(|s| {
                        let name = s["name"].as_str().unwrap_or_default();
                        name == prefix
                            || name
                                .strip_prefix(&prefix)
                                .is_some_and(|rest| rest.starts_with('-'))
                    })
                    .cloned()
                    .collect::<Vec<Value>>()
            };
            let builders = named("build").len();
            let retries = Model::count(&model.retries, id);
            if builders > 1 + retries {
                self.fail(
                    at,
                    format!("second builder: {id} has {builders} builders after {retries} retries"),
                );
            }
            let mut per_head: HashMap<String, usize> = HashMap::new();
            for r in named("review") {
                let head = r["reviewing"].as_str().unwrap_or("?").to_owned();
                *per_head.entry(head).or_default() += 1;
            }
            let kills = Model::count(&model.reviewer_kills, id);
            for (head, n) in per_head {
                if n > 1 + kills + retries {
                    self.fail(
                        at,
                        format!(
                            "second reviewer: {id} has {n} reviewers of head {head} after \
                             {kills} reviewer kills and {retries} retries"
                        ),
                    );
                }
            }
        }
        if settled {
            for s in &sessions {
                for r in s["start_requests"].as_array().into_iter().flatten() {
                    let rid = r["id"].as_str().unwrap_or_default();
                    let name = r["name"].as_str().unwrap_or_default();
                    let role = name.starts_with("build-") || name.starts_with("review-");
                    let owned = snap.tasks.iter().any(|t| {
                        t.start_id
                            .as_deref()
                            .is_some_and(|start| start.ends_with(rid))
                    });
                    if role && !owned {
                        self.fail(
                            at,
                            format!("orphan start request {rid} ({name}): no task holds it"),
                        );
                    }
                }
            }
        }
        if settled && let Some(before) = &model.before_withdraw {
            for s in &sessions {
                let name = s["name"].as_str().unwrap_or_default();
                let sid = s["id"].as_str().unwrap_or_default();
                let role = name.starts_with("build-") || name.starts_with("review-");
                if role && s["state"] == "running" && !before.contains(sid) {
                    self.fail(
                        at,
                        format!("{name} started after the withdraw and still runs"),
                    );
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    ReportDone,
    ReportBlocked,
    KillBuilder,
    Ready,
    NotReady,
    KillReviewer,
    Retry,
    Approve,
    Decline,
    FlipPolicy,
    Withdraw,
    Reopen,
}

struct Walk {
    hub: TestHub,
    id: String,
    spec_session: String,
    seed: u64,
    rng: Rng,
    ask: bool,
    tie: Arc<Interleave>,
    trace: Vec<String>,
}

impl Walk {
    async fn start(seed: u64) -> Self {
        let mut rng = Rng(seed);
        let hub = TestHub::start().await;
        hub.git_repo();
        let (id, spec_session, _) = hub.ready_named("built", built_draft()).await;
        hub.lands_with(&format!(
            "echo \"$@\" > '{}/landed.txt'",
            hub.dir.path().display()
        ));
        let ask = rng.below(2) == 0;
        set_policy(
            &hub,
            if ask {
                StartPolicy::Ask
            } else {
                StartPolicy::Allowed
            },
        );
        let tie = Interleave::new(&hub.hub, &hub.dir.path().join("state"), seed);
        *lock(&tie.spec) = Some(id.clone());
        tie.install(&hub.hub);
        Self {
            hub,
            id,
            spec_session,
            seed,
            rng,
            ask,
            tie,
            trace: Vec::new(),
        }
    }

    fn tasks(&self) -> Vec<SpecTask> {
        self.tie.store.tasks(&self.id).unwrap_or_default()
    }

    fn requests(&self) -> Vec<String> {
        self.hub
            .hub
            .session(&self.spec_session)
            .ok()
            .map(|v| {
                v.record
                    .start_requests
                    .iter()
                    .map(|r| r.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn agent_of(&self, sid: &str) -> Option<Agent> {
        let dir = self.hub.dir.path();
        let env_file = dir.join(format!("claude.env.{sid}"));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !env_file.exists() {
            if Instant::now() > deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let args: Vec<String> = std::fs::read_to_string(dir.join("claude.args"))
            .ok()?
            .lines()
            .map(str::to_owned)
            .collect();
        let at = args.iter().position(|a| a == "--mcp-config")?;
        let mcp: Value = serde_json::from_str(&args[at + 1]).ok()?;
        let env = std::fs::read_to_string(&env_file)
            .ok()?
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        Some(Agent {
            headers: mcp["mcpServers"]["flywheel"]["headers"].clone(),
            env,
        })
    }

    fn choices(&self, tasks: &[SpecTask]) -> Vec<(Act, u64, Option<SpecTask>)> {
        let mut out = Vec::new();
        let running = |sid: &str| {
            self.hub
                .hub
                .session(sid)
                .ok()
                .is_some_and(|v| v.record.state.is_running())
        };
        for t in tasks {
            match t.state {
                TaskState::Building
                    if t.session_id.as_deref().is_some_and(running)
                        && t.reason.as_deref() != Some("running its checks") =>
                {
                    out.push((Act::ReportDone, 24, Some(t.clone())));
                    out.push((Act::ReportBlocked, 2, Some(t.clone())));
                    out.push((Act::KillBuilder, 2, Some(t.clone())));
                }
                TaskState::Review
                    if t.review_id.is_none() && t.reviewer_id.as_deref().is_some_and(running) =>
                {
                    out.push((Act::Ready, 20, Some(t.clone())));
                    out.push((Act::NotReady, 10, Some(t.clone())));
                    out.push((Act::KillReviewer, 2, Some(t.clone())));
                }
                TaskState::Stopped => out.push((Act::Retry, 24, Some(t.clone()))),
                _ => {}
            }
        }
        if !self.requests().is_empty() {
            out.push((Act::Approve, 24, None));
            out.push((Act::Decline, 2, None));
        }
        out.push((Act::FlipPolicy, 1, None));
        out.push((Act::Withdraw, 1, None));
        out.push((Act::Reopen, 1, None));
        out
    }

    fn pick(&mut self, choices: Vec<(Act, u64, Option<SpecTask>)>) -> (Act, Option<SpecTask>) {
        let total: u64 = choices.iter().map(|c| c.1).sum();
        let mut at = self.rng.below(total);
        for (act, weight, task) in choices {
            if at < weight {
                return (act, task);
            }
            at -= weight;
        }
        unreachable!("weights cover the range")
    }

    fn allow(&self, task: &str, why: &'static str) {
        lock(&self.tie.model).allow(task, why);
    }

    fn allow_all(&self, why: &'static str) {
        for t in self.tasks() {
            self.allow(&t.task_id, why);
        }
    }

    async fn act(&mut self, act: Act, task: Option<SpecTask>) -> String {
        let hub = Arc::clone(&self.hub.hub);
        let id = self.id.clone();
        match act {
            Act::ReportDone | Act::ReportBlocked => {
                let t = task.expect("a building task");
                let sid = t.session_id.clone().expect("a builder");
                let Some(agent) = self.agent_of(&sid).await else {
                    return format!("{sid} never launched");
                };
                let args = if act == Act::ReportDone {
                    self.hub.commit_work(&sid).await;
                    json!({"status": "done", "summary": "built it"})
                } else {
                    self.allow(&t.task_id, "the builder reports it cannot meet the spec");
                    json!({"status": "blocked", "summary": "C1 cannot be met"})
                };
                let (failed, said) = self.hub.tool(&agent, "build_report", args).await;
                format!("{} failed={failed}: {said}", t.task_id)
            }
            Act::KillBuilder | Act::KillReviewer => {
                let t = task.expect("a task");
                let sid = if act == Act::KillBuilder {
                    self.allow(&t.task_id, "the builder's");
                    t.session_id.clone()
                } else {
                    self.allow(&t.task_id, "the reviewer's");
                    *lock(&self.tie.model)
                        .reviewer_kills
                        .entry(t.task_id.clone())
                        .or_default() += 1;
                    t.reviewer_id.clone()
                }
                .expect("a session");
                format!("{} kill {sid}: {:?}", t.task_id, hub.kill_session(&sid))
            }
            Act::Ready | Act::NotReady => {
                let t = task.expect("a task in review");
                let rid = t.reviewer_id.clone().expect("a reviewer");
                let Some(agent) = self.agent_of(&rid).await else {
                    return format!("{rid} never launched");
                };
                let (verdict, findings) = if act == Act::Ready {
                    ("READY", json!({}))
                } else {
                    self.allow(&t.task_id, "is not READY");
                    ("NOT_READY", json!({"high": 1}))
                };
                let (failed, said) = self
                    .hub
                    .tool(
                        &agent,
                        "record_review",
                        json!({"base": t.base, "head": t.head, "verdict": verdict,
                               "findings": findings}),
                    )
                    .await;
                format!("{} {verdict} failed={failed}: {said}", t.task_id)
            }
            Act::Retry => {
                for t in self
                    .tasks()
                    .iter()
                    .filter(|t| t.state == TaskState::Stopped)
                {
                    *lock(&self.tie.model)
                        .retries
                        .entry(t.task_id.clone())
                        .or_default() += 1;
                }
                format!("{:?}", hub.spec_retry(&id).map(|_| ()))
            }
            Act::Approve | Act::Decline => {
                let requests = self.requests();
                let pick = requests[self.rng.below(requests.len() as u64) as usize].clone();
                if act == Act::Approve {
                    format!(
                        "{pick}: {:?}",
                        hub.approve_start(&self.spec_session, &pick, None, None)
                            .map(|_| ())
                    )
                } else {
                    self.allow_all("you declined");
                    format!("{pick}: {:?}", hub.decline_start(&self.spec_session, &pick))
                }
            }
            Act::FlipPolicy => {
                self.ask = !self.ask;
                set_policy(
                    &self.hub,
                    if self.ask {
                        StartPolicy::Ask
                    } else {
                        StartPolicy::Allowed
                    },
                );
                format!("ask={}", self.ask)
            }
            Act::Withdraw => {
                let before: HashSet<String> = hub
                    .sessions(None)
                    .iter()
                    .map(|s| s.record.id.clone())
                    .collect();
                let said = format!("{:?}", hub.spec_withdraw(&id).map(|_| ()));
                if said.starts_with("Ok") {
                    lock(&self.tie.model).before_withdraw = Some(before);
                }
                said
            }
            Act::Reopen => format!("{:?}", hub.spec_reopen(&id).map(|_| ())),
        }
    }

    fn fingerprint(&self) -> String {
        let tasks: Vec<String> = self
            .tasks()
            .iter()
            .map(|t| {
                format!(
                    "{}:{}:{:?}:{:?}:{:?}:{:?}",
                    t.task_id, t.state, t.session_id, t.reviewer_id, t.start_id, t.reason
                )
            })
            .collect();
        let sessions: Vec<String> = self
            .hub
            .hub
            .sessions(None)
            .iter()
            .map(|s| format!("{}:{:?}", s.record.id, s.record.state))
            .collect();
        format!(
            "{tasks:?}{sessions:?}{:?}{}",
            self.requests(),
            self.tie.running.load(Ordering::SeqCst)
        )
    }

    async fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut last = String::new();
        let mut same = 0;
        let mut ticked = false;
        while same < 3 {
            if Instant::now() > deadline {
                self.tie.fail("settle", "the build never settled".into());
                return;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
            if self.tie.running.load(Ordering::SeqCst) > 0 {
                same = 0;
                continue;
            }
            let now = self.fingerprint();
            if now == last {
                same += 1;
                if same == 2 && !ticked {
                    ticked = true;
                    let tie = Arc::clone(&self.tie);
                    tokio::task::spawn_blocking(move || tie.tick(false, Duration::from_secs(30)))
                        .await
                        .unwrap();
                    same = 0;
                }
            } else {
                last = now;
                same = 0;
            }
        }
    }

    async fn run(mut self) {
        let approve = {
            let hub = Arc::clone(&self.hub.hub);
            let (id, root) = (self.id.clone(), self.hub.dir.path().to_path_buf());
            *lock(&self.tie.at) = "step 0 approve".into();
            tokio::task::spawn_blocking(move || {
                hub.spec_approve(&id, Some(2), &Work::new(&root))
                    .map(|_| ())
            })
            .await
            .unwrap()
        };
        self.trace
            .push(format!("0 approve (ask={}): {approve:?}", self.ask));
        self.settle().await;
        for step in 1..=MAX_STEPS {
            let tasks = self.tasks();
            if tasks.iter().all(|t| t.state.is_final()) {
                break;
            }
            let (act, task) = self.pick(self.choices(&tasks));
            *lock(&self.tie.at) = format!("step {step} {act:?}");
            let parked = if self.rng.below(2) == 0 {
                let (at, skew) = (1 + self.rng.below(10), self.rng.below(4) == 0);
                let tie = Arc::clone(&self.tie);
                let handle = tokio::task::spawn_blocking(move || tie.park_tick(at, skew))
                    .await
                    .unwrap();
                let tie = Arc::clone(&self.tie);
                let generation = lock(&tie.park).generation;
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    tie.release(Some(generation));
                });
                self.trace.push(format!(
                    "{step} a tick{} parks at its store access {at}",
                    if skew { " +2min" } else { "" }
                ));
                handle
            } else {
                None
            };
            let said = self.act(act, task).await;
            if let Some(handle) = parked {
                self.tie.release(None);
                tokio::task::spawn_blocking(move || handle.join())
                    .await
                    .unwrap()
                    .unwrap();
                lock(&self.tie.park).active = false;
            }
            let said: String = said.chars().take(240).collect();
            self.trace.push(format!("{step} {act:?}: {said}"));
            self.settle().await;
            let at = format!("step {step} {act:?} settled");
            if let Some(snap) = self.tie.snap() {
                let _one = lock(&self.tie.serial);
                self.tie.check(&self.hub.hub, &snap, &at, true);
            }
            if !lock(&self.tie.violations).is_empty() {
                break;
            }
        }
        self.hub.hub.set_spec_store_hook(None);
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.tie.running.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let violations = lock(&self.tie.violations).clone();
        let final_tasks: Vec<String> = self
            .tasks()
            .iter()
            .map(|t| format!("{} {} {:?}", t.task_id, t.state, t.reason))
            .collect();
        let report = format!(
            "seed {} ({} hook ticks, {} parked, {} outlived the {}ms wait)\nsteps:\n  {}\nfinal: {:?}",
            self.seed,
            self.tie.ticks.load(Ordering::SeqCst),
            self.tie.parks.load(Ordering::SeqCst),
            self.tie.late.load(Ordering::SeqCst),
            WAIT_TICK.as_millis(),
            self.trace.join("\n  "),
            final_tasks
        );
        let seed = self.seed;
        self.hub.shutdown().await;
        assert!(
            violations.is_empty(),
            "spec build interleave failed; rerun with FW_INTERLEAVE_SEED={}\n{report}\nviolations:\n  {}",
            seed,
            violations.join("\n  ")
        );
        if std::env::var_os("FW_INTERLEAVE_VERBOSE").is_some() {
            eprintln!("{report}");
        }
    }
}

fn seeds() -> Vec<u64> {
    if let Some(seed) = std::env::var("FW_INTERLEAVE_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return vec![seed];
    }
    let runs = std::env::var("FW_INTERLEAVE_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_SEEDS);
    (1..=runs).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn build_interleave_a_tick_after_every_store_access_keeps_every_task_legal() {
    for seed in seeds() {
        Walk::start(seed).await.run().await;
    }
}
