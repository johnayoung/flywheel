pub mod ask;
pub mod claude;
pub mod codex;
pub mod event;
pub mod forward;
pub mod gemini;
pub mod insights;
pub mod lanes;
pub mod log;
pub mod mcp;
pub mod reduce;
pub mod shape;
pub mod station;
pub mod store;
pub mod summary;
#[cfg(test)]
mod tests;
pub mod turns;

pub use event::{
    Draft, Event, HoldKind, ItemStatus, OUTSIDE_ROLLUP, Outcome, PlanStep, SessionLinks,
    WaitReason, What,
};
pub use reduce::{Detail, SessionState, Snapshot};
pub use store::{BatchRollup, FleetPage, FleetQuery, StoreError};

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use store::Store;

pub const FLUSH_EVERY: Duration = Duration::from_millis(250);
pub const RETENTION_DAYS: i64 = 30;
const PRUNE_EVERY: Duration = Duration::from_secs(6 * 60 * 60);
const SWEEP_EVERY: Duration = Duration::from_secs(30);
const EVICT_AFTER_MS: i64 = 6 * 60 * 60 * 1000;
pub const BATCH_MAX_EVENTS: usize = 5000;
pub const HUB_SCOPE: &str = "hub";
pub const DIALOG_EVENT: &str = "dialog.waiting";

type Key = (String, String);
type Announce = dyn Fn(Snapshot) + Send + Sync;
type Moved = dyn Fn(&str) + Send + Sync;

pub const TURNS_MAX: usize = 60;
const TURN_EVENTS_MAX: usize = 20_000;

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub fn ms_of(timestamp: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .ok()
        .map(|t| t.timestamp_millis())
}

#[derive(Default)]
struct Pending {
    events: Vec<Event>,
    dirty: HashSet<Key>,
}

struct Inner {
    host: String,
    live: Mutex<HashMap<Key, SessionState>>,
    pending: Mutex<Pending>,
    db: Mutex<Store>,
    read: Mutex<Store>,
    announce: OnceLock<Box<Announce>>,
    moved: OnceLock<Box<Moved>>,
    gate: Mutex<()>,
    stop: AtomicBool,
    wake: (Mutex<()>, Condvar),
    head: tokio::sync::watch::Sender<i64>,
}

pub struct Telemetry {
    inner: Arc<Inner>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

fn prune(db: &mut Store) {
    let before = now_ms() - RETENTION_DAYS * 24 * 60 * 60 * 1000;
    if let Err(e) = db.prune(before) {
        eprintln!("fw hub: {e}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Telemetry {
    pub fn open(state_dir: &Path, host: &str) -> Result<Self, StoreError> {
        let path = state_dir.join(store::DB_FILE);
        let mut db = Store::open(&path)?;
        prune(&mut db);
        let read = Store::open(&path)?;
        let head = tokio::sync::watch::Sender::new(read.head()?);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        let inner = Arc::new(Inner {
            host: host.to_owned(),
            live: Mutex::default(),
            pending: Mutex::default(),
            db: Mutex::new(db),
            read: Mutex::new(read),
            announce: OnceLock::new(),
            moved: OnceLock::new(),
            gate: Mutex::new(()),
            stop: AtomicBool::new(false),
            wake: (Mutex::new(()), Condvar::new()),
            head,
        });
        let writer = {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("fw-hub-telemetry".to_owned())
                .spawn(move || inner.run())
                .ok()
        };
        Ok(Self {
            inner,
            writer: Mutex::new(writer),
        })
    }

    pub fn host(&self) -> &str {
        &self.inner.host
    }

    pub fn on_change(&self, announce: impl Fn(Snapshot) + Send + Sync + 'static) {
        let _ = self.inner.announce.set(Box::new(announce));
    }

    pub fn on_move(&self, moved: impl Fn(&str) + Send + Sync + 'static) {
        let _ = self.inner.moved.set(Box::new(moved));
    }

    pub fn record(&self, session: &str, drafts: Vec<Draft>) {
        if drafts.is_empty() {
            return;
        }
        let key = (self.inner.host.clone(), session.to_owned());
        let mut live = lock(&self.inner.live);
        let moved = self.inner.record_in(&mut live, key, drafts);
        drop(live);
        if moved && let Some(tell) = self.inner.moved.get() {
            tell(session);
        }
    }

    pub fn expire_background(&self, now: i64) {
        let moved = self.inner.expire_background(now);
        if let Some(tell) = self.inner.moved.get() {
            for session in moved {
                tell(&session);
            }
        }
    }

    pub fn record_log(&self, session: &str, drafts: Vec<Draft>) {
        if drafts.is_empty() {
            return;
        }
        let last = {
            let key = (self.inner.host.clone(), session.to_owned());
            let mut live = lock(&self.inner.live);
            self.inner.state_in(&mut live, &key).log_read_to()
        };
        self.record(
            session,
            drafts.into_iter().filter(|d| d.ts >= last).collect(),
        );
    }

    pub fn ingest(&self, events: Vec<Event>) -> Result<usize, String> {
        if events.len() > BATCH_MAX_EVENTS {
            return Err(format!("a batch carries at most {BATCH_MAX_EVENTS} events"));
        }
        if let Some(bad) = events.iter().find(|e| !valid_origin(e, &self.inner.host)) {
            return Err(format!(
                "event {} of session {:?} names host {:?}: a batch carries another hub's events, \
                 each with its 32-hex hub id",
                bad.seq, bad.session, bad.host
            ));
        }
        let mut fresh = Vec::new();
        let mut dirty = HashSet::new();
        {
            let mut live = lock(&self.inner.live);
            for mut event in events {
                let key = (event.host.clone(), event.session.clone());
                let state = self.inner.state_in(&mut live, &key);
                if event.seq <= state.seq {
                    continue;
                }
                apply_noting_moves(state, &mut event);
                dirty.insert(key);
                fresh.push(event);
            }
        }
        let new = fresh.len();
        if new > 0 {
            let mut pending = lock(&self.inner.pending);
            pending.events.extend(fresh);
            pending.dirty.extend(dirty);
        }
        Ok(new)
    }

    pub fn detail(&self, host: Option<&str>, session: &str) -> Option<Detail> {
        let key = (
            host.unwrap_or(&self.inner.host).to_owned(),
            session.to_owned(),
        );
        if let Some(state) = lock(&self.inner.live).get(&key) {
            return Some(state.detail());
        }
        let saved = lock(&self.inner.read).state(&key.0, &key.1);
        match saved {
            Ok(state) => state.map(|state| state.detail()),
            Err(e) => {
                eprintln!("fw hub: {e}");
                None
            }
        }
    }

    pub fn refinements(&self, sessions: &[&str]) -> HashMap<String, (&'static str, i64)> {
        let mut live = lock(&self.inner.live);
        let mut out = HashMap::new();
        for session in sessions {
            let key = (self.inner.host.clone(), (*session).to_owned());
            if !live.contains_key(&key) {
                let saved = lock(&self.inner.read).state(&key.0, &key.1);
                match saved {
                    Ok(Some(state)) => {
                        live.insert(key.clone(), state);
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        eprintln!("fw hub: {e}");
                        continue;
                    }
                }
            }
            if let Some(state) = live.get(&key) {
                out.insert((*session).to_owned(), state.status());
            }
        }
        out
    }

    pub fn hooked(&self, session: &str) -> bool {
        let key = (self.inner.host.clone(), session.to_owned());
        lock(&self.inner.live).get(&key).is_some_and(|s| s.hooked)
    }

    pub(crate) fn left_running(&self, session: &str, tool: &str) -> Vec<(String, Option<String>)> {
        let key = (self.inner.host.clone(), session.to_owned());
        lock(&self.inner.live)
            .get(&key)
            .map(|state| state.left_running(tool))
            .unwrap_or_default()
    }

    pub(crate) fn shells_running(&self, session: &str, tool: &str) -> Vec<String> {
        let key = (self.inner.host.clone(), session.to_owned());
        lock(&self.inner.live)
            .get(&key)
            .map(|state| state.shells_running(tool))
            .unwrap_or_default()
    }

    pub(crate) fn knows_command(&self, session: &str, id: &str) -> bool {
        let key = (self.inner.host.clone(), session.to_owned());
        lock(&self.inner.live)
            .get(&key)
            .is_some_and(|state| state.knows_command(id))
    }

    pub fn snapshot(&self, session: &str) -> Option<Snapshot> {
        let key = (self.inner.host.clone(), session.to_owned());
        lock(&self.inner.live).get(&key).map(SessionState::snapshot)
    }

    pub fn lease_holds(&self, limit: usize) -> Result<Vec<(String, i64)>, StoreError> {
        self.flush();
        lock(&self.inner.read).lease_holds(limit)
    }

    pub fn hub_events(
        &self,
        session: &str,
        kind: &str,
        limit: usize,
    ) -> Result<Vec<(i64, serde_json::Value)>, StoreError> {
        self.flush();
        lock(&self.inner.read).hub_events(&self.inner.host, session, kind, limit)
    }

    pub fn ruling_events(&self) -> Result<Vec<crate::rulings::RulingEvent>, StoreError> {
        self.flush();
        lock(&self.inner.read).ruling_events(&self.inner.host)
    }

    pub fn kind_events(
        &self,
        kinds: &[&str],
        since: i64,
    ) -> Result<Vec<crate::rulings::RulingEvent>, StoreError> {
        self.flush();
        lock(&self.inner.read).kind_events(&self.inner.host, kinds, since)
    }

    pub fn spend_events(
        &self,
        sessions: &[&str],
        since: i64,
    ) -> Result<Vec<crate::velocity_perf::SpendEvent>, StoreError> {
        self.flush();
        let mut found = Vec::new();
        for chunk in sessions.chunks(32) {
            found.extend(lock(&self.inner.read).spend_events(&self.inner.host, chunk, since)?);
        }
        Ok(found)
    }

    pub fn latest_per_host(
        &self,
        kind: &str,
        since: i64,
    ) -> Result<Vec<(String, i64, serde_json::Value)>, StoreError> {
        self.flush();
        lock(&self.inner.read).latest_per_host(kind, since)
    }

    pub fn events(
        &self,
        host: Option<&str>,
        session: &str,
        after: u64,
        limit: usize,
        newest: bool,
    ) -> Result<Vec<Event>, StoreError> {
        self.flush();
        lock(&self.inner.read).events(
            host.unwrap_or(&self.inner.host),
            session,
            after,
            limit,
            newest,
        )
    }

    pub fn turns(
        &self,
        host: Option<&str>,
        session: &str,
        limit: usize,
    ) -> Result<Option<Vec<turns::Turn>>, StoreError> {
        let Some(detail) = self.detail(host, session) else {
            return Ok(None);
        };
        let limit = limit.clamp(1, TURNS_MAX);
        let mut starts: Vec<i64> = detail
            .work
            .iter()
            .filter(|w| w.source == reduce::WorkSource::Turn)
            .map(|w| w.started)
            .collect();
        starts.sort_unstable();
        let from = starts
            .len()
            .checked_sub(limit)
            .and_then(|at| starts.get(at))
            .copied()
            .unwrap_or(0);
        self.flush();
        let events = lock(&self.inner.read).events_from(
            host.unwrap_or(&self.inner.host),
            session,
            from,
            TURN_EVENTS_MAX,
        )?;
        let complete = events.first().is_some_and(|e| e.seq == 1);
        Ok(Some(turns::fold(&detail.work, &events, limit, complete)))
    }

    pub fn insights(
        &self,
        since: i64,
        host: Option<&str>,
        project: Option<&str>,
    ) -> Result<insights::Insights, StoreError> {
        self.flush();
        lock(&self.inner.read).insights(since, host, project)
    }

    pub fn fleet(&self, query: &FleetQuery) -> Result<FleetPage, StoreError> {
        self.flush();
        lock(&self.inner.read).fleet(query)
    }

    pub fn outbox(&self, name: &str, limit: usize) -> Result<Vec<(i64, Event)>, StoreError> {
        self.flush();
        let read = lock(&self.inner.read);
        let after = read.cursor(name)?;
        read.outbox(&self.inner.host, after, limit)
    }

    pub fn log(&self, query: &log::LogQuery) -> Result<log::LogPage, StoreError> {
        self.flush();
        lock(&self.inner.read).log(query)
    }

    pub fn log_epoch(&self) -> Result<u32, StoreError> {
        lock(&self.inner.read).epoch()
    }

    pub fn log_head(&self) -> Result<log::Cursor, StoreError> {
        Ok(log::Cursor {
            epoch: self.log_epoch()?,
            at: *self.inner.head.borrow(),
        })
    }

    pub fn session_labels(&self, host: &str, session: &str) -> crate::labels::Labels {
        lock(&self.inner.read)
            .labels(host, session)
            .unwrap_or_default()
    }

    pub fn log_moves(&self) -> tokio::sync::watch::Receiver<i64> {
        self.inner.head.subscribe()
    }

    pub fn sessions_since(
        &self,
        after: i64,
        max: usize,
    ) -> Result<Option<(Vec<String>, bool)>, StoreError> {
        self.flush();
        lock(&self.inner.read).sessions_since(&self.inner.host, after, max)
    }

    pub fn advance(&self, name: &str, at: i64) -> Result<(), StoreError> {
        lock(&self.inner.db).set_cursor(name, at)
    }

    pub fn flush(&self) {
        self.inner.flush();
    }

    pub fn stop(&self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.wake.1.notify_all();
        if let Some(writer) = lock(&self.writer).take() {
            let _ = writer.join();
        }
        self.inner.flush();
    }
}

impl Drop for Telemetry {
    fn drop(&mut self) {
        self.stop();
    }
}

fn apply_noting_moves(state: &mut SessionState, event: &mut Event) {
    let before = state.status().0;
    let observed = state.observed();
    state.apply(event);
    let after = state.status().0;
    if state.observed() && (after != before || !observed) {
        event.moved = Some(after.to_owned());
    } else if matches!(&event.what, What::Hub { event, .. } if event == DIALOG_EVENT) {
        event.moved = Some("blocked".to_owned());
    }
}

fn valid_origin(event: &Event, own: &str) -> bool {
    event.host != own
        && event.host.len() == 32
        && event.host.bytes().all(|b| b.is_ascii_hexdigit())
        && !event.session.is_empty()
        && event.session.len() <= 128
        && event.seq > 0
}

impl Inner {
    fn record_in(
        &self,
        live: &mut HashMap<Key, SessionState>,
        key: Key,
        drafts: Vec<Draft>,
    ) -> bool {
        let state = self.state_in(live, &key);
        let mut events = Vec::with_capacity(drafts.len());
        for draft in drafts {
            if state.unchanged(&draft.what, draft.ts) {
                continue;
            }
            let mut event = Event {
                moved: None,
                host: key.0.clone(),
                session: key.1.clone(),
                seq: state.seq + 1,
                ts: draft.ts,
                agent: draft.agent,
                work: None,
                item: None,
                what: draft.what,
            };
            apply_noting_moves(state, &mut event);
            events.push(event);
        }
        if events.is_empty() {
            return false;
        }
        let moved = events.iter().any(|e| e.moved.is_some());
        let mut pending = lock(&self.pending);
        pending.events.extend(events);
        pending.dirty.insert(key);
        moved
    }

    fn expire_background(&self, now: i64) -> Vec<String> {
        let mut live = lock(&self.live);
        let due: Vec<(Key, Vec<String>)> = live
            .iter()
            .filter(|(key, _)| key.0 == self.host)
            .map(|(key, state)| (key.clone(), state.overdue(now)))
            .filter(|(_, tasks)| !tasks.is_empty())
            .collect();
        let mut moved = Vec::new();
        for (key, tasks) in due {
            let drafts = tasks
                .into_iter()
                .map(|task| {
                    Draft::new(
                        now,
                        What::BackgroundFinished {
                            task,
                            status: reduce::BACKGROUND_LOST.to_owned(),
                            queued: false,
                        },
                    )
                })
                .collect();
            let session = key.1.clone();
            if self.record_in(&mut live, key, drafts) {
                moved.push(session);
            }
        }
        moved
    }

    fn state_in<'a>(
        &self,
        live: &'a mut HashMap<Key, SessionState>,
        key: &Key,
    ) -> &'a mut SessionState {
        live.entry(key.clone()).or_insert_with(|| {
            let read = lock(&self.read);
            read.state(&key.0, &key.1)
                .ok()
                .flatten()
                .unwrap_or_else(|| {
                    let mut state = SessionState::new(&key.0, &key.1);
                    state.seq = read.max_seq(&key.0, &key.1).unwrap_or(0);
                    state.restore_labels(read.labels(&key.0, &key.1).unwrap_or_default());
                    state
                })
        })
    }

    fn run(&self) {
        let mut pruned = std::time::Instant::now();
        let mut evicted: Option<std::time::Instant> = None;
        let mut swept: Option<std::time::Instant> = None;
        while !self.stop.load(Ordering::SeqCst) {
            {
                let guard = lock(&self.wake.0);
                let _ = self
                    .wake
                    .1
                    .wait_timeout(guard, FLUSH_EVERY)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            self.flush();
            if swept.is_none_or(|at| at.elapsed() >= SWEEP_EVERY) {
                swept = Some(std::time::Instant::now());
                for session in self.expire_background(now_ms()) {
                    if let Some(tell) = self.moved.get() {
                        tell(&session);
                    }
                }
            }
            if pruned.elapsed() >= PRUNE_EVERY {
                pruned = std::time::Instant::now();
                prune(&mut lock(&self.db));
            }
            if evicted.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
                evicted = Some(std::time::Instant::now());
                self.evict(now_ms() - EVICT_AFTER_MS);
            }
        }
    }

    fn flush(&self) {
        let changed = {
            let _gate = lock(&self.gate);
            self.commit()
        };
        if let Some(announce) = self.announce.get() {
            for snapshot in changed {
                announce(snapshot);
            }
        }
    }

    fn commit(&self) -> Vec<Snapshot> {
        let (pending, states) = {
            let live = lock(&self.live);
            let pending = std::mem::take(&mut *lock(&self.pending));
            let states: Vec<SessionState> = pending
                .dirty
                .iter()
                .filter_map(|key| live.get(key).cloned())
                .collect();
            (pending, states)
        };
        if pending.events.is_empty() && states.is_empty() {
            return Vec::new();
        }
        {
            let mut db = lock(&self.db);
            if let Err(e) = db.write(&pending.events, &states) {
                eprintln!("fw hub: {e}");
            }
            match db.head() {
                Ok(head) => {
                    self.head
                        .send_if_modified(|at| std::mem::replace(at, head) != head);
                }
                Err(e) => eprintln!("fw hub: {e}"),
            }
        }
        states
            .iter()
            .filter(|s| s.observed())
            .map(SessionState::snapshot)
            .collect()
    }

    fn evict(&self, before: i64) {
        let _gate = lock(&self.gate);
        let _ = self.commit();
        lock(&self.live).retain(|_, state| state.last_ts >= before);
    }
}
